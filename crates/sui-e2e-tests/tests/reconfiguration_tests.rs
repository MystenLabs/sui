// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::traits::{KeyPair as _, ToFromBytes as _};
use fastcrypto_pq::mldsa44::MLDSA44KeyPair;
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use futures::FutureExt;
use move_core_types::ident_str;
use move_core_types::language_storage::{StructTag, TypeTag};
use mysten_common::ZipDebugEqIteratorExt;
use rand::rngs::OsRng;
use rand::{SeedableRng, rngs::StdRng};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use sui_config::node::{PqNetworkKeyWithPath, SeedWithPath, WorkerKeyPair, WorkerKeyPairWithPath};
use sui_core::authority::AuthorityStore;
use sui_core::authority::authority_store_pruner::PrunerWatermarks;
use sui_core::authority::authority_store_tables::{AuthorityPerpetualTables, LiveObject};
use sui_core::authority::epoch_start_configuration::EpochStartConfigTrait;
use sui_core::checkpoints::CheckpointStore;
use sui_core::epoch::committee_store::CommitteeStore;
use sui_macros::sim_test;
use sui_node::SuiNodeHandle;
use sui_protocol_config::{Chain, ProtocolConfig};
use sui_swarm_config::genesis_config::{
    AccountConfig, DEFAULT_GAS_AMOUNT, ValidatorGenesisConfig, ValidatorGenesisConfigBuilder,
};
use sui_swarm_config::network_config_builder::ConfigBuilder;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::SUI_SYSTEM_ADDRESS;
use sui_types::SUI_SYSTEM_PACKAGE_ID;
use sui_types::base_types::{AuthorityName, SuiAddress};
use sui_types::crypto::{SignatureScheme, SuiKeyPair};
use sui_types::dynamic_field::{Field, derive_dynamic_field_id};
use sui_types::effects::TransactionEffects;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::effects::TransactionEvents;
use sui_types::error::SuiErrorKind;
use sui_types::execution_status::{ExecutionFailureStatus, ExecutionStatus};
use sui_types::global_state_hash::GlobalStateHash;
use sui_types::governance::{
    VALIDATOR_LOW_POWER_PHASE_1, VALIDATOR_MIN_POWER_PHASE_1, VALIDATOR_VERY_LOW_POWER_PHASE_1,
};
use sui_types::storage::ObjectStore;
use sui_types::sui_system_state::epoch_start_sui_system_state::{
    EpochStartSystemState, EpochStartSystemStateTrait,
};
use sui_types::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;
use sui_types::sui_system_state::validator_pq_pubkey::{
    Ed25519FnDsa512KeyPair, ValidatorPqPubkeyRole, ValidatorPqPublicKey,
    generate_pq_proof_of_possession, get_validator_next_epoch_pq_public_key,
    get_validator_pq_public_key, mldsa44_pubkey_with_proof_of_possession,
};
use sui_types::sui_system_state::{
    SuiSystemState, SuiSystemStateTrait, get_validator_from_table,
    sui_system_state_summary::get_validator_by_pool_id,
};
use sui_types::transaction::{CallArg, Command, TransactionDataAPI, TransactionExpiration};
use test_cluster::{TestCluster, TestClusterBuilder};
use tokio::time::sleep;

use sui_types::transaction::Argument;
use sui_types::transaction::ObjectArg;
use sui_types::transaction::ProgrammableMoveCall;

// A validator can set an IPv6 literal as its consensus (primary) address. Peers must not crash
// when the address takes effect at the next epoch.
#[sim_test]
async fn test_ipv6_primary_address_does_not_halt_network() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let handle = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .next()
        .unwrap();
    let address = handle.with(|node| node.get_config().sui_address());
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();
    let rgp = test_cluster.get_reference_gas_price().await;
    let ipv6_address = "/ip6/::1/udp/8081";
    let tx = handle.with(|node| {
        TestTransactionBuilder::new(address, gas, rgp)
            .move_call(
                SUI_SYSTEM_PACKAGE_ID,
                "sui_system",
                "update_validator_next_epoch_primary_address",
                vec![
                    CallArg::SUI_SYSTEM_MUT,
                    CallArg::Pure(bcs::to_bytes(ipv6_address.as_bytes()).unwrap()),
                ],
            )
            .build_and_sign(node.get_config().account_key_pair.keypair())
    });
    test_cluster.execute_transaction(tx).await;

    // The simulator does not support IPv6 sockets, so the validator that set the IPv6 address
    // cannot bind its own consensus server. Stop it, and close each epoch on the remaining
    // validators, which hold a quorum of the stake.
    let name = handle.with(|node| node.state().name);
    test_cluster.stop_node(&name);

    let running: Vec<_> = test_cluster
        .swarm
        .validator_nodes()
        .filter(|node| node.name() != name)
        .map(|node| node.get_node_handle().unwrap())
        .collect();

    for epoch in 1..=2 {
        for handle in &running {
            handle
                .with_async(|node| async move { node.close_epoch_for_testing().await.unwrap() })
                .await;
        }
        // Wait until every running validator has swapped in the new epoch store, so that the
        // next close_epoch_for_testing call closes this epoch and not the previous one. The
        // epoch change broadcast is sent before the swap, so poll the store instead.
        for handle in &running {
            tokio::time::timeout(Duration::from_secs(60), async {
                while handle.with(|node| node.state().epoch_store_for_testing().epoch()) < epoch {
                    sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
        }
        if epoch == 1 {
            let validator = running[0]
                .with(|node| node.state().get_sui_system_state_object_for_testing())
                .unwrap()
                .into_sui_system_state_summary()
                .active_validators
                .into_iter()
                .find(|v| v.sui_address == address)
                .unwrap();
            assert_eq!(validator.primary_address, ipv6_address);
        }
    }
}

#[sim_test]
async fn basic_reconfig_end_to_end_test() {
    // TODO remove this sleep when this test passes consistently
    sleep(Duration::from_secs(1)).await;
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    test_cluster.trigger_reconfiguration().await;
}

/// Liveness when only some validators have a `pq-network-key`, none of them on record: a
/// transaction sent through the full node executes and every node reaches the next epoch.
/// Doesn't see which certs were shown.
#[sim_test]
async fn validators_with_and_without_pq_keys_reach_the_next_epoch() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_tls_pq_auth_for_testing(true);
        config
    });
    let mut network_config = ConfigBuilder::new_with_temp_dir()
        .committee_size(NonZeroUsize::new(4).unwrap())
        .build();
    for (i, config) in network_config.validator_configs[..2].iter_mut().enumerate() {
        let seed = SeedWithPath::new([i as u8 + 1; 32]);
        config.pq_network_key = Some(PqNetworkKeyWithPath::MlDsa44(seed));
    }
    let test_cluster = TestClusterBuilder::new()
        .set_network_config(network_config)
        .build()
        .await;

    let tx_builder = test_cluster.test_transaction_builder().await;
    let sender = tx_builder.sender();
    test_cluster
        .sign_and_execute_transaction(&tx_builder.transfer_sui(None, sender).build())
        .await;
    test_cluster.trigger_reconfiguration().await;
}

// The accessor for the connection monitor that these tests read exists only in simulator builds.
#[cfg(msim)]
mod p2p_pq_auth {
    use super::*;
    use fastcrypto::traits::ToFromBytes as _;
    use std::sync::atomic::{AtomicBool, Ordering};
    use sui_simulator::anemo::{AuthPublicKey, PeerId};
    use sui_test_transaction_builder::{emit_new_random_u128, publish_basics_package};

    static P2P_PQ_AUTH: AtomicBool = AtomicBool::new(true);

    fn enable_p2p_pq_auth(enabled: bool) -> sui_protocol_config::OverrideGuard {
        P2P_PQ_AUTH.store(enabled, Ordering::Relaxed);
        ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_validator_pq_pubkeys_for_testing(true);
            config.set_p2p_pq_auth_for_testing(P2P_PQ_AUTH.load(Ordering::Relaxed));
            config
        })
    }

    /// Four validators, each with only a `pq-network-key`, and none of the keys on record yet.
    async fn cluster_with_pq_network_keys() -> TestCluster {
        cluster_with_pq_network_keys_and_epoch_duration(None).await
    }

    /// With an `epoch_duration`, the validators also have a `next-pq-network-key`.
    async fn cluster_with_pq_network_keys_and_epoch_duration(
        epoch_duration: Option<Duration>,
    ) -> TestCluster {
        let mut builder =
            ConfigBuilder::new_with_temp_dir().committee_size(NonZeroUsize::new(4).unwrap());
        if let Some(epoch_duration) = epoch_duration {
            // A validator that falls behind needs the checkpoints of several epochs.
            builder = builder.with_num_unpruned_validators(4);
            builder = builder.with_epoch_duration(epoch_duration.as_millis() as u64);
        }
        let rotates = epoch_duration.is_some();
        let mut network_config = builder.build();
        for (i, config) in network_config.validator_configs.iter_mut().enumerate() {
            let key = |seed| Some(PqNetworkKeyWithPath::MlDsa44(SeedWithPath::new(seed)));
            config.pq_network_key = key([i as u8 + 1; 32]);
            if rotates {
                config.next_pq_network_key = key([i as u8 + 101; 32]);
            }
        }
        TestClusterBuilder::new()
            .set_network_config(network_config)
            .build()
            .await
    }

    fn p2p_peer_id(node: &SuiNodeHandle) -> PeerId {
        node.with(|node| PeerId(node.get_config().network_key_pair().public().0.to_bytes()))
    }

    fn validator_node(test_cluster: &TestCluster, peer_id: PeerId) -> SuiNodeHandle {
        test_cluster
            .swarm
            .active_validators()
            .map(|validator| validator.get_node_handle().unwrap())
            .find(|node| p2p_peer_id(node) == peer_id)
            .unwrap()
    }

    fn validator_peer_ids_and_pq_keys(test_cluster: &TestCluster) -> Vec<(PeerId, MLDSA44KeyPair)> {
        test_cluster
            .swarm
            .active_validators()
            .map(|validator| {
                let node = validator.get_node_handle().unwrap();
                let Some(consensus_config::PqNetworkKey::MlDsa44(seed)) =
                    node.with(|node| node.get_config().pq_network_key())
                else {
                    unreachable!()
                };
                (
                    p2p_peer_id(&node),
                    MLDSA44KeyPair::from_bytes(&seed).unwrap(),
                )
            })
            .collect()
    }

    /// The key of the `next-pq-network-key` of the validator with `peer_id`.
    fn next_network_key(test_cluster: &TestCluster, peer_id: PeerId) -> MLDSA44KeyPair {
        let Some(consensus_config::PqNetworkKey::MlDsa44(seed)) =
            validator_node(test_cluster, peer_id)
                .with(|node| node.get_config().next_pq_network_key())
        else {
            unreachable!()
        };
        MLDSA44KeyPair::from_bytes(&seed).unwrap()
    }

    /// Registers `keypair` as the Network key of the validator with `peer_id` from the next epoch.
    async fn register_network_key(
        test_cluster: &TestCluster,
        peer_id: PeerId,
        keypair: &MLDSA44KeyPair,
    ) {
        let account_key_pair = validator_node(test_cluster, peer_id)
            .with(|node| node.get_config().account_key_pair.keypair().copy());
        let address = SuiAddress::from(&account_key_pair.public());
        let network = ValidatorPqPubkeyRole::Network;
        let (pubkey, proof_of_possession) =
            pq_pubkey_and_proof_of_possession(keypair, network, address);
        let effects = execute_update_pq_pubkey(
            test_cluster,
            &account_key_pair,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            network as u8,
            &pubkey,
            &proof_of_possession,
        )
        .await;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    }

    fn auth_public_key(keypair: &MLDSA44KeyPair) -> AuthPublicKey {
        AuthPublicKey::MlDsa44(keypair.public().as_ref().to_vec().into())
    }

    /// Asserts that every node, the validators and the full node, holds each validator to the
    /// expected keys on the p2p network.
    fn assert_p2p_auth_keys(test_cluster: &TestCluster, expected: &[(PeerId, Vec<AuthPublicKey>)]) {
        for node in test_cluster.all_node_handles() {
            assert_node_p2p_auth_keys(&node, expected);
        }
    }

    fn assert_node_p2p_auth_keys(node: &SuiNodeHandle, expected: &[(PeerId, Vec<AuthPublicKey>)]) {
        node.with(|node| {
            let known_peers = node.p2p_known_peers_for_testing();
            for (peer_id, keys) in expected {
                assert_eq!(&known_peers.auth_keys(peer_id), keys, "{peer_id}");
            }
        });
    }

    fn no_p2p_auth_keys(peer_ids: &[PeerId]) -> Vec<(PeerId, Vec<AuthPublicKey>)> {
        peer_ids.iter().map(|peer_id| (*peer_id, vec![])).collect()
    }

    /// Restarts the validator with `peer_id`, so that it starts with the keys on record.
    async fn restart_validator(test_cluster: &TestCluster, peer_id: PeerId) {
        let name = validator_node(test_cluster, peer_id).with(|node| node.state().name);
        test_cluster.stop_node(&name);
        sleep(Duration::from_secs(5)).await;
        test_cluster.start_node(&name).await;
    }

    fn own_key_mismatch(test_cluster: &TestCluster, peer_id: PeerId) -> bool {
        is_gauge_set(test_cluster, peer_id, "p2p_pq_own_key_mismatch")
    }

    fn own_next_key_mismatch(test_cluster: &TestCluster, peer_id: PeerId) -> bool {
        is_gauge_set(test_cluster, peer_id, "p2p_pq_own_next_key_mismatch")
    }

    fn is_gauge_set(test_cluster: &TestCluster, peer_id: PeerId, name: &str) -> bool {
        validator_node(test_cluster, peer_id).with(|node| {
            node.prometheus_metrics_for_testing()
                .into_iter()
                .find(|family| family.name() == name)
                .unwrap()
                .get_metric()[0]
                .get_gauge()
                .value()
                == 1.0
        })
    }

    fn connected_p2p_peers(test_cluster: &TestCluster, peer_id: PeerId) -> Vec<PeerId> {
        validator_node(test_cluster, peer_id).with(|node| {
            node.connection_monitor_handle_for_testing()
                .connection_statuses()
                .iter()
                .filter(|entry| {
                    *entry.value()
                        == mysten_network::anemo_connection_monitor::ConnectionStatus::Connected
                })
                .map(|entry| *entry.key())
                .collect()
        })
    }

    /// Waits until the validators in `connected` are all connected to each other on the p2p
    /// network and no validator is connected to one in `refused`. Connections from before the
    /// keys changed can take a moment to drop.
    async fn wait_for_p2p_validator_connections(
        test_cluster: &TestCluster,
        connected: &[PeerId],
        refused: &[PeerId],
    ) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !(connected.iter().all(|peer_id| {
                let peers = connected_p2p_peers(test_cluster, *peer_id);
                connected
                    .iter()
                    .all(|other| other == peer_id || peers.contains(other))
                    && refused.iter().all(|other| !peers.contains(other))
            }) && refused.iter().all(|peer_id| {
                let peers = connected_p2p_peers(test_cluster, *peer_id);
                connected.iter().all(|other| !peers.contains(other))
            })) {
                sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .expect("the p2p connections do not match the keys on record");
    }

    /// The full node gets checkpoints through state sync, and randomness needs the p2p network
    /// between validators.
    async fn assert_p2p_liveness(test_cluster: &TestCluster) {
        execute_randomness_transaction(test_cluster).await;
        tokio::time::timeout(
            Duration::from_secs(120),
            test_cluster.trigger_reconfiguration(),
        )
        .await
        .expect("the network did not reach the next epoch");
    }

    async fn execute_randomness_transaction(test_cluster: &TestCluster) {
        let package_id = publish_basics_package(&test_cluster.wallet).await.0;
        let effects = emit_new_random_u128(&test_cluster.wallet, package_id)
            .await
            .effects;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    }

    /// Validators register the keys of their `pq-network-key`. From the next epoch on, every node
    /// holds them to these keys on the p2p network, and turning `p2p_pq_auth` off clears the keys.
    #[sim_test]
    async fn p2p_authenticates_validators_with_network_keys_on_record() {
        let _guard = enable_p2p_pq_auth(true);
        let test_cluster = cluster_with_pq_network_keys().await;
        let validators = validator_peer_ids_and_pq_keys(&test_cluster);
        let peer_ids: Vec<_> = validators.iter().map(|(peer_id, _)| *peer_id).collect();

        assert_p2p_auth_keys(&test_cluster, &no_p2p_auth_keys(&peer_ids));

        for (peer_id, keypair) in &validators {
            register_network_key(&test_cluster, *peer_id, keypair).await;
        }
        test_cluster.trigger_reconfiguration().await;

        let recorded: Vec<_> = validators
            .iter()
            .map(|(peer_id, keypair)| (*peer_id, vec![auth_public_key(keypair)]))
            .collect();
        assert_p2p_auth_keys(&test_cluster, &recorded);
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;

        restart_validator(&test_cluster, peer_ids[0]).await;
        assert_p2p_auth_keys(&test_cluster, &recorded);
        assert!(!own_key_mismatch(&test_cluster, peer_ids[0]));
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;

        assert_p2p_liveness(&test_cluster).await;
        assert_p2p_auth_keys(&test_cluster, &recorded);

        P2P_PQ_AUTH.store(false, Ordering::Relaxed);
        test_cluster.trigger_reconfiguration().await;
        assert_p2p_auth_keys(&test_cluster, &no_p2p_auth_keys(&peer_ids));
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
        assert_p2p_liveness(&test_cluster).await;
    }

    /// A validator that registers a key other than its `pq-network-key` reports it in the epoch
    /// before the key takes effect. From the next epoch on it is refused on the p2p network, and the
    /// rest of the network stays live.
    #[sim_test]
    async fn p2p_refuses_validator_whose_network_key_does_not_match_record() {
        let _guard = enable_p2p_pq_auth(true);
        let test_cluster = cluster_with_pq_network_keys().await;
        let validators = validator_peer_ids_and_pq_keys(&test_cluster);
        let mismatched = validators[0].0;
        let other_key = MLDSA44KeyPair::generate(&mut rand::thread_rng());

        register_network_key(&test_cluster, mismatched, &other_key).await;
        for (peer_id, keypair) in &validators[1..] {
            register_network_key(&test_cluster, *peer_id, keypair).await;
        }
        // Longer than the interval of the check, so every node has seen the registered keys.
        sleep(Duration::from_secs(70)).await;
        for (peer_id, _) in &validators {
            let mismatch = own_next_key_mismatch(&test_cluster, *peer_id);
            assert_eq!(mismatch, *peer_id == mismatched, "{peer_id}");
            assert!(!own_key_mismatch(&test_cluster, *peer_id));
        }
        test_cluster.trigger_reconfiguration().await;

        let mut recorded = vec![(mismatched, vec![auth_public_key(&other_key)])];
        recorded.extend(
            validators[1..]
                .iter()
                .map(|(peer_id, keypair)| (*peer_id, vec![auth_public_key(keypair)])),
        );
        assert_p2p_auth_keys(&test_cluster, &recorded);
        let matching: Vec<_> = validators[1..]
            .iter()
            .map(|(peer_id, _)| *peer_id)
            .collect();
        wait_for_p2p_validator_connections(&test_cluster, &matching, &[mismatched]).await;

        for (peer_id, _) in &validators {
            let mismatch = own_key_mismatch(&test_cluster, *peer_id);
            assert_eq!(mismatch, *peer_id == mismatched, "{peer_id}");
        }

        restart_validator(&test_cluster, mismatched).await;
        assert_p2p_auth_keys(&test_cluster, &recorded);
        for (peer_id, _) in &validators {
            let mismatch = own_key_mismatch(&test_cluster, *peer_id);
            assert_eq!(mismatch, *peer_id == mismatched, "{peer_id}");
        }
        // Long enough for the restarted validator to dial its peers.
        sleep(Duration::from_secs(20)).await;
        wait_for_p2p_validator_connections(&test_cluster, &matching, &[mismatched]).await;

        // Without the p2p network the refused validator gets neither the randomness of the other
        // validators nor their checkpoints, so it stops building checkpoints at the first
        // randomness round of the epoch.
        // The other validators hold a quorum and reach the next epoch without it.
        execute_randomness_transaction(&test_cluster).await;
        reconfigure_with(&test_cluster, &matching).await;
    }

    /// Closes the epoch on the validators in `live`, which hold a quorum, and waits until they and
    /// the full node are in the next one.
    async fn reconfigure_with(test_cluster: &TestCluster, live: &[PeerId]) {
        let epoch = node_epoch(&test_cluster.fullnode_handle.sui_node);
        for peer_id in live {
            validator_node(test_cluster, *peer_id)
                .with_async(|node| async move { node.close_epoch_for_testing().await.unwrap() })
                .await;
        }
        let live_nodes = live
            .iter()
            .map(|peer_id| validator_node(test_cluster, *peer_id))
            .chain([test_cluster.fullnode_handle.sui_node.clone()]);
        for node in live_nodes {
            wait_for_epoch(&node, epoch + 1).await;
        }
    }

    /// Polls, because a node announces the epoch change before it swaps in the new epoch store. A
    /// subscriber that starts in between misses it.
    async fn wait_for_epoch(node: &SuiNodeHandle, epoch: u64) {
        tokio::time::timeout(Duration::from_secs(900), async {
            while node_epoch(node) < epoch {
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the node did not reach epoch {epoch}"));
    }

    fn node_epoch(node: &SuiNodeHandle) -> u64 {
        node.with(|node| node.state().epoch_store_for_testing().epoch())
    }

    const ROTATION_EPOCH_DURATION: Duration = Duration::from_secs(240);

    /// A cluster in the epoch in which the first of `validators` moves to its next key. Also
    /// returns the old and the new key of that validator, and when the epoch started.
    async fn cluster_in_rotation_epoch() -> (
        TestCluster,
        Vec<PeerId>,
        AuthPublicKey,
        AuthPublicKey,
        Instant,
    ) {
        let (test_cluster, validators, new_key) = cluster_before_rotation_epoch().await;
        let peer_ids: Vec<_> = validators.iter().map(|(peer_id, _)| *peer_id).collect();
        test_cluster.trigger_reconfiguration().await;
        let epoch_start = Instant::now();

        let old_key = auth_public_key(&validators[0].1);
        (test_cluster, peer_ids, old_key, new_key, epoch_start)
    }

    /// A cluster in which every validator has its key on record, and the first one has its next key
    /// registered for the next epoch. Also returns that key.
    async fn cluster_before_rotation_epoch()
    -> (TestCluster, Vec<(PeerId, MLDSA44KeyPair)>, AuthPublicKey) {
        let test_cluster =
            cluster_with_pq_network_keys_and_epoch_duration(Some(ROTATION_EPOCH_DURATION)).await;
        let validators = validator_peer_ids_and_pq_keys(&test_cluster);
        for (peer_id, keypair) in &validators {
            register_network_key(&test_cluster, *peer_id, keypair).await;
        }
        test_cluster.trigger_reconfiguration().await;

        let rotated = validators[0].0;
        let new_key = next_network_key(&test_cluster, rotated);
        register_network_key(&test_cluster, rotated, &new_key).await;
        (test_cluster, validators, auth_public_key(&new_key))
    }

    /// Makes the validators other than `peer_id` take only `key` from it.
    fn hold_to_one_key(
        test_cluster: &TestCluster,
        peer_ids: &[PeerId],
        peer_id: PeerId,
        key: &AuthPublicKey,
    ) {
        for other in peer_ids.iter().filter(|other| **other != peer_id) {
            validator_node(test_cluster, *other).with(|node| {
                let known_peers = node.p2p_known_peers_for_testing();
                let keys: Vec<_> = peer_ids
                    .iter()
                    .filter(|recorded| **recorded != peer_id)
                    .flat_map(|recorded| {
                        let keys = known_peers.auth_keys(recorded);
                        keys.into_iter().map(|key| (*recorded, key))
                    })
                    .chain([(peer_id, key.clone())])
                    .collect();
                assert!(known_peers.set_auth_keys(keys).is_empty());
            });
        }
    }

    /// In the epoch in which a validator moves to a new key, peers take the old and the new one,
    /// also after a restart. The validator moves to the new key halfway through the epoch without
    /// a restart, so it is connected in the epoch after it, in which peers take only the new key.
    #[sim_test]
    async fn p2p_validator_rotates_its_network_key() {
        let _guard = enable_p2p_pq_auth(true);
        let (test_cluster, peer_ids, old_key, new_key, epoch_start) =
            cluster_in_rotation_epoch().await;
        let (rotated, others) = (peer_ids[0], &peer_ids[1..]);

        let overlap = [(rotated, vec![new_key.clone(), old_key.clone()])];
        assert_p2p_auth_keys(&test_cluster, &overlap);
        assert!(!own_key_mismatch(&test_cluster, rotated));
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;

        restart_validator(&test_cluster, others[0]).await;
        assert_node_p2p_auth_keys(&validator_node(&test_cluster, others[0]), &overlap);
        restart_validator(&test_cluster, rotated).await;
        assert_node_p2p_auth_keys(&validator_node(&test_cluster, rotated), &overlap);
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;

        // Peers that take one of the keys show which one the validator uses.
        hold_to_one_key(&test_cluster, &peer_ids, rotated, &old_key);
        sleep(Duration::from_secs(5)).await;
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
        assert!(epoch_start.elapsed() < ROTATION_EPOCH_DURATION / 2);
        // The node checks its key every 10 seconds.
        let switched = ROTATION_EPOCH_DURATION / 2 + Duration::from_secs(15);
        sleep(switched.saturating_sub(epoch_start.elapsed())).await;
        hold_to_one_key(&test_cluster, &peer_ids, rotated, &new_key);
        sleep(Duration::from_secs(5)).await;
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;

        test_cluster.trigger_reconfiguration().await;
        assert_p2p_auth_keys(&test_cluster, &[(rotated, vec![new_key.clone()])]);
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
        restart_validator(&test_cluster, rotated).await;
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
        assert_p2p_liveness(&test_cluster).await;
    }

    /// A validator that is down from the epoch of its rotation into the next one starts with peers
    /// that take only its new key. From the middle of the epoch that it is in, it connects and
    /// catches up.
    #[sim_test]
    async fn p2p_validator_that_fell_behind_in_its_rotation_epoch_catches_up() {
        let _guard = enable_p2p_pq_auth(true);
        let (test_cluster, peer_ids, _, new_key, epoch_start) = cluster_in_rotation_epoch().await;
        let (rotated, others) = (peer_ids[0], &peer_ids[1..]);
        let name = validator_node(&test_cluster, rotated).with(|node| node.state().name);
        let epoch = node_epoch(&test_cluster.fullnode_handle.sui_node);

        test_cluster.stop_node(&name);
        reconfigure_with(&test_cluster, others).await;
        for other in others {
            assert_node_p2p_auth_keys(
                &validator_node(&test_cluster, *other),
                &[(rotated, vec![new_key.clone()])],
            );
        }

        test_cluster.start_node(&name).await;
        let node = validator_node(&test_cluster, rotated);
        assert_eq!(node_epoch(&node), epoch);
        wait_for_epoch(&node, epoch + 1).await;
        // Before the node is late, so the switch in the middle of the epoch connected it.
        assert!(epoch_start.elapsed() < ROTATION_EPOCH_DURATION * 3 / 2);
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
    }

    /// A validator registers its `next-pq-network-key` as its first key, and is down while the
    /// network enters the epoch in which that key takes effect. It has neither key on record and
    /// its peers take only the registered one. It tries that key, connects and catches up.
    #[sim_test]
    async fn p2p_validator_behind_the_epoch_of_its_first_key_catches_up() {
        let _guard = enable_p2p_pq_auth(true);
        let test_cluster =
            cluster_with_pq_network_keys_and_epoch_duration(Some(ROTATION_EPOCH_DURATION)).await;
        let start = Instant::now();
        let validators = validator_peer_ids_and_pq_keys(&test_cluster);
        let peer_ids: Vec<_> = validators.iter().map(|(peer_id, _)| *peer_id).collect();
        let (behind, others) = (peer_ids[0], &peer_ids[1..]);
        let next_key = next_network_key(&test_cluster, behind);
        register_network_key(&test_cluster, behind, &next_key).await;
        for (peer_id, keypair) in &validators[1..] {
            register_network_key(&test_cluster, *peer_id, keypair).await;
        }
        let name = validator_node(&test_cluster, behind).with(|node| node.state().name);
        let epoch = node_epoch(&test_cluster.fullnode_handle.sui_node);

        test_cluster.stop_node(&name);
        reconfigure_with(&test_cluster, others).await;
        for other in others {
            assert_node_p2p_auth_keys(
                &validator_node(&test_cluster, *other),
                &[(behind, vec![auth_public_key(&next_key)])],
            );
        }

        test_cluster.start_node(&name).await;
        let node = validator_node(&test_cluster, behind);
        assert_eq!(node_epoch(&node), epoch);
        wait_for_epoch(&node, epoch + 1).await;
        assert!(start.elapsed() < ROTATION_EPOCH_DURATION * 3 / 2);
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
    }

    /// A validator that is down from the epoch before its rotation until after the overlap epoch
    /// has only its old key on record. Its peers take only the new one. Once it is late, it tries
    /// that key, connects and catches up.
    #[sim_test]
    async fn p2p_validator_that_missed_its_rotation_epoch_catches_up() {
        let _guard = enable_p2p_pq_auth(true);
        let (test_cluster, validators, new_key) = cluster_before_rotation_epoch().await;
        let peer_ids: Vec<_> = validators.iter().map(|(peer_id, _)| *peer_id).collect();
        let (rotated, others) = (peer_ids[0], &peer_ids[1..]);
        let name = validator_node(&test_cluster, rotated).with(|node| node.state().name);
        let epoch = node_epoch(&test_cluster.fullnode_handle.sui_node);

        test_cluster.stop_node(&name);
        reconfigure_with(&test_cluster, others).await;
        reconfigure_with(&test_cluster, others).await;
        for other in others {
            assert_node_p2p_auth_keys(
                &validator_node(&test_cluster, *other),
                &[(rotated, vec![new_key.clone()])],
            );
        }

        test_cluster.start_node(&name).await;
        let node = validator_node(&test_cluster, rotated);
        assert_eq!(node_epoch(&node), epoch);
        wait_for_epoch(&node, epoch + 2).await;
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
    }

    /// With `p2p_pq_auth` off, the keys on record are not used on the p2p network.
    #[sim_test]
    async fn p2p_ignores_network_keys_on_record_when_flag_is_off() {
        let _guard = enable_p2p_pq_auth(false);
        let test_cluster = cluster_with_pq_network_keys().await;
        let validators = validator_peer_ids_and_pq_keys(&test_cluster);
        let peer_ids: Vec<_> = validators.iter().map(|(peer_id, _)| *peer_id).collect();

        for (peer_id, keypair) in &validators {
            register_network_key(&test_cluster, *peer_id, keypair).await;
        }
        test_cluster.trigger_reconfiguration().await;

        for node in test_cluster.all_node_handles() {
            node.with(|node| {
                let epoch_store = node.state().epoch_store_for_testing();
                assert!(!epoch_store.protocol_config().p2p_pq_auth());
                assert_eq!(
                    epoch_store
                        .epoch_start_state()
                        .get_peer_ids_to_pq_network_keys()
                        .len(),
                    validators.len()
                );
            });
        }
        assert_p2p_auth_keys(&test_cluster, &no_p2p_auth_keys(&peer_ids));
        wait_for_p2p_validator_connections(&test_cluster, &peer_ids, &[]).await;
        assert_p2p_liveness(&test_cluster).await;
    }
}

static TLS_PQ_AUTH_ONLY: AtomicBool = AtomicBool::new(false);

/// Consensus authenticates validators with the Network keys they have on record. Every
/// validator registers the key of its `pq-network-key`, and from the next epoch on
/// `tls_pq_auth_only` refuses every Ed25519 cert, so consensus makes progress only on the certs
/// of the recorded keys.
#[sim_test]
async fn consensus_authenticates_with_network_keys_on_record() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_tls_pq_auth_for_testing(true);
        config.set_consensus_pq_network_keys_for_testing(true);
        config.set_tls_pq_auth_only_for_testing(TLS_PQ_AUTH_ONLY.load(Ordering::Relaxed));
        config
    });
    let mut network_config = ConfigBuilder::new_with_temp_dir()
        .committee_size(NonZeroUsize::new(4).unwrap())
        .build();
    for (i, config) in network_config.validator_configs.iter_mut().enumerate() {
        let seed = SeedWithPath::new([i as u8 + 1; 32]);
        config.pq_network_key = Some(PqNetworkKeyWithPath::MlDsa44(seed));
    }
    let test_cluster = TestClusterBuilder::new()
        .set_network_config(network_config)
        .build()
        .await;

    let mut registered = BTreeMap::new();
    for validator in test_cluster.swarm.active_validators() {
        let node = validator.get_node_handle().unwrap();
        let seed = node.with(|node| pq_seed(&node.get_config().pq_network_key));
        let (name, key) = register_pq_network_key(&test_cluster, &node, seed).await;
        registered.insert(name, key);
    }

    TLS_PQ_AUTH_ONLY.store(true, Ordering::Relaxed);
    test_cluster.trigger_reconfiguration().await;

    for validator in test_cluster.swarm.active_validators() {
        validator.get_node_handle().unwrap().with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            assert!(epoch_store.protocol_config().tls_pq_auth_only());
            let committee = epoch_store
                .epoch_start_state()
                .get_consensus_committee_with_pq_network_keys(epoch_store.protocol_config());
            let recorded: BTreeMap<_, _> = committee
                .authorities()
                .map(|(_, authority)| {
                    let name =
                        AuthorityName::from_bytes(authority.authority_name.to_bytes()).unwrap();
                    match &authority.pq_network_key {
                        Some(consensus_config::PqNetworkPublicKey::MlDsa44(key)) => {
                            (name, key.clone())
                        }
                        None => panic!("{} has no key on record", authority.hostname),
                    }
                })
                .collect();
            assert_eq!(recorded, registered);
        });
    }

    // Both need consensus to commit in the epoch that only takes the recorded keys.
    let tx_builder = test_cluster.test_transaction_builder().await;
    let sender = tx_builder.sender();
    test_cluster
        .sign_and_execute_transaction(&tx_builder.transfer_sui(None, sender).build())
        .await;
    test_cluster.trigger_reconfiguration().await;
    TLS_PQ_AUTH_ONLY.store(false, Ordering::Relaxed);
}

/// The seed of `key`, which must be set.
fn pq_seed(key: &Option<PqNetworkKeyWithPath>) -> [u8; 32] {
    match key {
        Some(PqNetworkKeyWithPath::MlDsa44(seed)) => seed.seed(),
        None => panic!("the validator has no such pq network key configured"),
    }
}

/// Registers the ML-DSA-44 key of `seed` as the validator's Network key for the next epoch, and
/// returns the validator's name and the public key.
async fn register_pq_network_key(
    test_cluster: &TestCluster,
    node: &SuiNodeHandle,
    seed: [u8; 32],
) -> (AuthorityName, Vec<u8>) {
    let network = ValidatorPqPubkeyRole::Network;
    let (name, account_key_pair) = node.with(|node| {
        let config = node.get_config();
        (
            config.protocol_public_key(),
            config.account_key_pair.keypair().copy(),
        )
    });
    let address = SuiAddress::from(&account_key_pair.public());
    let keypair = MLDSA44KeyPair::from_bytes(&seed).unwrap();
    let (pubkey, proof_of_possession) =
        pq_pubkey_and_proof_of_possession(&keypair, network, address);
    let effects = execute_update_pq_pubkey(
        test_cluster,
        &account_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        network as u8,
        &pubkey,
        &proof_of_possession,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    (name, keypair.public().as_ref().to_vec())
}

/// A handle to the validator `name`. Tests that stop a validator don't keep handles, because a
/// handle keeps the stopped node's databases open.
#[cfg(msim)]
fn validator_handle(test_cluster: &TestCluster, name: &AuthorityName) -> SuiNodeHandle {
    test_cluster
        .swarm
        .node(name)
        .unwrap()
        .get_node_handle()
        .unwrap()
}

#[cfg(msim)]
fn validator_names(test_cluster: &TestCluster) -> Vec<AuthorityName> {
    test_cluster
        .swarm
        .active_validators()
        .map(|validator| validator.name())
        .collect()
}

/// The `consensus_pq_network_key_mismatch` value that the validator's consensus start for
/// `epoch` set. Waits until that start has finished.
#[cfg(msim)]
async fn pq_network_key_mismatch(
    test_cluster: &TestCluster,
    name: &AuthorityName,
    epoch: sui_types::committee::EpochId,
) -> i64 {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let started = validator_handle(test_cluster, name)
                .with_async(|node| node.consensus_pq_network_key_mismatch_for_testing())
                .await;
            if let Some((started_epoch, mismatch)) = started
                && started_epoch == epoch
            {
                return mismatch;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("consensus of {name} did not start for epoch {epoch}"))
}

/// Waits until the validator's address prober has reached each of `peers`' consensus addresses
/// in two probes in a row, which needs the committee's keys on record under `tls_pq_auth_only`.
/// A probe can't see which key the prober shows: in TLS 1.3 the client finishes before the
/// server checks its cert.
#[cfg(msim)]
async fn wait_for_consensus_probes(
    test_cluster: &TestCluster,
    prober: &AuthorityName,
    peers: &[AuthorityName],
) {
    let labels: Vec<_> = peers
        .iter()
        .map(|peer| {
            validator_handle(test_cluster, peer).with(|node| {
                sui_node::address_prober::consensus_peer_label_for_testing(
                    node.get_config().network_key_pair().public().0.to_bytes(),
                )
            })
        })
        .collect();
    let reachable = || {
        let metrics = validator_handle(test_cluster, prober)
            .with(|node| node.address_prober_metrics_for_testing());
        labels
            .iter()
            .map(|label| {
                metrics.attempts_value_for_testing(label, "consensus", "chain", "reachable")
            })
            .collect::<Vec<_>>()
    };
    let mut increased = vec![false; labels.len()];
    let mut previous = reachable();
    tokio::time::timeout(Duration::from_secs(60), async {
        while increased.iter().any(|increased| !increased) {
            sleep(Duration::from_secs(1)).await;
            let current = reachable();
            for (i, (current, previous)) in current.iter().zip(&previous).enumerate() {
                increased[i] |= current > previous && *previous > 0;
            }
            previous = current;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("{prober} did not keep reaching the consensus addresses of {peers:?}")
    });
}

/// Commits a transaction with the validator `stopped` down, so that the network needs the other
/// three validators, and starts it again.
#[cfg(msim)]
async fn commit_without(test_cluster: &TestCluster, stopped: &AuthorityName) {
    test_cluster.stop_node(stopped);
    let tx_builder = test_cluster.test_transaction_builder().await;
    let sender = tx_builder.sender();
    test_cluster
        .sign_and_execute_transaction(&tx_builder.transfer_sui(None, sender).build())
        .await;
    restart_node(test_cluster, stopped, false).await;
}

/// Starts the validator `name` again, stopping it first if `stop`.
#[cfg(msim)]
async fn restart_node(test_cluster: &TestCluster, name: &AuthorityName, stop: bool) {
    if stop {
        test_cluster.stop_node(name);
    }
    // Lets the stopped node release its databases.
    sleep(Duration::from_secs(5)).await;
    test_cluster.start_node(name).await;
}

/// A validator whose Network key on record is none of its configured keys reports it in
/// `consensus_pq_network_key_mismatch`, and the others report no mismatch.
#[cfg(msim)]
#[sim_test]
async fn validator_reports_a_pq_network_key_on_record_that_it_does_not_hold() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_consensus_pq_network_keys_for_testing(true);
        config
    });
    let mut network_config = ConfigBuilder::new_with_temp_dir()
        .committee_size(NonZeroUsize::new(4).unwrap())
        .build();
    for (i, config) in network_config.validator_configs.iter_mut().enumerate() {
        let seed = SeedWithPath::new([i as u8 + 1; 32]);
        config.pq_network_key = Some(PqNetworkKeyWithPath::MlDsa44(seed));
    }
    let test_cluster = TestClusterBuilder::new()
        .set_network_config(network_config)
        .build()
        .await;

    let names = validator_names(&test_cluster);
    let mismatched = names[0];
    register_pq_network_key(
        &test_cluster,
        &validator_handle(&test_cluster, &mismatched),
        [42; 32],
    )
    .await;
    for name in &names[1..] {
        let node = validator_handle(&test_cluster, name);
        let seed = node.with(|node| pq_seed(&node.get_config().pq_network_key));
        register_pq_network_key(&test_cluster, &node, seed).await;
    }
    test_cluster.trigger_reconfiguration().await;

    for name in &names {
        assert_eq!(
            pq_network_key_mismatch(&test_cluster, name, 1).await,
            (*name == mismatched) as i64,
            "{name}"
        );
    }
}

#[cfg(msim)]
static ROTATION_TLS_PQ_AUTH_ONLY: AtomicBool = AtomicBool::new(false);

/// A validator configured with a `pq-network-key` and a `next-pq-network-key` shows whichever of
/// them is on record in each epoch. Every validator registers its `pq-network-key`, and from
/// epoch 1 on `tls_pq_auth_only` refuses every Ed25519 cert. In epoch 1 the rotated validator
/// registers its `next-pq-network-key`, which takes effect in epoch 2. In both epochs no
/// validator reports a key mismatch, and a transaction commits with another validator stopped,
/// which takes the rotated validator's connections. In epoch 2 the address probers of the
/// rotated validator and of a validator that restarted mid-epoch reach every other validator's
/// consensus address.
#[cfg(msim)]
#[sim_test]
async fn consensus_switches_to_the_next_pq_network_key_when_it_is_on_record() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_tls_pq_auth_for_testing(true);
        config.set_consensus_pq_network_keys_for_testing(true);
        config.set_tls_pq_auth_only_for_testing(ROTATION_TLS_PQ_AUTH_ONLY.load(Ordering::Relaxed));
        config
    });
    let mut network_config = ConfigBuilder::new_with_temp_dir()
        .committee_size(NonZeroUsize::new(4).unwrap())
        .build();
    for (i, config) in network_config.validator_configs.iter_mut().enumerate() {
        let seed = SeedWithPath::new([i as u8 + 1; 32]);
        config.pq_network_key = Some(PqNetworkKeyWithPath::MlDsa44(seed));
    }
    network_config.validator_configs[0].next_pq_network_key =
        Some(PqNetworkKeyWithPath::MlDsa44(SeedWithPath::new([9; 32])));
    for config in &mut network_config.validator_configs {
        config
            .p2p_config
            .discovery
            .get_or_insert_with(Default::default)
            .use_get_known_peers_v3 = Some(true);
        config.address_prober = Some(sui_config::AddressProberConfig {
            good_interval: Some(Duration::from_secs(2)),
            failed_interval: Some(Duration::from_secs(2)),
            ..Default::default()
        });
    }
    let test_cluster = TestClusterBuilder::new()
        .set_network_config(network_config)
        .build()
        .await;

    let names = validator_names(&test_cluster);
    for name in &names {
        let node = validator_handle(&test_cluster, name);
        let seed = node.with(|node| pq_seed(&node.get_config().pq_network_key));
        register_pq_network_key(&test_cluster, &node, seed).await;
    }
    ROTATION_TLS_PQ_AUTH_ONLY.store(true, Ordering::Relaxed);
    test_cluster.trigger_reconfiguration().await;

    let rotated = *names
        .iter()
        .find(|name| {
            validator_handle(&test_cluster, name)
                .with(|node| node.get_config().next_pq_network_key.is_some())
        })
        .unwrap();
    let others: Vec<_> = names
        .iter()
        .copied()
        .filter(|name| *name != rotated)
        .collect();
    for name in &names {
        assert_eq!(
            pq_network_key_mismatch(&test_cluster, name, 1).await,
            0,
            "{name}"
        );
    }
    commit_without(&test_cluster, &others[0]).await;

    let rotated_node = validator_handle(&test_cluster, &rotated);
    let next_seed = rotated_node.with(|node| pq_seed(&node.get_config().next_pq_network_key));
    let (_, next_key) = register_pq_network_key(&test_cluster, &rotated_node, next_seed).await;
    drop(rotated_node);
    test_cluster.trigger_reconfiguration().await;

    for name in &names {
        validator_handle(&test_cluster, name).with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            assert!(epoch_store.protocol_config().tls_pq_auth_only());
            let committee = epoch_store
                .epoch_start_state()
                .get_consensus_committee_with_pq_network_keys(epoch_store.protocol_config());
            let recorded = committee
                .authorities()
                .find(|(_, authority)| authority.authority_name.to_bytes() == rotated.as_ref())
                .and_then(|(_, authority)| authority.pq_network_key.clone());
            assert_eq!(
                recorded,
                Some(consensus_config::PqNetworkPublicKey::MlDsa44(
                    next_key.clone()
                ))
            );
        });
        assert_eq!(
            pq_network_key_mismatch(&test_cluster, name, 2).await,
            0,
            "{name}"
        );
    }
    wait_for_consensus_probes(&test_cluster, &rotated, &others).await;

    // A validator that starts mid-epoch seeds its prober with the committee's keys on record.
    let restarted = others[1];
    restart_node(&test_cluster, &restarted, true).await;
    let restarted_peers: Vec<_> = names
        .iter()
        .copied()
        .filter(|name| *name != restarted)
        .collect();
    wait_for_consensus_probes(&test_cluster, &restarted, &restarted_peers).await;

    commit_without(&test_cluster, &others[2]).await;
    ROTATION_TLS_PQ_AUTH_ONLY.store(false, Ordering::Relaxed);
}

#[sim_test]
async fn test_transaction_expiration() {
    let test_cluster = TestClusterBuilder::new().build().await;
    test_cluster.trigger_reconfiguration().await;

    let (sender, gas) = test_cluster
        .wallet
        .get_one_gas_object()
        .await
        .unwrap()
        .unwrap();
    let rgp = test_cluster.get_reference_gas_price().await;
    let mut data = TestTransactionBuilder::new(sender, gas, rgp)
        .transfer_sui(Some(1), sender)
        .build();
    // Expired transaction returns an error
    let mut expired_data = data.clone();
    *expired_data.expiration_mut_for_testing() = TransactionExpiration::Epoch(0);
    let expired_transaction = test_cluster.wallet.sign_transaction(&expired_data).await;
    let result = test_cluster
        .wallet
        .execute_transaction_may_fail(expired_transaction)
        .await;
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains(&SuiErrorKind::TransactionExpired.to_string())
    );

    // Non expired transaction signed without issue
    *data.expiration_mut_for_testing() = TransactionExpiration::Epoch(10);
    let transaction = test_cluster.wallet.sign_transaction(&data).await;
    test_cluster
        .wallet
        .execute_transaction_may_fail(transaction)
        .await
        .unwrap();
}

// This test just starts up a cluster that reconfigures itself under 0 load.
#[sim_test]
async fn test_passive_reconfig() {
    do_test_passive_reconfig(None).await;
}

#[sim_test]
async fn test_passive_reconfig_mainnet_smoke_test() {
    do_test_passive_reconfig(Some(Chain::Mainnet)).await;
}

#[sim_test]
async fn test_passive_reconfig_testnet_smoke_test() {
    if sui_simulator::has_mainnet_protocol_config_override() {
        return;
    }
    do_test_passive_reconfig(Some(Chain::Testnet)).await;
}

#[sim_test]
async fn test_passive_reconfig_determinism() {
    do_test_passive_reconfig(None).await;
}

async fn do_test_passive_reconfig(chain: Option<Chain>) {
    telemetry_subscribers::init_for_testing();
    let _commit_root_state_digest = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_commit_root_state_digest_for_testing(true);
        config
    });
    ProtocolConfig::poison_get_for_min_version();

    let mut builder = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(10000);

    if let Some(chain) = chain {
        builder = builder.with_chain_override(chain);
    }

    let test_cluster = builder.build().await;

    let target_epoch: u64 = std::env::var("RECONFIG_TARGET_EPOCH")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(4);

    test_cluster.wait_for_epoch(Some(target_epoch)).await;

    test_cluster
        .swarm
        .validator_nodes()
        .next()
        .unwrap()
        .get_node_handle()
        .unwrap()
        .with(|node| {
            let commitments = node
                .state()
                .get_epoch_state_commitments(0)
                .unwrap()
                .unwrap();
            assert_eq!(commitments.len(), 1);
        });
}

// This test just starts up a cluster that reconfigures itself under 0 load.
#[cfg(msim)]
#[sim_test]
async fn test_create_advance_epoch_tx_race() {
    use std::sync::Arc;
    use sui_macros::{register_fail_point, register_fail_point_async};
    use tokio::sync::broadcast;
    use tracing::info;

    telemetry_subscribers::init_for_testing();
    sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

    // panic if we enter safe mode. If you remove the check for `is_tx_already_executed` in
    // AuthorityState::create_and_execute_advance_epoch_tx, this test should fail.
    register_fail_point("record_checkpoint_builder_is_safe_mode_metric", || {
        panic!("safe mode recorded");
    });

    // Intercept the specified async wait point on a given node, and wait there until a message
    // is sent from the given tx.
    let register_wait = |failpoint, node_id, tx: Arc<broadcast::Sender<()>>| {
        let node = sui_simulator::task::NodeId(node_id);
        register_fail_point_async(failpoint, move || {
            let cur_node = sui_simulator::current_simnode_id();
            let tx = tx.clone();
            async move {
                if cur_node == node {
                    let mut rx = tx.subscribe();

                    info!(
                        "waiting for test to send continuation signal for {}",
                        failpoint
                    );
                    rx.recv().await.unwrap();
                    info!("continuing {}", failpoint);
                }
            }
        });
    };

    // Set up wait points.
    let (change_epoch_delay_tx, _change_epoch_delay_rx) = broadcast::channel(1);
    let change_epoch_delay_tx = Arc::new(change_epoch_delay_tx);
    let (reconfig_delay_tx, _reconfig_delay_rx) = broadcast::channel(1);
    let reconfig_delay_tx = Arc::new(reconfig_delay_tx);

    // Test code runs in node 1 - node 2 is always a validator.
    let target_node = 2;
    register_wait(
        "change_epoch_tx_delay",
        target_node,
        change_epoch_delay_tx.clone(),
    );
    register_wait("reconfig_delay", target_node, reconfig_delay_tx.clone());

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(10000)
        .build()
        .await;

    test_cluster.wait_for_epoch(None).await;

    // Allow time for paused node to execute change epoch tx via state sync.
    sleep(Duration::from_secs(5)).await;

    // now release the pause, node will find that change epoch tx has already been executed.
    info!("releasing change epoch delay tx");
    change_epoch_delay_tx.send(()).unwrap();

    // proceeded with reconfiguration.
    sleep(Duration::from_secs(1)).await;
    reconfig_delay_tx.send(()).unwrap();

    // wait for reconfiguration to complete
    test_cluster.wait_for_epoch(None).await;
}

#[sim_test]
async fn test_reconfig_with_failing_validator() {
    sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

    let test_cluster = Arc::new(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(10000)
            .build()
            .await,
    );

    test_cluster
        .random_node_restarter()
        .with_kill_interval_secs(2, 4)
        .with_restart_delay_secs(2, 4)
        .run();

    let target_epoch: u64 = std::env::var("RECONFIG_TARGET_EPOCH")
        .ok()
        .map(|v| v.parse().unwrap())
        .unwrap_or(4);

    // A longer timeout is required, as restarts can cause reconfiguration to take longer.
    test_cluster
        .wait_for_epoch_with_timeout(Some(target_epoch), Duration::from_secs(90))
        .await;
}

#[sim_test]
async fn test_validator_candidate_pool_read() {
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut OsRng);
    let address: SuiAddress = (&new_validator.account_key_pair.public()).into();
    let test_cluster = TestClusterBuilder::new()
        .with_validator_candidates([address])
        .build()
        .await;
    add_validator_candidate(&test_cluster, &new_validator).await;
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap();
        let system_state_summary = system_state.clone().into_sui_system_state_summary();
        let staking_pool_id = get_validator_from_table(
            node.state().get_object_store().as_ref(),
            system_state_summary.validator_candidates_id,
            &address,
        )
        .unwrap()
        .staking_pool_id;
        let validator = get_validator_by_pool_id(
            node.state().get_object_store().as_ref(),
            &system_state,
            &system_state_summary,
            staking_pool_id,
        )
        .unwrap();
        assert_eq!(validator.sui_address, address);
    });
}

#[sim_test]
async fn test_inactive_validator_pool_read() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(5)
        .build()
        .await;
    // Pick the first validator.
    let validator = test_cluster.swarm.validator_node_handles().pop().unwrap();
    let address = validator.with(|node| node.get_config().sui_address());
    let staking_pool_id = test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary()
            .active_validators
            .iter()
            .find(|v| v.sui_address == address)
            .unwrap()
            .staking_pool_id
    });
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap();
        let system_state_summary = system_state.clone().into_sui_system_state_summary();
        // Validator is active. Check that we can find its summary by staking pool id.
        let validator = get_validator_by_pool_id(
            node.state().get_object_store().as_ref(),
            &system_state,
            &system_state_summary,
            staking_pool_id,
        )
        .unwrap();
        assert_eq!(validator.sui_address, address);
    });
    execute_remove_validator_tx(&test_cluster, &validator).await;

    test_cluster.trigger_reconfiguration().await;

    // Check that this node is no longer a validator.
    validator.with(|node| {
        assert!(
            node.state()
                .is_fullnode(&node.state().epoch_store_for_testing())
        );
    });

    // Check that the validator that just left now shows up in the inactive_validators,
    // and we can still deserialize it and get the inactive staking pool.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap();
        assert_eq!(
            system_state
                .get_current_epoch_committee()
                .committee()
                .num_members(),
            4
        );
        let system_state_summary = system_state.clone().into_sui_system_state_summary();
        let validator = get_validator_by_pool_id(
            node.state().get_object_store().as_ref(),
            &system_state,
            &system_state_summary,
            staking_pool_id,
        )
        .unwrap();
        assert_eq!(validator.sui_address, address);
        assert!(validator.staking_pool_deactivation_epoch.is_some());
    })
}

const VALIDATOR_STARTING_STAKE: u64 = 1_000_000_000_000_000; // 1M SUI

#[sim_test]
async fn test_reconfig_with_committee_change_basic() {
    // This test exercise the full flow of a validator joining the network, catch up and then leave.
    let initial_num_validators = 10;
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut OsRng);
    let address = (&new_validator.account_key_pair.public()).into();
    let mut test_cluster = TestClusterBuilder::new()
        .with_accounts(vec![AccountConfig {
            gas_amounts: vec![VALIDATOR_STARTING_STAKE * 1_000],
            address: None,
        }])
        .with_num_validators(initial_num_validators)
        .with_validator_candidates([address])
        .build()
        .await;

    // Get a single validator's stake and voting power. All of them are the same
    // in the `TestCluster`, so we can pick any.
    let total_stake = test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary()
            .total_stake
    });

    // Setting voting power to roughly ~ .20% of the total voting power, which
    // is higher than VALIDATOR_MIN_POWER_PHASE_1.
    let min_barrier = total_stake / 10_000 * 20;
    execute_add_validator_transactions(&mut test_cluster, &new_validator, Some(min_barrier)).await;

    test_cluster.trigger_reconfiguration().await;

    // Check that a new validator has joined the committee.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            initial_num_validators + 1
        );
    });
    let new_validator_handle = test_cluster.spawn_new_validator(new_validator).await;
    test_cluster.wait_for_epoch_all_nodes(1).await;

    new_validator_handle.with(|node| {
        assert!(
            node.state()
                .is_validator(&node.state().epoch_store_for_testing())
        );
    });

    execute_remove_validator_tx(&test_cluster, &new_validator_handle).await;
    test_cluster.trigger_reconfiguration().await;
    test_cluster.fullnode_handle.sui_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            initial_num_validators
        );
    });
}

/// A validator that leaves the committee must release the store of its last epoch as a
/// validator, even though it keeps running as a non-validator.
#[sim_test]
async fn test_epoch_store_released_after_leaving_committee() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(2)
        .build()
        .await;

    let handle = test_cluster
        .swarm
        .validator_nodes()
        .next()
        .unwrap()
        .get_node_handle()
        .unwrap();
    let epoch_store = handle.with(|node| Arc::downgrade(&*node.state().epoch_store_for_testing()));

    execute_remove_validator_tx(&test_cluster, &handle).await;
    test_cluster.trigger_reconfiguration().await;
    handle.with(|node| {
        assert!(
            !node
                .state()
                .is_validator(&node.state().epoch_store_for_testing())
        )
    });

    // Bounded holders (e.g. in-flight RPCs) may take a little while to finish.
    let deadline = Instant::now() + Duration::from_secs(120);
    while epoch_store.strong_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "epoch store of the removed validator's last validator epoch was not released"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[sim_test]
async fn test_reconfig_with_voting_power_decrease() {
    // This test exercise the full flow of a validator joining the network, catch up and then leave.
    // Validator starts with .12% of the total voting power and then decreases to below the threshold.
    let initial_num_validators = 10;
    let new_validator = ValidatorGenesisConfigBuilder::new()
        .with_stake(0)
        .build(&mut OsRng);

    let address = (&new_validator.account_key_pair.public()).into();
    let mut test_cluster = TestClusterBuilder::new()
        .with_validators(
            (0..10)
                .map(|_| {
                    ValidatorGenesisConfigBuilder::new()
                        .with_stake(VALIDATOR_STARTING_STAKE)
                        .build(&mut OsRng)
                })
                .collect(),
        )
        .with_accounts(vec![AccountConfig {
            gas_amounts: vec![DEFAULT_GAS_AMOUNT * initial_num_validators as u64 * 3],
            address: None,
        }])
        .with_num_validators(initial_num_validators)
        .with_validator_candidates([address])
        .build()
        .await;

    // Get total stake of validators in the system, their addresses and the grace period.
    let (total_stake, initial_validators, low_stake_grace_period) =
        test_cluster.fullnode_handle.sui_node.with(|node| {
            let system_state = node
                .state()
                .get_sui_system_state_object_for_testing()
                .unwrap()
                .into_sui_system_state_summary();

            (
                system_state.total_stake,
                system_state
                    .active_validators
                    .iter()
                    .map(|v| v.sui_address)
                    .collect::<Vec<_>>(),
                system_state.validator_low_stake_grace_period,
            )
        });

    // Setting voting power to roughly ~ .20% of the total voting power.
    // This allows us to achieve the following by halving:
    // 0. .20% > VALIDATOR_MIN_POWER_PHASE_1
    // 1. .10% > VALIDATOR_LOW_POWER_PHASE_1
    // 2. .5%  > VALIDATOR_VERY_LOW_POWER_PHASE_1
    let min_join_stake = total_stake * 20 / 10_000;
    let default_stake = total_stake / initial_num_validators as u64;

    execute_add_validator_transactions(&mut test_cluster, &new_validator, Some(min_join_stake))
        .await;

    let _new_validator_handle = test_cluster.spawn_new_validator(new_validator).await;

    test_cluster.trigger_reconfiguration().await;

    // Check that a new validator has joined the committee.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            initial_num_validators + 1
        );
    });

    // Double the stake of every other validator, stake just as much as they had.
    execute_add_stake_transaction(
        &mut test_cluster,
        initial_validators
            .iter()
            .map(|address| (*address, default_stake))
            .collect::<Vec<_>>(),
    )
    .await;

    test_cluster.trigger_reconfiguration().await;

    // Find the candidate in the `active_validators` set, and check that the
    // voting power has decreased. Panics if the candidate is not found.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary();

        let candidate = system_state
            .active_validators
            .iter()
            .find(|v| v.sui_address == address);

        assert!(candidate.is_some());
        let candidate = candidate.unwrap();

        // Check that the validator voting power has decreased just below the
        // "min" threshold but not below the "low" threshold.
        // Yet the candidate is not at risk.
        assert!(candidate.voting_power < VALIDATOR_MIN_POWER_PHASE_1);
        assert!(candidate.voting_power > VALIDATOR_LOW_POWER_PHASE_1);
        assert_eq!(system_state.at_risk_validators.len(), 0);
    });

    // Double validators' stake once again, and check that the new validator is now at risk.
    // Double the stake of every other validator, stake just as much as they had.
    execute_add_stake_transaction(
        &mut test_cluster,
        initial_validators
            .iter()
            .map(|address| (*address, default_stake))
            .collect::<Vec<_>>(),
    )
    .await;

    test_cluster.trigger_reconfiguration().await;

    // list stakes and voting powers
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary();

        let candidate = system_state
            .active_validators
            .iter()
            .find(|v| v.sui_address == address)
            .unwrap()
            .clone();

        // Check that the validator voting power has decreased just below the
        // "min" threshold and also below the "low" threshold.
        // Yet the candidate is not at risk.
        assert!(candidate.voting_power < VALIDATOR_MIN_POWER_PHASE_1);
        assert!(candidate.voting_power < VALIDATOR_LOW_POWER_PHASE_1);
        assert!(candidate.voting_power > VALIDATOR_VERY_LOW_POWER_PHASE_1);
        assert_eq!(system_state.at_risk_validators.len(), 1);
    });

    // Wait for the grace period to expire.
    for _ in 0..low_stake_grace_period {
        test_cluster.trigger_reconfiguration().await;
    }

    // Check that the validator has been kicked out as risky.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        assert_eq!(
            node.state()
                .get_sui_system_state_object_for_testing()
                .unwrap()
                .into_sui_system_state_summary()
                .active_validators
                .len(),
            initial_num_validators
        )
    });
}

#[sim_test]
async fn test_reconfig_with_voting_power_decrease_immediate_removal() {
    // This test exercise the full flow of a validator joining the network, catch up and then leave.
    // Validator starts with .12% of the total voting power and then decreases to below the threshold.
    let initial_num_validators = 10;
    let initial_validators = (0..10)
        .map(|_| {
            ValidatorGenesisConfigBuilder::new()
                .with_stake(VALIDATOR_STARTING_STAKE)
                .build(&mut OsRng)
        })
        .collect::<Vec<_>>();
    let new_validator = ValidatorGenesisConfigBuilder::new()
        .with_stake(0)
        .build(&mut OsRng);

    let address = (&new_validator.account_key_pair.public()).into();
    let mut test_cluster = TestClusterBuilder::new()
        .with_validators(initial_validators)
        .with_accounts(vec![AccountConfig {
            gas_amounts: vec![DEFAULT_GAS_AMOUNT * initial_num_validators as u64 * 4],
            address: None,
        }])
        .with_num_validators(initial_num_validators)
        .with_validator_candidates([address])
        .build()
        .await;

    // Get total stake of validators in the system, their addresses and the grace period.
    let (total_stake, mut initial_validators) =
        test_cluster.fullnode_handle.sui_node.with(|node| {
            let system_state = node
                .state()
                .get_sui_system_state_object_for_testing()
                .unwrap()
                .into_sui_system_state_summary();

            (
                system_state.total_stake,
                system_state
                    .active_validators
                    .iter()
                    .map(|v| v.sui_address)
                    .collect::<Vec<_>>(),
            )
        });

    // Setting voting power to roughly ~ .15% of the total voting power.
    // If stake of other validators increases 4x, the new validator's
    // voting power will decrease to below the very low threshold.
    let min_join_stake = total_stake * 15 / 10_000;

    execute_add_validator_transactions(&mut test_cluster, &new_validator, Some(min_join_stake))
        .await;

    let _new_validator_handle = test_cluster.spawn_new_validator(new_validator).await;

    test_cluster.trigger_reconfiguration().await;

    // Check that a new validator has joined the committee.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        assert_eq!(
            node.state()
                .epoch_store_for_testing()
                .committee()
                .num_members(),
            initial_num_validators + 1
        );
    });

    // x4 the stake of every other validator, lowering the new validator's
    // voting power below the very low threshold, resulting in immediate removal
    // from the committee at the next reconfiguration.
    execute_add_stake_transaction(
        &mut test_cluster,
        initial_validators
            .iter()
            .map(|address| (*address, VALIDATOR_STARTING_STAKE * 3))
            .collect::<Vec<_>>(),
    )
    .await;

    test_cluster.trigger_reconfiguration().await;

    // Check that the validator has been kicked out.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let mut active_validators = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary()
            .active_validators
            .iter()
            .map(|v| v.sui_address)
            .collect::<Vec<_>>();

        assert_eq!(active_validators.len(), initial_num_validators);
        active_validators.sort();
        initial_validators.sort();
        assert_eq!(active_validators, initial_validators);
    });
}

#[sim_test]
async fn test_reconfig_with_committee_change_stress() {
    do_test_reconfig_with_committee_change_stress().await;
}

async fn do_test_reconfig_with_committee_change_stress() {
    let mut candidates = (0..6)
        .map(|_| ValidatorGenesisConfigBuilder::new().build(&mut OsRng))
        .collect::<Vec<_>>();
    let addresses = candidates
        .iter()
        .map(|c| (&c.account_key_pair.public()).into())
        .collect::<Vec<SuiAddress>>();
    let mut test_cluster = TestClusterBuilder::new()
        .with_accounts(vec![AccountConfig {
            gas_amounts: vec![DEFAULT_GAS_AMOUNT * 10],
            address: None,
        }])
        .with_num_validators(7)
        .with_validator_candidates(addresses)
        .with_num_unpruned_validators(2)
        .build()
        .await;

    let mut cur_epoch = 0;

    while let Some(v1) = candidates.pop() {
        let v2 = candidates.pop().unwrap();
        execute_add_validator_transactions(&mut test_cluster, &v1, None).await;
        execute_add_validator_transactions(&mut test_cluster, &v2, None).await;
        let mut removed_validators = vec![];
        for v in test_cluster
            .swarm
            .active_validators()
            // Skip removal of any non-pruning validators from the committee.
            // Until we have archival solution, we need to have some validators that do not prune,
            // otherwise new validators to the committee will not be able to catch up to the network
            // TODO: remove and replace with usage of archival solution
            .filter(|node| {
                node.config()
                    .authority_store_pruning_config
                    .num_epochs_to_retain_for_checkpoints()
                    .is_some()
            })
            .take(2)
        {
            let h = v.get_node_handle().unwrap();
            removed_validators.push(h.state().name);
            execute_remove_validator_tx(&test_cluster, &h).await;
        }
        let handle1 = test_cluster.spawn_new_validator(v1).await;
        let handle2 = test_cluster.spawn_new_validator(v2).await;

        tokio::join!(
            test_cluster.wait_for_epoch_on_node(&handle1, Some(cur_epoch), Duration::from_secs(60)),
            test_cluster.wait_for_epoch_on_node(&handle2, Some(cur_epoch), Duration::from_secs(60))
        );

        test_cluster.trigger_reconfiguration().await;
        let committee = test_cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.state().epoch_store_for_testing().committee().clone());
        cur_epoch = committee.epoch();
        assert_eq!(committee.num_members(), 7);
        assert!(committee.authority_exists(&handle1.state().name));
        assert!(committee.authority_exists(&handle2.state().name));
        removed_validators
            .iter()
            .all(|v| !committee.authority_exists(v));
    }
}

#[cfg(msim)]
#[sim_test]
async fn test_epoch_flag_upgrade() {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use sui_core::authority::epoch_start_configuration::EpochFlag;
    use sui_core::authority::epoch_start_configuration::EpochStartConfigTrait;
    use sui_macros::register_fail_point_arg;

    let initial_flags_nodes = Arc::new(Mutex::new(HashSet::new()));
    register_fail_point_arg("initial_epoch_flags", move || {
        // only alter flags on each node once
        let current_node = sui_simulator::current_simnode_id();

        // override flags on up to 2 nodes.
        let mut initial_flags_nodes = initial_flags_nodes.lock().unwrap();
        if initial_flags_nodes.len() >= 2 || !initial_flags_nodes.insert(current_node) {
            return None;
        }

        let flags: Vec<EpochFlag> = EpochFlag::mandatory_flags();
        Some(flags)
    });

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(30000)
        .build()
        .await;

    let mut all_flags = vec![];
    for node in test_cluster.all_node_handles() {
        all_flags.push(node.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .epoch_start_config()
                .flags()
                .to_vec()
        }));
    }
    all_flags.iter_mut().for_each(|flags| flags.sort());
    all_flags.sort();
    all_flags.dedup();
    assert_eq!(
        all_flags.len(),
        2,
        "expected 2 different sets of flags: {:?}",
        all_flags
    );

    test_cluster.wait_for_epoch_all_nodes(1).await;

    let mut any_empty = false;
    for node in test_cluster.all_node_handles() {
        any_empty = any_empty
            || node.with(|node| {
                node.state()
                    .epoch_store_for_testing()
                    .epoch_start_config()
                    .flags()
                    .is_empty()
            });
    }
    assert!(!any_empty);

    sleep(Duration::from_secs(15)).await;

    test_cluster.stop_all_validators().await;
    test_cluster.start_all_validators().await;

    test_cluster.wait_for_epoch_all_nodes(2).await;
}

#[cfg(msim)]
#[sim_test]
async fn safe_mode_reconfig_test() {
    use sui_test_transaction_builder::make_staking_transaction;
    use sui_types::sui_system_state::advance_epoch_result_injection;

    const EPOCH_DURATION: u64 = 10000;

    // Inject failure at epoch change 1 -> 2.
    advance_epoch_result_injection::set_override(Some((2, 3)));

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(EPOCH_DURATION)
        .build()
        .await;

    let system_state = test_cluster
        .fullnode_handle
        .sui_node
        .state()
        .get_sui_system_state_object_for_testing()
        .unwrap();

    // On startup, we should be at V1.
    assert_eq!(system_state.system_state_version(), 1);
    assert_eq!(system_state.epoch(), 0);

    // Wait for regular epoch change to happen once. Migration from V1 to V2 should happen here.
    let system_state = test_cluster.wait_for_epoch(Some(1)).await;
    assert!(!system_state.safe_mode());
    assert_eq!(system_state.epoch(), 1);
    assert_eq!(system_state.system_state_version(), 2);

    let prev_epoch_start_timestamp = system_state.epoch_start_timestamp_ms();

    // We are going to enter safe mode so set the expectation right.
    test_cluster.set_safe_mode_expected(true);

    // Reconfig again and check that we are in safe mode now.
    let system_state = test_cluster.wait_for_epoch(Some(2)).await;
    assert!(system_state.safe_mode());
    assert_eq!(system_state.epoch(), 2);
    // Check that time is properly set even in safe mode.
    assert!(system_state.epoch_start_timestamp_ms() >= prev_epoch_start_timestamp + EPOCH_DURATION);

    // Try a staking transaction.
    let validator_address = system_state
        .into_sui_system_state_summary()
        .active_validators[0]
        .sui_address;
    let txn = make_staking_transaction(&test_cluster.wallet, validator_address).await;
    test_cluster.execute_transaction(txn).await;

    // Now remove the override and check that in the next epoch we are no longer in safe mode.
    test_cluster.set_safe_mode_expected(false);

    let system_state = test_cluster.wait_for_epoch(Some(3)).await;
    assert!(!system_state.safe_mode());
    assert_eq!(system_state.epoch(), 3);
    assert_eq!(system_state.system_state_version(), 2);
}

async fn add_validator_candidate(
    test_cluster: &TestCluster,
    new_validator: &ValidatorGenesisConfig,
) {
    let cur_validator_candidate_count = test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary()
            .validator_candidates_size
    });
    let address = (&new_validator.account_key_pair.public()).into();
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();

    let tx =
        TestTransactionBuilder::new(address, gas, test_cluster.get_reference_gas_price().await)
            .call_request_add_validator_candidate(
                &new_validator.to_validator_info_with_random_name().into(),
            )
            .build_and_sign(&new_validator.account_key_pair);
    test_cluster.execute_transaction(tx).await;

    // Check that the candidate can be found in the candidate table now.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap();
        let system_state_summary = system_state.into_sui_system_state_summary();
        assert_eq!(
            system_state_summary.validator_candidates_size,
            cur_validator_candidate_count + 1
        );
    });
}

async fn execute_remove_validator_tx(test_cluster: &TestCluster, handle: &SuiNodeHandle) {
    let address = handle.with(|node| node.get_config().sui_address());
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();

    let rgp = test_cluster.get_reference_gas_price().await;
    let tx = handle.with(|node| {
        TestTransactionBuilder::new(address, gas, rgp)
            .call_request_remove_validator()
            .build_and_sign(node.get_config().account_key_pair.keypair())
    });
    test_cluster.execute_transaction(tx).await;
}

/// Execute a single stake transaction to add stake to a validator.
async fn execute_add_stake_transaction(
    test_cluster: &mut TestCluster,
    stakes: Vec<(SuiAddress, u64)>,
) {
    let (address, gas) = test_cluster
        .wallet
        .get_one_gas_object()
        .await
        .unwrap()
        .unwrap();

    let rgp = test_cluster.get_reference_gas_price().await;
    let mut tx_builder = TestTransactionBuilder::new(address, gas, rgp);
    let tx = {
        let ptb = tx_builder.ptb_builder_mut();
        let system_arg = ptb.obj(ObjectArg::SUI_SYSTEM_MUT).unwrap();

        stakes.into_iter().for_each(|(stake_for, stake_amount)| {
            let amt_arg = ptb.pure(stake_amount).unwrap();
            let stake_arg = ptb.command(Command::SplitCoins(Argument::GasCoin, vec![amt_arg]));
            let stake_for_arg = ptb.pure(stake_for).unwrap();

            ptb.command(Command::MoveCall(Box::new(ProgrammableMoveCall {
                package: SUI_SYSTEM_PACKAGE_ID,
                module: "sui_system".to_string(),
                function: "request_add_stake".to_string(),
                arguments: vec![system_arg, stake_arg, stake_for_arg],
                type_arguments: vec![],
            })));
        });

        tx_builder.build()
    };

    let _response = test_cluster
        .execute_transaction(test_cluster.wallet.sign_transaction(&tx).await)
        .await;
}

/// Execute a sequence of transactions to add a validator, including adding candidate, adding stake
/// and activate the validator.
/// It does not however trigger reconfiguration yet.
async fn execute_add_validator_transactions(
    test_cluster: &mut TestCluster,
    new_validator: &ValidatorGenesisConfig,
    stake_amount: Option<u64>,
) {
    let pending_active_count = test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap();
        system_state
            .get_pending_active_validators(node.state().get_object_store().as_ref())
            .unwrap()
            .len()
    });
    add_validator_candidate(test_cluster, new_validator).await;

    let address = (&new_validator.account_key_pair.public()).into();

    execute_add_stake_transaction(
        test_cluster,
        vec![(address, stake_amount.unwrap_or(DEFAULT_GAS_AMOUNT))],
    )
    .await;

    assert!(
        try_request_add_validator(test_cluster, new_validator)
            .await
            .unwrap()
            .0
            .status()
            .is_ok()
    );

    // Check that we can get the pending validator from 0x5.
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let system_state = node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap();
        let pending_active_validators = system_state
            .get_pending_active_validators(node.state().get_object_store().as_ref())
            .unwrap();
        assert_eq!(pending_active_validators.len(), pending_active_count + 1);
        assert_eq!(
            pending_active_validators[pending_active_validators.len() - 1].sui_address,
            address
        );
    });
}

async fn try_request_add_validator(
    test_cluster: &TestCluster,
    new_validator: &ValidatorGenesisConfig,
) -> Result<(TransactionEffects, TransactionEvents), anyhow::Error> {
    let address = (&new_validator.account_key_pair.public()).into();
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();

    let rgp = test_cluster.get_reference_gas_price().await;
    let tx = TestTransactionBuilder::new(address, gas, rgp)
        .call_request_add_validator()
        .build_and_sign(&new_validator.account_key_pair);

    // Retry for up to 20 seconds with 5 second timeout per attempt. New validators
    // may join consensus late and need time to catch up before their transactions
    // can be sequenced.
    let start = std::time::Instant::now();
    let retry_timeout = std::time::Duration::from_secs(20);
    let attempt_timeout = std::time::Duration::from_secs(5);
    loop {
        match tokio::time::timeout(
            attempt_timeout,
            test_cluster.execute_transaction_directly(&tx),
        )
        .await
        {
            Ok(Ok((_digest, effects))) => {
                return Ok((effects, TransactionEvents::default()));
            }
            Ok(Err(e)) => {
                if start.elapsed() >= retry_timeout {
                    return Err(e.into());
                }
            }
            Err(_timeout) => {
                if start.elapsed() >= retry_timeout {
                    return Err(anyhow::anyhow!("Timeout waiting for transaction effects"));
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

// Tests the epoch close deadline failsafe end-to-end: deferred transactions that no loader
// will ever schedule (injected to simulate an invariant-breaking bug) block the epoch from
// closing until the deadline, at which point every validator abandons them, fires the
// expected debug_fatal, and the cluster still reconfigures. An abandoned transaction can
// then be resubmitted in the new epoch.
//
// The injected state is deliberately DIVERGENT — every validator gets a different
// transaction under a different deferral key. A bug that breaks deferred-transaction
// scheduling cannot be assumed to corrupt every validator identically, and the failsafe
// must not let local deferred state leak into consensus-critical output. Successful
// checkpoint certification (and hence the epoch change) is the proof: if the forced close
// surfaced any of the divergent state into checkpoint contents, no 2f+1 quorum could form
// on one checkpoint digest and the epoch change would never certify.
#[cfg(msim)]
#[sim_test]
async fn test_epoch_close_deadline_unsticks_divergent_stuck_deferred_transactions() {
    use mysten_common::register_debug_fatal_handler;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use sui_core::authority::transaction_deferral::DeferralKey;
    use sui_types::executable_transaction::{
        VerifiedExecutableTransaction, VerifiedExecutableTransactionWithAliases,
    };
    use sui_types::transaction::VerifiedTransaction;

    telemetry_subscribers::init_for_testing();

    let deadline_fired = Arc::new(AtomicUsize::new(0));
    let deadline_fired_clone = deadline_fired.clone();
    register_debug_fatal_handler!(
        "Epoch close deadline reached with unscheduled deferred transactions",
        move || {
            deadline_fired_clone.fetch_add(1, Ordering::Relaxed);
        }
    );

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut cfg| {
        cfg.set_epoch_close_deadline_ms_for_testing(5_000);
        cfg
    });

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(20_000)
        .build()
        .await;

    let (sender, gas) = test_cluster
        .wallet
        .get_one_gas_object()
        .await
        .unwrap()
        .unwrap();
    let rgp = test_cluster.get_reference_gas_price().await;

    // One distinct transaction per validator (different transfer amounts yield different
    // digests; they share a gas object, but only one is ever actually executed).
    let num_validators = test_cluster.swarm.active_validators().count();
    let mut txs = Vec::new();
    for i in 0..num_validators {
        let tx_data = TestTransactionBuilder::new(sender, gas, rgp)
            .transfer_sui(Some(1 + i as u64), sender)
            .build();
        txs.push(test_cluster.wallet.sign_transaction(&tx_data).await);
    }

    // Inject each transaction as a deferred entry no loader will pick up (far-future
    // ConsensusRound key) on its validator, while still in epoch 0 — a different
    // transaction under a different key on every validator.
    for (i, node) in test_cluster.swarm.active_validators().enumerate() {
        let tx = txs[i].clone();
        node.get_node_handle().unwrap().with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            assert_eq!(
                epoch_store.epoch(),
                0,
                "must inject before the epoch closes"
            );
            let executable = VerifiedExecutableTransaction::new_from_consensus(
                VerifiedTransaction::new_unchecked(tx),
                epoch_store.epoch(),
            );
            epoch_store.insert_deferred_transactions_for_test(
                DeferralKey::new_for_consensus_round(u64::MAX, 1 + i as u64),
                vec![VerifiedExecutableTransactionWithAliases::no_aliases(
                    executable,
                )],
            );
        });
    }

    // Without the deadline failsafe the epoch can never close and this times out; with a
    // divergence bug in the failsafe, checkpoint certification would stall and this would
    // also time out.
    test_cluster
        .wait_for_epoch_with_timeout(Some(1), Duration::from_secs(120))
        .await;

    // Exactly one firing per validator: the deadline reports abandonment only on the close
    // edge, and post-close commits (which keep flowing until the epoch change) must not
    // re-fire it.
    assert_eq!(
        deadline_fired.load(Ordering::Relaxed),
        num_validators,
        "the epoch close deadline debug_fatal must fire exactly once per validator"
    );

    // The abandoned transactions were dropped, not executed: no validator has effects for
    // the transaction it abandoned.
    for (i, node) in test_cluster.swarm.active_validators().enumerate() {
        let digest = *txs[i].digest();
        node.get_node_handle().unwrap().with(|node| {
            assert!(
                node.state()
                    .get_transaction_cache_reader()
                    .get_executed_effects(&digest)
                    .is_none()
            );
        });
    }

    // The abandoned transaction was never executed, so it can be resubmitted as-is in the
    // new epoch.
    test_cluster.execute_transaction(txs.pop().unwrap()).await;
}

fn pq_pubkey_and_proof_of_possession(
    keypair: &MLDSA44KeyPair,
    role: ValidatorPqPubkeyRole,
    address: SuiAddress,
) -> (Vec<u8>, Vec<u8>) {
    let pubkey = ValidatorPqPublicKey::MLDSA44(keypair.public().clone()).to_bytes();
    let proof_of_possession = generate_pq_proof_of_possession(keypair, role, address);
    (pubkey, proof_of_possession.as_ref().to_vec())
}

async fn execute_update_pq_pubkey(
    test_cluster: &TestCluster,
    account_key_pair: &SuiKeyPair,
    function: &'static str,
    role: u8,
    pubkey: &[u8],
    proof_of_possession: &[u8],
) -> TransactionEffects {
    execute_sui_system_call(
        test_cluster,
        account_key_pair,
        function,
        vec![
            CallArg::Pure(bcs::to_bytes(&role).unwrap()),
            CallArg::Pure(bcs::to_bytes(pubkey).unwrap()),
            CallArg::Pure(bcs::to_bytes(proof_of_possession).unwrap()),
        ],
    )
    .await
}

async fn execute_sui_system_call(
    test_cluster: &TestCluster,
    account_key_pair: &SuiKeyPair,
    function: &'static str,
    args: Vec<CallArg>,
) -> TransactionEffects {
    let address = SuiAddress::from(&account_key_pair.public());
    let gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(address)
        .await
        .unwrap()
        .unwrap();
    let rgp = test_cluster.get_reference_gas_price().await;
    let tx = TestTransactionBuilder::new(address, gas, rgp)
        .move_call(
            SUI_SYSTEM_PACKAGE_ID,
            "sui_system",
            function,
            [vec![CallArg::SUI_SYSTEM_MUT], args].concat(),
        )
        .build_and_sign(account_key_pair);
    let (effects, _) = test_cluster
        .execute_transaction_return_raw_effects(tx)
        .await
        .unwrap();
    effects
}

fn assert_abort(effects: &TransactionEffects, module: &str, code: u64) {
    assert!(
        matches!(
            effects.status(),
            ExecutionStatus::Failure(failure)
                if matches!(
                    &failure.error,
                    ExecutionFailureStatus::MoveAbort(location, abort_code)
                        if location.module.name().as_str() == module && *abort_code == code
                )
        ),
        "expected abort code {code} in the {module} module, got {:?}",
        effects.status()
    );
}

fn next_epoch_pq_network_key(
    test_cluster: &TestCluster,
    authority: &AuthorityName,
) -> Option<Vec<u8>> {
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let state = node.state();
        state
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .next_epoch_pq_network_key(state.get_object_store().as_ref(), authority)
            .unwrap()
            .map(|pubkey| pubkey.to_bytes())
    })
}

fn read_pq_pubkey(
    test_cluster: &TestCluster,
    address: SuiAddress,
    role: ValidatorPqPubkeyRole,
    next_epoch: bool,
) -> Option<Vec<u8>> {
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let validators = match node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
        {
            SuiSystemState::V1(system_state) => system_state.validators,
            SuiSystemState::V2(system_state) => system_state.validators,
            #[cfg(msim)]
            _ => panic!("unexpected system state version"),
        };
        let validator = validators
            .active_validators
            .iter()
            .find(|validator| validator.metadata.sui_address == address)
            .unwrap();
        let read = if next_epoch {
            get_validator_next_epoch_pq_public_key
        } else {
            get_validator_pq_public_key
        };
        let state = node.state();
        let object_store = state.get_object_store().as_ref();
        let pubkey = read(object_store, &validator.metadata, role)
            .unwrap()
            .map(|pubkey| pubkey.to_bytes());
        // The reader returns `None` for a stored key that it cannot parse. With this check,
        // `None` means that the registry stores no key.
        assert_eq!(
            pubkey,
            stored_pq_pubkey_bytes(object_store, &validator.metadata, role, next_epoch)
        );
        pubkey
    })
}

/// Rust version of the Move type `sui_system::validator::PqPubkeyKey`.
#[derive(Serialize, Deserialize)]
struct PqPubkeyKey {
    role: u8,
    next_epoch: bool,
}

/// Reads the bytes that the registry stores for a key, without parsing them.
fn stored_pq_pubkey_bytes(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
    role: ValidatorPqPubkeyRole,
    next_epoch: bool,
) -> Option<Vec<u8>> {
    let key_type = TypeTag::Struct(Box::new(StructTag {
        address: SUI_SYSTEM_ADDRESS,
        module: ident_str!("validator").to_owned(),
        name: ident_str!("PqPubkeyKey").to_owned(),
        type_params: vec![],
    }));
    let key = PqPubkeyKey {
        role: role as u8,
        next_epoch,
    };
    let parent = metadata.extra_fields.id.id.bytes;
    let field_id =
        derive_dynamic_field_id(parent, &key_type, &bcs::to_bytes(&key).unwrap()).unwrap();
    let field = object_store.get_object(&field_id)?;
    let field: Field<PqPubkeyKey, Vec<u8>> = field.to_rust().unwrap();
    Some(field.value)
}

fn enable_validator_pq_pubkeys(enabled: bool) -> sui_protocol_config::OverrideGuard {
    ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(enabled);
        config
    })
}

fn validator_account_key_pairs(test_cluster: &TestCluster) -> Vec<SuiKeyPair> {
    test_cluster
        .swarm
        .active_validators()
        .map(|validator| {
            validator
                .get_node_handle()
                .unwrap()
                .with(|node| node.get_config().account_key_pair.keypair().copy())
        })
        .collect()
}

fn validator_account_key_pair(test_cluster: &TestCluster) -> SuiKeyPair {
    validator_account_key_pairs(test_cluster).swap_remove(0)
}

const NEXT_EPOCH_PQ_PUBKEY_FUNCTION: &str = "update_validator_next_epoch_pq_pubkey";
const CANDIDATE_PQ_PUBKEY_FUNCTION: &str = "update_candidate_validator_pq_pubkey";

// Abort codes of `sui_system::validator`.
const E_PQ_PUBKEY_NOT_SUPPORTED: u64 = 22;
const E_INVALID_PQ_PUBKEY: u64 = 23;
const E_INVALID_PQ_PUBKEY_PROOF_OF_POSSESSION: u64 = 24;
const E_INVALID_PQ_PUBKEY_ROLE: u64 = 25;
// Abort code of `sui_system::validator_set`.
const E_DUPLICATE_PQ_PUBKEY: u64 = 16;

#[sim_test]
async fn test_validator_pq_pubkey_rotation() {
    let _guard = enable_validator_pq_pubkeys(true);
    let test_cluster = TestClusterBuilder::new().build().await;
    let account_key_pair = validator_account_key_pair(&test_cluster);
    let address = SuiAddress::from(&account_key_pair.public());
    let network = ValidatorPqPubkeyRole::Network;

    assert_eq!(read_pq_pubkey(&test_cluster, address, network, false), None);

    let first = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (first_pubkey, first_pop) = pq_pubkey_and_proof_of_possession(&first, network, address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &account_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        network as u8,
        &first_pubkey,
        &first_pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, network, true),
        Some(first_pubkey.clone())
    );
    assert_eq!(read_pq_pubkey(&test_cluster, address, network, false), None);

    test_cluster.trigger_reconfiguration().await;
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, network, false),
        Some(first_pubkey.clone())
    );
    assert_eq!(read_pq_pubkey(&test_cluster, address, network, true), None);

    let second = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (second_pubkey, second_pop) = pq_pubkey_and_proof_of_possession(&second, network, address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &account_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        network as u8,
        &second_pubkey,
        &second_pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, network, false),
        Some(first_pubkey.clone())
    );
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, network, true),
        Some(second_pubkey.clone())
    );
    test_cluster.trigger_reconfiguration().await;
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, network, false),
        Some(second_pubkey)
    );
    assert_eq!(read_pq_pubkey(&test_cluster, address, network, true), None);
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, ValidatorPqPubkeyRole::Worker, false),
        None
    );
}

#[sim_test]
async fn test_validator_pq_pubkey_is_unique() {
    let _guard = enable_validator_pq_pubkeys(true);
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let account_key_pairs = validator_account_key_pairs(&test_cluster);
    let (first_validator, second_validator) = (&account_key_pairs[0], &account_key_pairs[1]);
    let first_address = SuiAddress::from(&first_validator.public());
    let second_address = SuiAddress::from(&second_validator.public());
    let network = ValidatorPqPubkeyRole::Network;
    let worker = ValidatorPqPubkeyRole::Worker;
    let keypairs: Vec<_> = (0..3)
        .map(|_| MLDSA44KeyPair::generate(&mut rand::thread_rng()))
        .collect();
    let stage = async |validator: &SuiKeyPair, keypair: &MLDSA44KeyPair, role| {
        let address = SuiAddress::from(&validator.public());
        let (pubkey, pop) = pq_pubkey_and_proof_of_possession(keypair, role, address);
        execute_update_pq_pubkey(
            &test_cluster,
            validator,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            role as u8,
            &pubkey,
            &pop,
        )
        .await
    };
    let assert_ok = |effects: TransactionEffects| {
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    };
    let assert_duplicate = |effects: TransactionEffects| {
        assert_abort(&effects, "validator_set", E_DUPLICATE_PQ_PUBKEY);
    };

    assert_ok(stage(first_validator, &keypairs[0], network).await);
    assert_duplicate(stage(first_validator, &keypairs[0], worker).await);
    assert_duplicate(stage(second_validator, &keypairs[0], network).await);

    // The first validator stages another key, so its previous staged key is not in use.
    assert_ok(stage(first_validator, &keypairs[1], network).await);
    assert_ok(stage(second_validator, &keypairs[0], network).await);
    assert_duplicate(stage(second_validator, &keypairs[1], worker).await);

    test_cluster.trigger_reconfiguration().await;
    assert_duplicate(stage(second_validator, &keypairs[1], worker).await);

    // The epoch change replaces the current key of the first validator, so that key is not in
    // use.
    assert_ok(stage(first_validator, &keypairs[2], network).await);
    test_cluster.trigger_reconfiguration().await;
    assert_ok(stage(second_validator, &keypairs[1], worker).await);

    let pubkey = |keypair: &MLDSA44KeyPair| {
        Some(ValidatorPqPublicKey::MLDSA44(keypair.public().clone()).to_bytes())
    };
    assert_eq!(
        read_pq_pubkey(&test_cluster, first_address, network, false),
        pubkey(&keypairs[2])
    );
    assert_eq!(
        read_pq_pubkey(&test_cluster, second_address, network, false),
        pubkey(&keypairs[0])
    );
    assert_eq!(
        read_pq_pubkey(&test_cluster, second_address, worker, true),
        pubkey(&keypairs[1])
    );
}

// The keys of a candidate that withdraws and of a validator that leaves the committee are not
// in use.
#[sim_test]
async fn test_validator_pq_pubkey_is_released_on_departure() {
    let _guard = enable_validator_pq_pubkeys(true);
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut OsRng);
    let candidate_address: SuiAddress = (&new_validator.account_key_pair.public()).into();
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(5)
        .with_validator_candidates([candidate_address])
        .build()
        .await;
    let account_key_pairs = validator_account_key_pairs(&test_cluster);
    let (leaving_validator, staying_validator) = (&account_key_pairs[0], &account_key_pairs[1]);
    let leaving_address = SuiAddress::from(&leaving_validator.public());
    let staying_address = SuiAddress::from(&staying_validator.public());
    let network = ValidatorPqPubkeyRole::Network;
    let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());

    add_validator_candidate(&test_cluster, &new_validator).await;
    let (pubkey, pop) = pq_pubkey_and_proof_of_possession(&keypair, network, candidate_address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &new_validator.account_key_pair,
        CANDIDATE_PQ_PUBKEY_FUNCTION,
        network as u8,
        &pubkey,
        &pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());

    let (_, leaving_pop) = pq_pubkey_and_proof_of_possession(&keypair, network, leaving_address);
    let stage_for_leaving_validator = || {
        execute_update_pq_pubkey(
            &test_cluster,
            leaving_validator,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            network as u8,
            &pubkey,
            &leaving_pop,
        )
    };
    let effects = stage_for_leaving_validator().await;
    assert_abort(&effects, "validator_set", E_DUPLICATE_PQ_PUBKEY);

    let effects = execute_sui_system_call(
        &test_cluster,
        &new_validator.account_key_pair,
        "request_remove_validator_candidate",
        vec![],
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    let effects = stage_for_leaving_validator().await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());

    let effects = execute_sui_system_call(
        &test_cluster,
        leaving_validator,
        "request_remove_validator",
        vec![],
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    test_cluster.trigger_reconfiguration().await;

    let (_, staying_pop) = pq_pubkey_and_proof_of_possession(&keypair, network, staying_address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        staying_validator,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        network as u8,
        &pubkey,
        &staying_pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    assert_eq!(
        read_pq_pubkey(&test_cluster, staying_address, network, true),
        Some(pubkey)
    );
}

#[sim_test]
async fn test_validator_pq_pubkey_invalid_registration() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_consensus_pq_block_signatures_for_testing(false);
        config
    });
    let test_cluster = TestClusterBuilder::new().build().await;
    let account_key_pair = validator_account_key_pair(&test_cluster);
    let address = SuiAddress::from(&account_key_pair.public());
    let network = ValidatorPqPubkeyRole::Network;
    let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (pubkey, pop) = pq_pubkey_and_proof_of_possession(&keypair, network, address);

    let other_address = SuiAddress::random_for_testing_only();
    let (_, other_validator_pop) =
        pq_pubkey_and_proof_of_possession(&keypair, network, other_address);
    let (_, other_role_pop) =
        pq_pubkey_and_proof_of_possession(&keypair, ValidatorPqPubkeyRole::Worker, address);
    // The registry accepts ML-DSA-44 keys only.
    let mldsa65_pubkey = [
        &[SignatureScheme::MLDSA65.flag()],
        MLDSA65KeyPair::generate(&mut rand::thread_rng())
            .public()
            .as_ref(),
    ]
    .concat();
    // An Ed25519 + FN-DSA-512 Worker key needs `consensus_pq_block_signatures`, which the
    // override turns off.
    let double_key = Ed25519FnDsa512KeyPair::generate_with(
        fastcrypto::ed25519::Ed25519KeyPair::generate(&mut rand::thread_rng()),
        &mut rand::thread_rng(),
    );
    let double_pubkey = double_key.public().to_bytes();
    let double_pop = double_key.proof_of_possession(address);
    let cases = [
        (network as u8, &pubkey[1..], &pop, E_INVALID_PQ_PUBKEY),
        (
            ValidatorPqPubkeyRole::Worker as u8,
            &double_pubkey[..],
            &double_pop,
            E_INVALID_PQ_PUBKEY,
        ),
        (
            network as u8,
            &mldsa65_pubkey[..],
            &pop,
            E_INVALID_PQ_PUBKEY,
        ),
        (
            network as u8,
            &pubkey[..],
            &other_validator_pop,
            E_INVALID_PQ_PUBKEY_PROOF_OF_POSSESSION,
        ),
        (
            network as u8,
            &pubkey[..],
            &other_role_pop,
            E_INVALID_PQ_PUBKEY_PROOF_OF_POSSESSION,
        ),
        (3, &pubkey[..], &pop, E_INVALID_PQ_PUBKEY_ROLE),
    ];
    for (role, pubkey, pop, code) in cases {
        let effects = execute_update_pq_pubkey(
            &test_cluster,
            &account_key_pair,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            role,
            pubkey,
            pop,
        )
        .await;
        assert_abort(&effects, "validator", code);
    }
    assert_eq!(read_pq_pubkey(&test_cluster, address, network, true), None);
}

#[sim_test]
async fn test_validator_pq_pubkey_feature_deny() {
    let _guard = enable_validator_pq_pubkeys(false);
    let test_cluster = TestClusterBuilder::new().build().await;
    let account_key_pair = validator_account_key_pair(&test_cluster);
    let address = SuiAddress::from(&account_key_pair.public());
    let network = ValidatorPqPubkeyRole::Network;
    let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (pubkey, pop) = pq_pubkey_and_proof_of_possession(&keypair, network, address);

    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &account_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        network as u8,
        &pubkey,
        &pop,
    )
    .await;
    assert_abort(&effects, "validator", E_PQ_PUBKEY_NOT_SUPPORTED);

    // Without the feature no key can be registered, and every node stores a `V1` state.
    test_cluster.trigger_reconfiguration().await;
    assert_epoch_start_state_is_v1(&test_cluster);
}

fn assert_epoch_start_state_is_v1(test_cluster: &TestCluster) {
    for node in test_cluster.all_node_handles() {
        node.with(|node| {
            assert!(matches!(
                node.state().epoch_store_for_testing().epoch_start_state(),
                EpochStartSystemState::V1(_)
            ));
            let stored = node
                .state()
                .database_for_testing()
                .get_epoch_start_configuration()
                .unwrap()
                .unwrap();
            assert!(matches!(
                stored.epoch_start_state(),
                EpochStartSystemState::V1(_)
            ));
        });
    }
}

fn epoch_start_pq_pubkey(
    node: &SuiNodeHandle,
    authority: &AuthorityName,
    role: ValidatorPqPubkeyRole,
) -> Option<Vec<u8>> {
    node.with(|node| {
        node.state()
            .epoch_store_for_testing()
            .epoch_start_state()
            .get_pq_public_key(authority, role)
            .map(|pubkey| pubkey.to_bytes())
    })
}

/// The key in the epoch start state that the node stored in its database. A node that restarts
/// in the epoch builds its epoch start state from this row.
fn stored_epoch_start_pq_pubkey(
    node: &SuiNodeHandle,
    authority: &AuthorityName,
    role: ValidatorPqPubkeyRole,
) -> Option<Vec<u8>> {
    node.with(|node| {
        node.state()
            .database_for_testing()
            .get_epoch_start_configuration()
            .unwrap()
            .unwrap()
            .epoch_start_state()
            .get_pq_public_key(authority, role)
            .map(|pubkey| pubkey.to_bytes())
    })
}

fn assert_epoch_start_pq_pubkey(
    test_cluster: &TestCluster,
    authority: &AuthorityName,
    role: ValidatorPqPubkeyRole,
    expected: Option<&Vec<u8>>,
) {
    for node in test_cluster.all_node_handles() {
        let pubkey = epoch_start_pq_pubkey(&node, authority, role);
        assert_eq!(pubkey.as_ref(), expected, "role {role:?}");
        let stored = stored_epoch_start_pq_pubkey(&node, authority, role);
        assert_eq!(stored.as_ref(), expected, "stored key of role {role:?}");
    }
}

// Every validator loads an Ed25519 + FN-DSA-512 worker key, whose Ed25519 half is its worker
// key at genesis. Validators 0 to 2 register it, so from the next epoch on they sign each block
// with both halves. Validator 3 does not register it, so its blocks carry the Ed25519 signature
// alone, and peers accept both formats in one DAG.
#[sim_test]
async fn test_consensus_pq_block_signatures() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_consensus_pq_block_signatures_for_testing(true);
        config
    });
    let mut network_config = ConfigBuilder::new_with_temp_dir()
        .committee_size(NonZeroUsize::new(4).unwrap())
        .build();
    let mut rng = StdRng::from_seed([9; 32]);
    let mut validators = vec![];
    for config in network_config.validator_configs.iter_mut() {
        let double_key =
            Ed25519FnDsa512KeyPair::generate_with(config.worker_key_pair().copy(), &mut rng);
        config.worker_key_pair =
            WorkerKeyPairWithPath::new(WorkerKeyPair::Ed25519FnDsa512(double_key.copy()));
        let account_key_pair = config.account_key_pair.keypair().copy();
        validators.push((config.protocol_public_key(), account_key_pair, double_key));
    }
    let test_cluster = TestClusterBuilder::new()
        .set_network_config(network_config)
        .build()
        .await;

    for (_, account_key_pair, double_key) in &validators[..3] {
        let address = SuiAddress::from(&account_key_pair.public());
        let effects = execute_update_pq_pubkey(
            &test_cluster,
            account_key_pair,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            ValidatorPqPubkeyRole::Worker as u8,
            &double_key.public().to_bytes(),
            &double_key.proof_of_possession(address),
        )
        .await;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    }
    test_cluster.trigger_reconfiguration().await;

    for node in test_cluster.all_node_handles() {
        let committee = node.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .epoch_start_state()
                .get_consensus_committee_with_pq_block_keys()
        });
        for (i, (name, _, double_key)) in validators.iter().enumerate() {
            let (_, authority) = committee
                .authorities()
                .find(|(_, authority)| authority.authority_name.to_bytes() == name.as_ref())
                .unwrap();
            let registered = (i < 3).then(|| {
                consensus_config::PqProtocolPublicKey::new(double_key.fndsa512().public().clone())
            });
            assert_eq!(authority.pq_protocol_key, registered);
        }
    }

    let tx_builder = test_cluster.test_transaction_builder().await;
    let sender = tx_builder.sender();
    test_cluster
        .sign_and_execute_transaction(&tx_builder.transfer_sui(None, sender).build())
        .await;

    // Validators 3, 0 and 1 hold a quorum of stake, so the epoch ends only if the EndOfPublish
    // in a block of validator 3 commits.
    for (name, _, _) in [&validators[3], &validators[0], &validators[1]] {
        let validator = test_cluster
            .swarm
            .active_validators()
            .find(|validator| validator.name() == *name)
            .unwrap();
        validator
            .get_node_handle()
            .unwrap()
            .with_async(|node| async move { node.close_epoch_for_testing().await.unwrap() })
            .await;
    }
    test_cluster.wait_for_epoch_all_nodes(2).await;
}

// Validators that register their post-quantum keys at genesis use them from epoch 0: each
// signs its blocks with both halves of its Worker key, and peers verify both signatures. The
// genesis keys are in the registry that keeps each key unique.
#[sim_test]
async fn test_validator_pq_pubkeys_at_genesis() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_consensus_pq_block_signatures_for_testing(true);
        config
    });
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_validator_pq_keys()
        .build()
        .await;

    let network = ValidatorPqPubkeyRole::Network;
    let mut validators = vec![];
    let mut expected = vec![];
    for config in &test_cluster.swarm.config().validator_configs {
        let worker_key = config
            .consensus_protocol_key_pair()
            .pq_key()
            .expect("the node config has the FN-DSA-512 key")
            .public();
        let Some(consensus_config::PqNetworkKey::MlDsa44(seed)) = config.pq_network_key() else {
            panic!("the node config has the ML-DSA-44 network key");
        };
        let account_key_pair = config.account_key_pair.keypair().copy();
        let sui_address = SuiAddress::from(&account_key_pair.public());
        let (network_key, _) = mldsa44_pubkey_with_proof_of_possession(&seed, network, sui_address);
        validators.push((seed, account_key_pair));
        expected.push((config.protocol_public_key(), worker_key, network_key));
    }

    let check_epoch_start_state = |expected: &[(AuthorityName, _, ValidatorPqPublicKey)]| {
        for node in test_cluster.all_node_handles() {
            let (committee, network_keys) = node.with(|node| {
                let epoch_store = node.state().epoch_store_for_testing();
                let epoch_start_state = epoch_store.epoch_start_state();
                let network_keys: Vec<_> = expected
                    .iter()
                    .map(|(name, _, _)| epoch_start_state.get_pq_public_key(name, network).cloned())
                    .collect();
                (
                    epoch_start_state.get_consensus_committee_with_pq_block_keys(),
                    network_keys,
                )
            });
            for ((name, worker_key, network_key), onchain_network_key) in
                expected.iter().zip_debug_eq(network_keys)
            {
                let (_, authority) = committee
                    .authorities()
                    .find(|(_, authority)| authority.authority_name.to_bytes() == name.as_ref())
                    .unwrap();
                assert_eq!(authority.pq_protocol_key.as_ref(), Some(worker_key));
                assert_eq!(onchain_network_key.as_ref(), Some(network_key));
            }
        }
    };
    // `seed` is the seed of the Network key, and the validator with `account_key_pair` stages it.
    let stage_network_key = async |seed: &[u8; 32], account_key_pair: &SuiKeyPair| {
        let address = SuiAddress::from(&account_key_pair.public());
        let (pubkey, pop) = mldsa44_pubkey_with_proof_of_possession(seed, network, address);
        execute_update_pq_pubkey(
            &test_cluster,
            account_key_pair,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            network as u8,
            &pubkey.to_bytes(),
            &pop,
        )
        .await
    };

    // Every validator has its keys on record in epoch 0, so a transaction finalizes only if
    // peers verify both signatures of each block.
    check_epoch_start_state(&expected);
    let tx_builder = test_cluster.test_transaction_builder().await;
    let sender = tx_builder.sender();
    test_cluster
        .sign_and_execute_transaction(&tx_builder.transfer_sui(None, sender).build())
        .await;

    let (genesis_seed, first_validator) = &validators[0];
    let second_validator = &validators[1].1;
    let effects = stage_network_key(genesis_seed, second_validator).await;
    assert_abort(&effects, "validator_set", E_DUPLICATE_PQ_PUBKEY);

    // The first validator replaces its genesis Network key at the epoch change, which frees the
    // genesis key.
    let new_seed = [7; 32];
    let effects = stage_network_key(&new_seed, first_validator).await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    test_cluster.trigger_reconfiguration().await;
    expected[0].2 = mldsa44_pubkey_with_proof_of_possession(
        &new_seed,
        network,
        SuiAddress::from(&first_validator.public()),
    )
    .0;
    check_epoch_start_state(&expected);
    let effects = stage_network_key(genesis_seed, second_validator).await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}

// The epoch start state of every node holds the keys that the committee uses in the epoch.
#[sim_test]
async fn test_validator_pq_pubkeys_in_epoch_start_state() {
    let _guard = enable_validator_pq_pubkeys(true);
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let (authority, account_key_pair, other_authority) = {
        let mut validators = test_cluster.swarm.active_validators();
        let validator = validators.next().unwrap();
        let account_key_pair = validator
            .get_node_handle()
            .unwrap()
            .with(|node| node.get_config().account_key_pair.keypair().copy());
        (
            validator.name(),
            account_key_pair,
            validators.next().unwrap().name(),
        )
    };
    let address = SuiAddress::from(&account_key_pair.public());
    let [protocol, network, worker] = ValidatorPqPubkeyRole::ALL;
    let stage = async |role| {
        let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
        let (pubkey, pop) = pq_pubkey_and_proof_of_possession(&keypair, role, address);
        let effects = execute_update_pq_pubkey(
            &test_cluster,
            &account_key_pair,
            NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
            role as u8,
            &pubkey,
            &pop,
        )
        .await;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
        pubkey
    };
    let assert_pubkeys = |protocol_pubkey: Option<&Vec<u8>>, worker_pubkey: Option<&Vec<u8>>| {
        assert_epoch_start_pq_pubkey(&test_cluster, &authority, protocol, protocol_pubkey);
        assert_epoch_start_pq_pubkey(&test_cluster, &authority, worker, worker_pubkey);
        assert_epoch_start_pq_pubkey(&test_cluster, &authority, network, None);
        for role in ValidatorPqPubkeyRole::ALL {
            assert_epoch_start_pq_pubkey(&test_cluster, &other_authority, role, None);
        }
    };

    // A committee without keys stores the state that earlier versions of the node can read.
    test_cluster.trigger_reconfiguration().await;
    assert_epoch_start_state_is_v1(&test_cluster);

    let first_protocol_pubkey = stage(protocol).await;
    test_cluster.trigger_reconfiguration().await;
    assert_pubkeys(Some(&first_protocol_pubkey), None);

    let second_protocol_pubkey = stage(protocol).await;
    let worker_pubkey = stage(worker).await;

    test_cluster.trigger_reconfiguration().await;
    assert_pubkeys(Some(&second_protocol_pubkey), Some(&worker_pubkey));
}

// A formal snapshot restore builds the epoch start state from the restored objects. The state
// that it stores holds the keys of the committee.
#[sim_test]
async fn test_validator_pq_pubkeys_in_restored_epoch_start_state() {
    let _guard = enable_validator_pq_pubkeys(true);
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let (authority, account_key_pair) = {
        let validator = test_cluster.swarm.active_validators().next().unwrap();
        let account_key_pair = validator
            .get_node_handle()
            .unwrap()
            .with(|node| node.get_config().account_key_pair.keypair().copy());
        (validator.name(), account_key_pair)
    };
    let address = SuiAddress::from(&account_key_pair.public());
    let worker = ValidatorPqPubkeyRole::Worker;
    let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (pubkey, pop) = pq_pubkey_and_proof_of_possession(&keypair, worker, address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &account_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        worker as u8,
        &pubkey,
        &pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    test_cluster.trigger_reconfiguration().await;

    // The restored database has the live objects of the fullnode. The fullnode keeps executing
    // checkpoints during the copy. The test sends no transaction that writes the Sui system
    // state object, its inner object or the key fields during the copy, and no epoch change
    // runs, so the copy holds them at one version.
    let (objects, last_checkpoint, genesis_committee, chain) =
        test_cluster.fullnode_handle.sui_node.with(|node| {
            let state = node.state();
            let objects: Vec<_> = state
                .get_global_state_hash_store()
                .iter_cached_live_object_set_for_testing(false)
                .filter_map(|object| match object {
                    LiveObject::Normal(object) => Some(object),
                    LiveObject::Wrapped(_) => None,
                })
                .collect();
            let last_checkpoint = state
                .get_checkpoint_store()
                .get_epoch_last_checkpoint(0)
                .unwrap()
                .unwrap();
            let genesis_committee = state.committee_store().get_committee(&0).unwrap().unwrap();
            let chain = state.epoch_store_for_testing().get_chain();
            (objects, last_checkpoint, genesis_committee, chain)
        });
    let dir = tempfile::tempdir().unwrap();
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &dir.path().join("store"),
        None,
        None,
    ));
    let num_objects = objects.len() as u64;
    for object in objects {
        perpetual_db.insert_object_test_only(object).unwrap();
    }
    let checkpoint_store = CheckpointStore::new(
        &dir.path().join("checkpoints"),
        Arc::new(PrunerWatermarks::default()),
    );
    checkpoint_store
        .insert_verified_checkpoint(&last_checkpoint)
        .unwrap();
    checkpoint_store
        .insert_epoch_last_checkpoint(0, &last_checkpoint)
        .unwrap();
    let committee_store = Arc::new(CommitteeStore::new(
        dir.path().join("epochs"),
        &genesis_committee,
        None,
    ));
    // The future of `setup_db_state` is not `Send`, so the test cannot await it. The future
    // is ready at the first poll when it does not verify the live objects.
    sui_snapshot::setup_db_state(
        0,
        GlobalStateHash::default(),
        perpetual_db.clone(),
        checkpoint_store,
        committee_store,
        chain,
        false,
        num_objects,
        indicatif::MultiProgress::new(),
    )
    .now_or_never()
    .expect("setup_db_state must not wait")
    .unwrap();

    let epoch_start_configuration =
        AuthorityStore::open_no_genesis(perpetual_db, false, &prometheus::Registry::new())
            .unwrap()
            .get_epoch_start_configuration()
            .unwrap()
            .unwrap();
    let epoch_start_state = epoch_start_configuration.epoch_start_state();
    assert_eq!(epoch_start_state.epoch(), 1);
    assert!(matches!(epoch_start_state, EpochStartSystemState::V2(_)));
    for role in ValidatorPqPubkeyRole::ALL {
        let expected = (role == worker).then_some(&pubkey);
        let restored = epoch_start_state
            .get_pq_public_key(&authority, role)
            .map(|pubkey| pubkey.to_bytes());
        assert_eq!(restored.as_ref(), expected, "role {role:?}");
    }
}

// An epoch change in safe mode does not make a staged key the current key, so the epoch start
// state of the next epoch does not hold it.
#[cfg(msim)]
#[sim_test]
async fn test_validator_pq_pubkey_stays_staged_in_safe_mode() {
    use sui_config::node::ExpensiveSafetyCheckConfig;
    use sui_types::sui_system_state::advance_epoch_result_injection;

    let _guard = enable_validator_pq_pubkeys(true);
    // The epoch change 1 -> 2 fails.
    advance_epoch_result_injection::set_override(Some((2, 3)));
    // The transaction that stages the key has a storage charge, and it runs in the epoch that
    // ends in safe mode. The storage fund does not get the charge before the next epoch change
    // that succeeds, so the SUI conservation check does not hold in between.
    let mut expensive_safety_check_config = ExpensiveSafetyCheckConfig::default();
    expensive_safety_check_config.force_disable_epoch_sui_conservation_check();
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_expensive_safety_check_config(expensive_safety_check_config)
        .build()
        .await;
    let (authority, account_key_pair) = {
        let validator = test_cluster.swarm.active_validators().next().unwrap();
        let account_key_pair = validator
            .get_node_handle()
            .unwrap()
            .with(|node| node.get_config().account_key_pair.keypair().copy());
        (validator.name(), account_key_pair)
    };
    let address = SuiAddress::from(&account_key_pair.public());
    let worker = ValidatorPqPubkeyRole::Worker;
    let safe_mode = || {
        test_cluster.fullnode_handle.sui_node.with(|node| {
            node.state()
                .get_sui_system_state_object_for_testing()
                .unwrap()
                .safe_mode()
        })
    };
    test_cluster.trigger_reconfiguration().await;

    let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (pubkey, pop) = pq_pubkey_and_proof_of_possession(&keypair, worker, address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &account_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        worker as u8,
        &pubkey,
        &pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());

    test_cluster.set_safe_mode_expected(true);
    test_cluster.trigger_reconfiguration().await;
    assert!(safe_mode());
    assert_eq!(
        read_pq_pubkey(&test_cluster, address, worker, true),
        Some(pubkey.clone())
    );
    assert_eq!(read_pq_pubkey(&test_cluster, address, worker, false), None);
    assert_epoch_start_pq_pubkey(&test_cluster, &authority, worker, None);

    test_cluster.set_safe_mode_expected(false);
    test_cluster.trigger_reconfiguration().await;
    assert!(!safe_mode());
    assert_epoch_start_pq_pubkey(&test_cluster, &authority, worker, Some(&pubkey));
}

// A candidate registers a key that is current at once, and keeps it when it joins the committee.
#[sim_test]
async fn test_validator_candidate_pq_pubkey() {
    let _guard = enable_validator_pq_pubkeys(true);
    let new_validator = ValidatorGenesisConfigBuilder::new().build(&mut OsRng);
    let address: SuiAddress = (&new_validator.account_key_pair.public()).into();
    let mut test_cluster = TestClusterBuilder::new()
        .with_accounts(vec![AccountConfig {
            gas_amounts: vec![VALIDATOR_STARTING_STAKE * 1_000],
            address: None,
        }])
        .with_validator_candidates([address])
        .build()
        .await;
    let total_stake = test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
            .into_sui_system_state_summary()
            .total_stake
    });
    let protocol = ValidatorPqPubkeyRole::Protocol;
    let keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (pubkey, _) = pq_pubkey_and_proof_of_possession(&keypair, protocol, address);

    add_validator_candidate(&test_cluster, &new_validator).await;

    // The candidate cannot take a key that an active validator staged.
    let active_key_pair = validator_account_key_pair(&test_cluster);
    let active_address = SuiAddress::from(&active_key_pair.public());
    let staged = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (staged_pubkey, staged_pop) =
        pq_pubkey_and_proof_of_possession(&staged, protocol, active_address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &active_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        protocol as u8,
        &staged_pubkey,
        &staged_pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    let (_, candidate_pop) = pq_pubkey_and_proof_of_possession(&staged, protocol, address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &new_validator.account_key_pair,
        CANDIDATE_PQ_PUBKEY_FUNCTION,
        protocol as u8,
        &staged_pubkey,
        &candidate_pop,
    )
    .await;
    assert_abort(&effects, "validator_set", E_DUPLICATE_PQ_PUBKEY);

    // The candidate replaces its key, and the active validator can then stage the replaced key.
    let replaced = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    for candidate_keypair in [&replaced, &keypair] {
        let (candidate_pubkey, candidate_pop) =
            pq_pubkey_and_proof_of_possession(candidate_keypair, protocol, address);
        let effects = execute_update_pq_pubkey(
            &test_cluster,
            &new_validator.account_key_pair,
            CANDIDATE_PQ_PUBKEY_FUNCTION,
            protocol as u8,
            &candidate_pubkey,
            &candidate_pop,
        )
        .await;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    }
    let (replaced_pubkey, replaced_pop) =
        pq_pubkey_and_proof_of_possession(&replaced, protocol, active_address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &active_key_pair,
        NEXT_EPOCH_PQ_PUBKEY_FUNCTION,
        protocol as u8,
        &replaced_pubkey,
        &replaced_pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());

    let network = ValidatorPqPubkeyRole::Network;
    let network_keypair = MLDSA44KeyPair::generate(&mut rand::thread_rng());
    let (network_pubkey, network_pop) =
        pq_pubkey_and_proof_of_possession(&network_keypair, network, address);
    let effects = execute_update_pq_pubkey(
        &test_cluster,
        &new_validator.account_key_pair,
        CANDIDATE_PQ_PUBKEY_FUNCTION,
        network as u8,
        &network_pubkey,
        &network_pop,
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    let authority = AuthorityName::from(new_validator.key_pair.public());
    assert_eq!(next_epoch_pq_network_key(&test_cluster, &authority), None);

    // The stake is about 0.2% of the voting power, which is enough to join the committee.
    execute_add_stake_transaction(
        &mut test_cluster,
        vec![(address, total_stake / 10_000 * 20)],
    )
    .await;
    let (effects, _) = try_request_add_validator(&test_cluster, &new_validator)
        .await
        .unwrap();
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    // The key of a candidate that is about to join takes effect in the next epoch.
    assert_eq!(
        next_epoch_pq_network_key(&test_cluster, &authority),
        Some(network_pubkey.clone())
    );
    test_cluster.trigger_reconfiguration().await;

    assert_eq!(
        read_pq_pubkey(&test_cluster, address, protocol, false),
        Some(pubkey.clone())
    );
    // The epoch in which the candidate joins the committee starts with its key.
    assert_epoch_start_pq_pubkey(&test_cluster, &authority, protocol, Some(&pubkey));
}
