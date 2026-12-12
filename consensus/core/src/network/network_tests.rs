// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use bytes::Bytes;
use consensus_config::{NetworkKeyPair, PqNetworkKey, PqNetworkPublicKey};
use consensus_types::block::Round;
use futures::StreamExt as _;
use parking_lot::Mutex;
use rstest::rstest;

use super::{
    ExtendedSerializedBlock, NetworkManager, ValidatorNetworkClient, test_network::TestService,
    tonic_network::TonicManager,
};
use crate::{
    block::{TestBlock, VerifiedBlock},
    context::Context,
    network::SerializedBlockForm,
};

trait ManagerBuilder {
    fn build(&self, context: Arc<Context>, network_keypair: NetworkKeyPair) -> impl NetworkManager;
}

struct TonicManagerBuilder {}

impl ManagerBuilder for TonicManagerBuilder {
    fn build(&self, context: Arc<Context>, network_keypair: NetworkKeyPair) -> impl NetworkManager {
        TonicManager::new(context, network_keypair)
    }
}

fn block_for_round(round: Round) -> ExtendedSerializedBlock {
    ExtendedSerializedBlock {
        block: SerializedBlockForm::Full(Bytes::from(vec![round as u8; 16])),
        excluded_ancestors: vec![],
    }
}

fn service_with_own_blocks() -> Arc<Mutex<TestService>> {
    let service = Arc::new(Mutex::new(TestService::new()));
    {
        let mut service = service.lock();
        let own_blocks = (0..=100u8)
            .map(|i| block_for_round(i as Round))
            .collect::<Vec<_>>();
        service.add_own_blocks(own_blocks);
    }
    service
}

// TODO: figure out the issue with using simulated time with tonic in this test.
// When waiting for the server to become ready, it may need to use std::thread::sleep()
// instead of tokio::time::sleep().
#[rstest]
#[tokio::test]
async fn send_and_receive_blocks_with_auth(
    #[values(TonicManagerBuilder {})] manager_builder: impl ManagerBuilder,
    #[values(false, true)] post_quantum: bool,
) {
    let (mut context, keys) = Context::new_for_test(4);
    context
        .protocol_config
        .set_tls_pq_auth_for_testing(post_quantum);
    // Authorities 0 and 1 have an ML-DSA key. With `post_quantum` only 0's is on record, so 0
    // shows an ML-DSA cert and 1 an Ed25519 one.
    let (pq_key_0, pq_key_1) = (
        PqNetworkKey::MlDsa44([7; 32]),
        PqNetworkKey::MlDsa44([8; 32]),
    );
    let network_keypair_0 = keys[0].0.clone().with_pq_key(Some(pq_key_0));
    let network_keypair_1 = keys[1].0.clone().with_pq_key(Some(pq_key_1));
    if post_quantum {
        let sui_tls::AuthPublicKey::MlDsa44(public_key) =
            sui_tls::AuthPrivateKey::MlDsa44([7; 32]).public_key();
        let recorded =
            BTreeMap::from([(keys[0].0.public(), PqNetworkPublicKey::MlDsa44(public_key))]);
        context.committee = context.committee.clone().with_pq_network_keys(&recorded);
    }

    let context_0 = Arc::new(
        context
            .clone()
            .with_authority_index(context.committee.to_authority_index(0).unwrap()),
    );
    let mut manager_0 = manager_builder.build(context_0.clone(), network_keypair_0);
    let client_0 = manager_0.validator_client();
    let service_0 = service_with_own_blocks();
    manager_0.start_validator_server(service_0.clone()).await;

    let context_1 = Arc::new(
        context
            .clone()
            .with_authority_index(context.committee.to_authority_index(1).unwrap()),
    );
    let mut manager_1 = manager_builder.build(context_1.clone(), network_keypair_1);
    let client_1 = manager_1.validator_client();
    let service_1 = service_with_own_blocks();
    manager_1.start_validator_server(service_1.clone()).await;

    // Test that servers can receive client RPCs.
    let test_block_0 = VerifiedBlock::new_for_test(TestBlock::new(9, 0).build());
    client_0
        .send_block(
            context.committee.to_authority_index(1).unwrap(),
            &test_block_0,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let test_block_1 = VerifiedBlock::new_for_test(TestBlock::new(9, 1).build());
    client_1
        .send_block(
            context.committee.to_authority_index(0).unwrap(),
            &test_block_1,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(service_0.lock().handle_send_block.len(), 1);
    assert_eq!(service_0.lock().handle_send_block[0].0.value(), 1);
    assert_eq!(
        service_0.lock().handle_send_block[0].1,
        ExtendedSerializedBlock {
            block: SerializedBlockForm::Full(test_block_1.serialized().clone()),
            excluded_ancestors: vec![],
        },
    );
    assert_eq!(service_1.lock().handle_send_block.len(), 1);
    assert_eq!(service_1.lock().handle_send_block[0].0.value(), 0);
    assert_eq!(
        service_1.lock().handle_send_block[0].1,
        ExtendedSerializedBlock {
            block: SerializedBlockForm::Full(test_block_0.serialized().clone()),
            excluded_ancestors: vec![],
        },
    );

    // `Committee` is generated with the same random seed in Context::new_for_test(),
    // so the first 4 authorities are the same.
    let (mut context_4, keys_4) = Context::new_for_test(5);
    context_4
        .protocol_config
        .set_tls_pq_auth_for_testing(post_quantum);
    let context_4 = Arc::new(
        context_4
            .clone()
            .with_authority_index(context_4.committee.to_authority_index(4).unwrap()),
    );
    let mut manager_4 = manager_builder.build(context_4.clone(), keys_4[4].0.clone());
    let client_4 = manager_4.validator_client();
    let service_4 = service_with_own_blocks();
    manager_4.start_validator_server(service_4.clone()).await;

    // context_4 picked fresh ports, so point client_4 at the servers started above.
    for index in [0, 1] {
        let index = context.committee.to_authority_index(index).unwrap();
        let address = context.committee.authority(index).address.clone();
        manager_4.update_peer_address(index, Some(address));
    }

    // client_4 should not be able to reach service_0 or service_1, because of the
    // AllowedPeers filter.
    let test_block_2 = VerifiedBlock::new_for_test(TestBlock::new(9, 2).build());
    assert!(
        client_4
            .send_block(
                context.committee.to_authority_index(0).unwrap(),
                &test_block_2,
                Duration::from_secs(5),
            )
            .await
            .is_err()
    );
    let test_block_3 = VerifiedBlock::new_for_test(TestBlock::new(9, 3).build());
    assert!(
        client_4
            .send_block(
                context.committee.to_authority_index(1).unwrap(),
                &test_block_3,
                Duration::from_secs(5),
            )
            .await
            .is_err()
    );
}

/// With `tls_pq_auth_only`, validators with a key on record still reach each other, and one
/// without a key on record reaches no one and no one reaches it.
#[tokio::test]
async fn pq_auth_only_leaves_out_validators_without_a_key() {
    let (mut context, keys) = Context::new_for_test(4);
    context.protocol_config.set_tls_pq_auth_for_testing(true);
    context
        .protocol_config
        .set_tls_pq_auth_only_for_testing(true);
    // Authorities 0 and 1 have their ML-DSA keys on record, 2 has none.
    let seeds = [[7; 32], [8; 32]];
    let recorded = seeds
        .iter()
        .enumerate()
        .map(|(i, seed)| {
            let sui_tls::AuthPublicKey::MlDsa44(public_key) =
                sui_tls::AuthPrivateKey::MlDsa44(*seed).public_key();
            (keys[i].0.public(), PqNetworkPublicKey::MlDsa44(public_key))
        })
        .collect();
    context.committee = context.committee.clone().with_pq_network_keys(&recorded);

    // The managers only hold the services weakly, so these keep them up.
    let (mut clients, mut managers, mut services) = (vec![], vec![], vec![]);
    for (i, (network_keypair, _)) in keys.iter().take(3).enumerate() {
        let index = context.committee.to_authority_index(i).unwrap();
        let pq_key = seeds.get(i).map(|seed| PqNetworkKey::MlDsa44(*seed));
        let mut manager = TonicManager::new(
            Arc::new(context.clone().with_authority_index(index)),
            network_keypair.clone().with_pq_key(pq_key),
        );
        let service = service_with_own_blocks();
        clients.push(manager.validator_client());
        manager.start_validator_server(service.clone()).await;
        managers.push(manager);
        services.push(service);
    }

    let block = VerifiedBlock::new_for_test(TestBlock::new(9, 0).build());
    let send = |from: usize, to: usize| {
        let to = context.committee.to_authority_index(to).unwrap();
        clients[from].send_block(to, &block, Duration::from_secs(5))
    };
    send(0, 1).await.unwrap();
    send(1, 0).await.unwrap();
    send(2, 0).await.unwrap_err();
    send(0, 2).await.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn subscribe_and_receive_blocks(
    // Only network supporting streaming can be tested.
    #[values(TonicManagerBuilder {})] manager_builder: impl ManagerBuilder,
) {
    let (context, keys) = Context::new_for_test(4);

    let context_0 = Arc::new(
        context
            .clone()
            .with_authority_index(context.committee.to_authority_index(0).unwrap()),
    );
    let mut manager_0 = manager_builder.build(context_0.clone(), keys[0].0.clone());
    let client_0 = manager_0.validator_client();
    let service_0 = service_with_own_blocks();
    manager_0.start_validator_server(service_0.clone()).await;

    let context_1 = Arc::new(
        context
            .clone()
            .with_authority_index(context.committee.to_authority_index(1).unwrap()),
    );
    let mut manager_1 = manager_builder.build(context_1.clone(), keys[1].0.clone());
    let client_1 = manager_1.validator_client();
    let service_1 = service_with_own_blocks();
    manager_1.start_validator_server(service_1.clone()).await;

    let client_0_round = 50;
    let receive_stream_0 = client_0
        .subscribe_blocks(
            context_0.committee.to_authority_index(1).unwrap(),
            client_0_round,
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    let count = receive_stream_0
        .enumerate()
        .then(|(i, item)| async move {
            assert_eq!(item, block_for_round(client_0_round + i as Round + 1));
            1
        })
        .fold(0, |a, b| async move { a + b })
        .await;
    // Round 51 to 100 blocks should have been received.
    assert_eq!(count, 50);

    let client_1_round = 100;
    let mut receive_stream_1 = client_1
        .subscribe_blocks(
            context_1.committee.to_authority_index(0).unwrap(),
            client_1_round,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(receive_stream_1.next().await.is_none());
}
