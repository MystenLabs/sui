// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum block witnesses on a cluster whose validators register post-quantum keys.

use std::sync::Arc;
use std::time::Duration;

use fastcrypto::traits::{EncodeDecodeBase64 as _, KeyPair as _};
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use rand::{SeedableRng, rngs::StdRng};
use sui_config::node::KeyPairWithPath;
use sui_core::checkpoints::CheckpointStore;
use sui_macros::sim_test;
use sui_node::SuiNode;
use sui_protocol_config::{OverrideGuard, ProtocolConfig, ProtocolVersion};
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::SUI_SYSTEM_PACKAGE_ID;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::SuiKeyPair;
use sui_types::effects::TransactionEffectsAPI as _;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait as _;
use sui_types::sui_system_state::validator_pq_pubkey::{
    ValidatorPqPubkeyRole, ValidatorPqPublicKey, generate_pq_proof_of_possession,
};
use sui_types::supported_protocol_versions::SupportedProtocolVersions;
use sui_types::transaction::CallArg;
use test_cluster::{TestCluster, TestClusterBuilder};

fn highest_executed_checkpoint(test_cluster: &TestCluster) -> u64 {
    test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_checkpoint_store()
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .unwrap_or(0)
    })
}

async fn wait_for_executed_checkpoints(test_cluster: &TestCluster, count: u64) {
    let target = highest_executed_checkpoint(test_cluster) + count;
    tokio::time::timeout(Duration::from_secs(120), async {
        while highest_executed_checkpoint(test_cluster) < target {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("The fullnode did not execute checkpoint {target} in time"));
}

/// Registers the public key of `pq_key` as the Protocol role key of the validator with account
/// `account_key`, from the next epoch.
async fn register_pq_key(
    test_cluster: &TestCluster,
    account_key: &SuiKeyPair,
    pq_key: &MLDSA65KeyPair,
) {
    let address = SuiAddress::from(&account_key.public());
    let role = ValidatorPqPubkeyRole::Protocol;
    let pubkey = ValidatorPqPublicKey::MLDSA65(pq_key.public().clone()).to_bytes();
    let proof_of_possession = generate_pq_proof_of_possession(pq_key, role, address);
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
            "update_validator_next_epoch_pq_pubkey",
            vec![
                CallArg::SUI_SYSTEM_MUT,
                CallArg::Pure(bcs::to_bytes(&(role as u8)).unwrap()),
                CallArg::Pure(bcs::to_bytes(&pubkey).unwrap()),
                CallArg::Pure(bcs::to_bytes(proof_of_possession.as_ref()).unwrap()),
            ],
        )
        .build_and_sign(account_key);
    let (effects, _) = test_cluster
        .execute_transaction_return_raw_effects(tx)
        .await
        .unwrap();
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}

/// The values of the metric `name` in the registries of `node`, one per label set. The names of
/// consensus metrics start with `consensus_`.
fn metric_values(node: &SuiNode, name: &str, label: Option<(&str, &str)>) -> Vec<f64> {
    node.registry_service()
        .gather_all()
        .iter()
        .filter(|family| family.name() == name)
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            label.is_none_or(|(label_name, label_value)| {
                metric
                    .get_label()
                    .iter()
                    .any(|pair| pair.name() == label_name && pair.value() == label_value)
            })
        })
        .map(|metric| {
            if metric.get_gauge().has_value() {
                metric.get_gauge().value()
            } else {
                metric.get_counter().value()
            }
        })
        .collect()
}

/// Starts a cluster whose validators register post-quantum keys in epoch 0, which runs without
/// block witnesses, and reconfigures it into epoch 1, whose protocol version turns them on.
async fn cluster_with_witnesses_from_epoch_1() -> (TestCluster, OverrideGuard) {
    // Witnesses need a registered key for every validator. The keys that a validator registers
    // during an epoch take effect in the next epoch, so only the next protocol version turns
    // witnesses on.
    let guard = ProtocolConfig::apply_overrides_for_testing(|version, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_consensus_pq_block_witnesses_for_testing(version > ProtocolVersion::MAX);
        config
    });
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(600_000)
        .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
            ProtocolVersion::MAX.as_u64(),
            ProtocolVersion::MAX_ALLOWED.as_u64(),
        ))
        .build()
        .await;
    for handle in test_cluster.swarm.validator_node_handles() {
        handle.with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            assert!(!epoch_store.protocol_config().consensus_pq_block_witnesses());
        });
    }

    let validators: Vec<_> = test_cluster.swarm.validator_nodes().collect();
    for (index, node) in validators.iter().enumerate() {
        let pq_key = MLDSA65KeyPair::generate(&mut StdRng::from_seed([index as u8 + 1; 32]));
        let account_key = {
            let config = node.config();
            SuiKeyPair::decode_base64(&config.account_key_pair.keypair().encode_base64()).unwrap()
        };
        register_pq_key(&test_cluster, &account_key, &pq_key).await;
        node.config().pq_key_pair = Some(KeyPairWithPath::new(SuiKeyPair::MLDSA65(pq_key)));
    }
    // Consensus reads the post-quantum key pair from the node config when the node starts.
    test_cluster.stop_all_validators().await;
    test_cluster.start_all_validators().await;

    test_cluster.trigger_reconfiguration().await;
    for handle in test_cluster.swarm.validator_node_handles() {
        handle.with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            assert_eq!(epoch_store.protocol_version(), ProtocolVersion::MAX_ALLOWED);
            assert!(epoch_store.protocol_config().consensus_pq_block_witnesses());
            let committee = epoch_store.epoch_start_state().get_consensus_committee();
            assert_eq!(committee.epoch(), 1);
            assert!(
                committee
                    .authorities()
                    .all(|(_, authority)| authority.pq_key.is_some())
            );
        });
    }
    (test_cluster, guard)
}

/// Genesis gives every validator a post-quantum key, and the genesis protocol version has block
/// witnesses:
///
/// - Validators sign and verify witnesses from the first block, and certify the commits and
///   checkpoints of epoch 0.
/// - The fullnode syncs epoch 0 under post-quantum certificates, verified with the keys of the
///   genesis epoch start state.
/// - After the epoch ends, every node keeps the certificate of the last checkpoint of epoch 0,
///   and a new fullnode syncs from genesis.
#[sim_test]
async fn test_block_witnesses_from_genesis() {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(600_000)
        .build()
        .await;
    for handle in test_cluster.swarm.validator_node_handles() {
        handle.with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            assert_eq!(epoch_store.epoch(), 0);
            assert!(epoch_store.protocol_config().consensus_pq_block_witnesses());
            let committee = epoch_store.epoch_start_state().get_consensus_committee();
            assert!(
                committee
                    .authorities()
                    .all(|(_, authority)| authority.pq_key.is_some())
            );
        });
    }
    wait_for_executed_checkpoints(&test_cluster, 20).await;
    for handle in test_cluster.swarm.validator_node_handles() {
        handle.with(|node| {
            let certified_checkpoint = node
                .state()
                .epoch_store_for_testing()
                .checkpoint_witnesses()
                .unwrap()
                .certified_checkpoint()
                .expect("Checkpoints of epoch 0 should be certified");
            assert!(certified_checkpoint > 10, "{certified_checkpoint}");
            // A validator counts the witnesses that it receives from each of the other three.
            let verified = metric_values(node, "consensus_pq_block_witnesses_verified", None);
            assert_eq!(verified.len(), 3, "{verified:?}");
            assert!(verified.iter().all(|count| *count > 0.0), "{verified:?}");
            let invalid = metric_values(node, "consensus_pq_block_witnesses_invalid", None);
            assert!(invalid.iter().all(|count| *count == 0.0), "{invalid:?}");
            let without_keys = metric_values(node, "consensus_pq_stake_without_keys", None);
            assert_eq!(without_keys, vec![0.0]);
        });
    }
    let fullnode = &test_cluster.fullnode_handle.sui_node;
    let fullnode_store = fullnode.with(checkpoint_store);
    assert!(fullnode_store.get_pq_committee(0).unwrap().is_some());
    fullnode.with(|node| verify_certificate(node, 5));

    test_cluster.trigger_reconfiguration().await;
    let last_of_epoch_0 = fullnode_store
        .get_epoch_last_checkpoint_seq_number(0)
        .unwrap()
        .unwrap();
    let kept_certificate_of_epoch_0 = |node: &SuiNode| {
        let certificate = checkpoint_store(node)
            .get_pq_epoch_certificate(0)
            .unwrap()
            .expect("A node keeps the certificate of the last checkpoint of epoch 0");
        assert_eq!(certificate.sequence_number(), last_of_epoch_0);
        assert!(certificate.next_epoch_pq_committee().is_some());
    };
    for handle in test_cluster.swarm.validator_node_handles() {
        handle.with(|node| {
            kept_certificate_of_epoch_0(node);
            verify_certificate(node, 7);
        });
    }

    let new_fullnode = test_cluster.spawn_new_fullnode().await;
    let new_store = new_fullnode.sui_node.with(checkpoint_store);
    let target = last_of_epoch_0 + 10;
    wait_until("the new fullnode executes checkpoints of epoch 1", || {
        new_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .is_some_and(|executed| executed >= target)
    })
    .await;
    new_fullnode.sui_node.with(|node| {
        kept_certificate_of_epoch_0(node);
        verify_certificate(node, 3);
    });
}

/// Every validator registers a post-quantum key in epoch 0, which runs without block witnesses.
/// Epoch 1 upgrades to a protocol version with witnesses on. Validators then reject blocks without
/// a valid witness, so every block of epoch 1 carries one, and every validator certifies commits
/// and checkpoints with the trees in the witnesses. No validator signs a tree that differs from
/// another validator's tree.
#[sim_test]
async fn test_block_witnesses_certify_commits_and_checkpoints() {
    let (test_cluster, _guard) = cluster_with_witnesses_from_epoch_1().await;
    let handles = test_cluster.swarm.validator_node_handles();
    let first_checkpoint = highest_executed_checkpoint(&test_cluster);
    wait_for_executed_checkpoints(&test_cluster, 30).await;

    for handle in &handles {
        handle.with(|node| {
            let epoch_store = node.state().epoch_store_for_testing();
            let certified_checkpoint = epoch_store
                .checkpoint_witnesses()
                .unwrap()
                .certified_checkpoint()
                .expect("Checkpoints of epoch 1 should be certified");
            assert!(
                certified_checkpoint > first_checkpoint + 10,
                "certified checkpoint {certified_checkpoint}, first checkpoint {first_checkpoint}"
            );
            let certified_commit = metric_values(node, "consensus_pq_certified_commit_index", None);
            assert!(
                certified_commit.iter().any(|index| *index > 10.0),
                "{certified_commit:?}"
            );
            let signed = metric_values(node, "consensus_pq_block_witnesses_signed", None);
            assert!(signed.iter().any(|count| *count > 0.0), "{signed:?}");
            for name in [
                "consensus_pq_commit_tree_observations",
                "pq_checkpoint_tree_observations",
            ] {
                let verified = metric_values(node, name, Some(("result", "verified")));
                assert!(verified.iter().sum::<f64>() > 0.0, "{name}");
                let mismatches = metric_values(node, name, Some(("result", "mismatch")));
                assert!(mismatches.iter().all(|count| *count == 0.0), "{name}");
            }
            let invalid = metric_values(node, "consensus_pq_block_witnesses_invalid", None);
            assert!(invalid.iter().all(|count| *count == 0.0), "{invalid:?}");
        });
    }
}

fn checkpoint_store(node: &SuiNode) -> Arc<CheckpointStore> {
    node.state().get_checkpoint_store().clone()
}

/// Polls `condition` until it holds, or panics with `what` after two minutes.
async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(120), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Timed out waiting until {what}"));
}

/// Builds the post-quantum certificate of checkpoint `sequence_number` on `node`, and verifies it
/// with the committees that `node` holds.
fn verify_certificate(node: &SuiNode, sequence_number: u64) {
    let store = checkpoint_store(node);
    let certificate = store
        .get_pq_checkpoint_certificate(sequence_number)
        .unwrap()
        .unwrap_or_else(|| panic!("No post-quantum certificate of checkpoint {sequence_number}"));
    assert_eq!(certificate.sequence_number(), sequence_number);
    let checkpoint = store
        .get_checkpoint_by_sequence_number(sequence_number)
        .unwrap()
        .unwrap();
    let committee = node
        .state()
        .committee_store()
        .get_committee(&checkpoint.epoch())
        .unwrap()
        .unwrap();
    let pq_committee = store.get_pq_committee(checkpoint.epoch()).unwrap().unwrap();
    certificate
        .verify(checkpoint.data(), &committee, &pq_committee)
        .unwrap();
}

/// Checkpoints of epochs with block witnesses get post-quantum certificates, and nodes that sync
/// checkpoints insert them only under a valid certificate:
///
/// - The fullnode of the cluster syncs epoch 1. It builds certificates of the epoch's checkpoints
///   from the witnesses of the certificates that it verified.
/// - A validator restarts in the middle of epoch 1, rebuilds its checkpoint tree from the stored
///   leaves, and certifies checkpoints again.
/// - Every node keeps one certificate of epoch 1, the certificate of its last checkpoint, which
///   carries the committee of epoch 2. After the epoch ends, nodes build the certificate of any
///   checkpoint of epoch 1 from it.
/// - A new fullnode syncs from genesis. It verifies epoch 1 with the keys of its own epoch start
///   state, and epoch 2 with the keys in the certificate.
#[sim_test]
async fn test_state_sync_requires_pq_checkpoint_certificates() {
    let (mut test_cluster, _guard) = cluster_with_witnesses_from_epoch_1().await;
    let fullnode = &test_cluster.fullnode_handle.sui_node;
    let fullnode_store = fullnode.with(checkpoint_store);
    let first_of_epoch_1 = fullnode_store
        .get_epoch_last_checkpoint_seq_number(0)
        .unwrap()
        .unwrap()
        + 1;
    wait_for_executed_checkpoints(&test_cluster, 20).await;
    assert!(fullnode_store.get_pq_committee(1).unwrap().is_some());
    fullnode.with(|node| verify_certificate(node, first_of_epoch_1 + 5));

    // A validator restarts in the middle of the epoch.
    let name = test_cluster.get_validator_pubkeys()[0];
    let certified_metric = |test_cluster: &TestCluster| {
        test_cluster
            .swarm
            .node(&name)
            .unwrap()
            .get_node_handle()
            .unwrap()
            .with(|node| metric_values(node, "pq_certified_checkpoint", None))
            .into_iter()
            .fold(0.0, f64::max)
    };
    let certified_before = certified_metric(&test_cluster);
    assert!(
        certified_before >= first_of_epoch_1 as f64,
        "{certified_before}"
    );
    test_cluster.stop_node(&name);
    // The simulator releases the RocksDB lock of a stopped node after `stop_node` returns.
    tokio::time::sleep(Duration::from_secs(5)).await;
    test_cluster.start_node(&name).await;
    wait_until("the restarted validator certifies new checkpoints", || {
        certified_metric(&test_cluster) > certified_before
    })
    .await;

    // Epoch 2.
    test_cluster.trigger_reconfiguration().await;
    let last_of_epoch_1 = fullnode_store
        .get_epoch_last_checkpoint_seq_number(1)
        .unwrap()
        .unwrap();
    let pq_committee_2 = test_cluster.swarm.validator_node_handles()[0].with(|node| {
        node.state()
            .epoch_store_for_testing()
            .epoch_start_state()
            .pq_committee()
            .expect("Epoch 2 has post-quantum keys")
    });
    let kept_certificate_of_epoch_1 = |node: &SuiNode| {
        let certificate = checkpoint_store(node)
            .get_pq_epoch_certificate(1)
            .unwrap()
            .expect("A node keeps the certificate of the last checkpoint of epoch 1");
        assert_eq!(certificate.sequence_number(), last_of_epoch_1);
        assert_eq!(certificate.next_epoch_pq_committee(), Some(&pq_committee_2));
    };
    for handle in test_cluster.swarm.validator_node_handles() {
        handle.with(|node| {
            kept_certificate_of_epoch_1(node);
            verify_certificate(node, first_of_epoch_1 + 7);
        });
    }
    wait_for_executed_checkpoints(&test_cluster, 20).await;
    fullnode.with(|node| {
        kept_certificate_of_epoch_1(node);
        verify_certificate(node, first_of_epoch_1 + 7);
        verify_certificate(node, last_of_epoch_1);
    });
    assert_eq!(
        fullnode_store.get_pq_committee(2).unwrap(),
        Some(pq_committee_2.clone())
    );

    // A new fullnode syncs every checkpoint from genesis.
    let new_fullnode = test_cluster.spawn_new_fullnode().await;
    let new_store = new_fullnode.sui_node.with(checkpoint_store);
    let target = last_of_epoch_1 + 20;
    wait_until("the new fullnode executes checkpoints of epoch 2", || {
        new_store
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .is_some_and(|executed| executed >= target)
    })
    .await;
    new_fullnode.sui_node.with(|node| {
        kept_certificate_of_epoch_1(node);
        verify_certificate(node, first_of_epoch_1 + 3);
    });
    assert!(new_store.get_pq_committee(1).unwrap().is_some());
    assert_eq!(new_store.get_pq_committee(2).unwrap(), Some(pq_committee_2));
}
