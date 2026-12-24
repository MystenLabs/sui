// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#[cfg(msim)]
mod test {
    use mysten_common::register_debug_fatal_handler;
    use prost::Message;
    use rand::{Rng, distributions::uniform::SampleRange, thread_rng};
    use std::collections::BTreeMap;
    use std::collections::HashSet;
    use std::num::NonZeroUsize;
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use sui_benchmark::BenchmarkProxyMetrics;
    use sui_benchmark::account_key::AccountRole;
    use sui_benchmark::bank::BenchmarkBank;
    use sui_benchmark::system_state_observer::SystemStateObserver;
    use sui_benchmark::workloads::adversarial::AdversarialPayloadCfg;
    use sui_benchmark::workloads::benchmark_move_base_dir;
    use sui_benchmark::workloads::composite::CompositeWorkloadConfig;
    use sui_benchmark::workloads::expected_failure::ExpectedFailurePayloadCfg;
    use sui_benchmark::workloads::gas_double_spend::GasDoubleSpendSubmission;
    use sui_benchmark::workloads::workload::ExpectedFailureType;
    use sui_benchmark::workloads::workload_configuration::{
        WorkloadConfig, WorkloadConfiguration, WorkloadWeights,
    };
    use sui_benchmark::{
        FullNodeProxy, LocalValidatorAggregatorProxy, ValidatorProxy,
        drivers::{Interval, SubmissionAmplification, bench_driver::BenchDriver, driver::Driver},
        util::get_ed25519_keypair_from_keystore,
    };
    use sui_config::ExecutionCacheConfig;
    use sui_config::node::{AuthorityOverloadConfig, ForkCrashBehavior, ForkRecoveryConfig};
    use sui_config::{AUTHORITIES_DB_NAME, SUI_KEYSTORE_FILENAME};
    use sui_core::authority::AuthorityState;
    use sui_core::authority::authority_store_tables::AuthorityPerpetualTables;
    use sui_core::authority::framework_injection;
    use sui_core::checkpoints::{CheckpointStore, CheckpointWatermark};
    use sui_framework::BuiltInFramework;
    use sui_macros::{
        clear_fail_point, nondeterministic, register_fail_point, register_fail_point_arg,
        register_fail_point_async, register_fail_point_if, register_fail_points, sim_test,
    };
    use sui_protocol_config::{
        Chain, ExecutionTimeEstimateParams, PerObjectCongestionControlMode, ProtocolConfig,
        ProtocolVersion,
    };
    use sui_rpc::proto::sui::rpc::v2::Checkpoint as ProtoCheckpoint;
    use sui_simulator::tempfile::TempDir;
    use sui_simulator::{SimConfig, configs::*};
    use sui_surfer::surf_strategy::SurfStrategy;
    use sui_swarm_config::network_config_builder::ConfigBuilder;
    use sui_types::SUI_ACCUMULATOR_ROOT_OBJECT_ID;
    use sui_types::base_types::{
        AuthorityName, ConciseableName, ObjectID, SequenceNumber, SuiAddress,
    };
    use sui_types::crypto::Signature;
    use sui_types::digests::TransactionDigest;
    use sui_types::effects::TransactionEffectsAPI;
    use sui_types::messages_checkpoint::VerifiedCheckpoint;
    use sui_types::signature::GenericSignature;
    use sui_types::supported_protocol_versions::SupportedProtocolVersions;
    use sui_types::traffic_control::{FreqThresholdConfig, PolicyConfig, PolicyType};
    use sui_types::transaction::{TransactionDataAPI, TransactionKind};
    use test_cluster::{
        DEFAULT_TEST_SPEED_OVERRIDES, TestCluster, TestClusterBuilder, TestSpeedOverrides,
    };
    use tracing::{error, info, trace};
    use typed_store::traits::Map;

    struct DeadValidator {
        node_id: sui_simulator::task::NodeId,
        dead_until: std::time::Instant,
    }

    fn test_config() -> SimConfig {
        env_config(
            uniform_latency_ms(10..20),
            [
                (
                    "regional_high_variance",
                    bimodal_latency_ms(30..40, 300..800, 0.005),
                ),
                (
                    "global_high_variance",
                    bimodal_latency_ms(60..80, 500..1500, 0.01),
                ),
            ],
        )
    }

    fn test_config_low_latency() -> SimConfig {
        env_config(constant_latency_ms(1), [])
    }

    fn get_var<T: FromStr>(name: &str, default: T) -> T
    where
        <T as FromStr>::Err: std::fmt::Debug,
    {
        std::env::var(name)
            .ok()
            .map(|v| v.parse().unwrap())
            .unwrap_or(default)
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_with_reconfig() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(2, 10_000, 1).await;
        test_simulated_load(test_cluster, 60).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_mainnet_config() {
        chain_config_smoke_test(Chain::Mainnet).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_testnet_config() {
        if sui_simulator::has_mainnet_protocol_config_override() {
            return;
        }
        chain_config_smoke_test(Chain::Testnet).await;
    }

    async fn chain_config_smoke_test(chain: Chain) {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        // 2 validators, 10 seconds per epoch.
        let test_cluster = init_test_cluster_builder(2, 10_000)
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Disable system overload checks for the test - during tests with crashes,
                // it is possible for overload protection to trigger due to validators
                // having queued certs which are missing dependencies.
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .with_num_unpruned_validators(1)
            .with_chain_override(chain)
            .build()
            .await
            .into();
        test_simulated_load(test_cluster, 30).await;
    }

    // Ensure that with half the committee enabling v2 and half not,
    // we still arrive at the same root state hash (we do not split brain
    // fork).
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_with_accumulator_v2_partial_upgrade() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = init_test_cluster_builder(4, 10000)
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Disable system overload checks for the test - during tests with crashes,
                // it is possible for overload protection to trigger due to validators
                // having queued certs which are missing dependencies.
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .with_global_state_hash_v2_enabled_callback(Arc::new(|idx| idx % 2 == 0))
            .build()
            .await
            .into();
        test_simulated_load(test_cluster, 60).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_with_reconfig_and_correlated_crashes() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        register_fail_point_if("correlated-crash-after-consensus-commit-boundary", || true);
        // TODO: enable this - right now it causes rocksdb errors when re-opening DBs
        //register_fail_point_if("correlated-crash-process-certificate", || true);

        let test_cluster = build_test_cluster(4, 15000, 1).await;
        test_simulated_load(test_cluster, 90).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_basic() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(7, 0, 1).await;
        test_simulated_load(test_cluster, 15).await;
    }

    // Every commit reserves randomness, as in production when commits are at least
    // random_beacon_min_round_interval_ms apart, so the checkpoint queue drains only through
    // the forced flush in CheckpointQueue::push_commit. Restarts replay from drained commits.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_randomness_every_commit() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_random_beacon_min_round_interval_ms_for_testing(1);
            config
        });
        let test_cluster = build_test_cluster(4, 20_000, 1).await;
        let node_restarter = test_cluster
            .random_node_restarter()
            .with_kill_interval_secs(5, 15)
            .with_restart_delay_secs(1, 10);
        node_restarter.run();
        test_simulated_load(test_cluster, 60).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_pq_accounts() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        // Gasless txs in the composite workload send SUI, which no chain allows by default.
        let _gasless_guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_gasless_allowed_token_types_for_testing(vec![(
                "0x2::sui::SUI".to_string(),
                0,
            )]);
            config
        });
        sui_benchmark::account_key::set_pq_account_fraction(0.5);
        let test_cluster = build_test_cluster(4, 10_000, 1).await;

        let mut composite_config = CompositeWorkloadConfig::balanced();
        composite_config.gasless_probability = 0.5;
        let mut simulated_load_config = SimulatedLoadConfig::default();
        simulated_load_config.remote_env = false;
        simulated_load_config.large_transaction_weight = 2;
        // Larger than the maximum transaction size, so the workload clamps each transaction to
        // the size limit minus the envelope headroom.
        simulated_load_config.large_transaction_size_bytes = 10_000_000;
        simulated_load_config.composite_config = Some(composite_config);
        // Gasless transactions come only from the composite workload, so it gets a larger share
        // of the load to make successful gasless ML-DSA-65 transactions likely on every seed.
        simulated_load_config.composite_weight = 6;
        // With 3 accounts, the transfer rotation differs from alternating between two.
        simulated_load_config.num_transfer_accounts = 3;
        // Only transactions sent by load accounts count, because setup accounts sign with
        // ML-DSA-65 at the same fraction. The hook runs after setup and before load starts, and
        // records a checkpoint so that the count starts near the start of the load.
        let load_start_checkpoint = Arc::new(AtomicU64::new(0));
        let load_start = load_start_checkpoint.clone();
        test_simulated_load_with_test_config(
            test_cluster.clone(),
            30,
            simulated_load_config,
            None,
            None,
            Some(move |cluster: Arc<TestCluster>| async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let highest = cluster.fullnode_handle.sui_node.with(|node| {
                    node.state()
                        .get_checkpoint_store()
                        .get_highest_executed_checkpoint_seq_number()
                        .expect("checkpoint store read failed")
                        .expect("no executed checkpoints")
                });
                load_start.store(highest, Ordering::Relaxed);
            }),
            true,
        )
        .await;

        let counts = count_successful_transactions_by_sender_scheme(
            &test_cluster,
            load_start_checkpoint.load(Ordering::Relaxed) + 1,
        );
        info!("successful transactions sent by benchmark accounts: {counts:?}");
        let (mldsa65, ed25519) = counts
            .by_workload
            .values()
            .fold((0, 0), |(m, e), c| (m + c.mldsa65, e + c.ed25519));
        let total = mldsa65 + ed25519;
        assert!(
            total > 0,
            "no benchmark account transaction was checkpointed"
        );
        let mldsa65_share = mldsa65 as f64 / total as f64;
        assert!(
            (0.25..=0.75).contains(&mldsa65_share),
            "ML-DSA-65 share of benchmark account transactions is {mldsa65_share}, expected about 0.5"
        );
        for workload in [
            "shared_counter",
            "transfer_object",
            "batch_payment",
            "delegation",
            "slow",
            "shared_object_deletion",
            "randomness",
            "randomized_transaction",
            "large_transaction",
            "composite",
            "gas_double_spend",
        ] {
            let counts = counts
                .by_workload
                .get(workload)
                .copied()
                .unwrap_or_default();
            assert!(
                counts.mldsa65 > 0,
                "{workload} checkpointed no successful ML-DSA-65 transaction: {counts:?}"
            );
        }
        assert!(
            counts.gasless_mldsa65 > 0,
            "no successful gasless ML-DSA-65 transaction was checkpointed"
        );
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct SchemeCounts {
        mldsa65: usize,
        ed25519: usize,
    }

    #[derive(Debug, Default)]
    struct SenderSchemeCounts {
        by_workload: BTreeMap<&'static str, SchemeCounts>,
        gasless_mldsa65: usize,
    }

    /// Counts successful transactions in checkpoints from `first_checkpoint` on by the workload
    /// and the signature scheme of their sender. Only load accounts count: setup accounts and
    /// senders that are not benchmark accounts, such as the cluster wallet, are left out.
    fn count_successful_transactions_by_sender_scheme(
        test_cluster: &Arc<TestCluster>,
        first_checkpoint: u64,
    ) -> SenderSchemeCounts {
        test_cluster.fullnode_handle.sui_node.with(|node| {
            let state = node.state();
            let checkpoint_store = state.get_checkpoint_store();
            let tx_cache = state.get_transaction_cache_reader();
            let highest = checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .expect("checkpoint store read failed")
                .expect("no executed checkpoints");

            let mut counts = SenderSchemeCounts::default();
            for seq in first_checkpoint..=highest {
                // Read checkpoint digests plus cached transactions and effects instead of
                // `full_checkpoint_content_v2`, which paginated state sync intentionally skips
                // and `CheckpointExecutor` prunes after `NUM_SAVED_FULL_CHECKPOINT_CONTENTS`.
                let summary = checkpoint_store
                    .get_checkpoint_by_sequence_number(seq)
                    .expect("checkpoint summary read failed")
                    .unwrap_or_else(|| panic!("fullnode has no summary for checkpoint {seq}"));
                let contents = checkpoint_store
                    .get_checkpoint_contents(&summary.content_digest)
                    .expect("checkpoint contents read failed")
                    .unwrap_or_else(|| panic!("fullnode has no contents for checkpoint {seq}"));
                for digests in contents.iter() {
                    let effects = tx_cache.get_effects(&digests.effects).unwrap_or_else(|| {
                        panic!(
                            "fullnode has no effects for tx {} in checkpoint {seq}",
                            digests.transaction
                        )
                    });
                    if !effects.status().is_ok() {
                        continue;
                    }
                    let transaction = tx_cache
                        .get_transaction_block(&digests.transaction)
                        .unwrap_or_else(|| {
                            panic!(
                                "fullnode has no transaction {} in checkpoint {seq}",
                                digests.transaction
                            )
                        });
                    let tx_data = transaction.data().transaction_data();
                    let sender = tx_data.sender();
                    let Some((workload, AccountRole::Load)) =
                        sui_benchmark::account_key::workload_of(&sender)
                    else {
                        continue;
                    };
                    let sender_signature = transaction.tx_signatures().iter().find(|signature| {
                        signature
                            .to_public_key()
                            .is_ok_and(|key| SuiAddress::from(&key) == sender)
                    });
                    let workload_counts = counts.by_workload.entry(workload).or_default();
                    match sender_signature {
                        Some(GenericSignature::Signature(Signature::MLDSA65SuiSignature(_))) => {
                            workload_counts.mldsa65 += 1;
                            if tx_data.gas_price() == 0 {
                                counts.gasless_mldsa65 += 1;
                            }
                        }
                        Some(GenericSignature::Signature(Signature::Ed25519SuiSignature(_))) => {
                            workload_counts.ed25519 += 1
                        }
                        _ => {}
                    }
                }
            }
            counts
        })
    }

    /// Runs the large-transaction workload in isolation and asserts it generates load.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_large_transaction() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 10_000, 1).await;
        let mut simulated_load_config = SimulatedLoadConfig::default();
        simulated_load_config.remote_env = false;
        simulated_load_config.large_transaction_weight = 1;
        simulated_load_config.large_transaction_size_bytes = 10_000;
        simulated_load_config.shared_counter_weight = 0;
        simulated_load_config.transfer_object_weight = 0;
        simulated_load_config.delegation_weight = 0;
        simulated_load_config.batch_payment_weight = 0;
        simulated_load_config.shared_deletion_weight = 0;
        simulated_load_config.randomness_weight = 0;
        simulated_load_config.randomized_transaction_weight = 0;
        simulated_load_config.slow_weight = 0;
        simulated_load_config.composite_weight = 0;
        simulated_load_config.gas_double_spend_weight = 0;
        info!("Simulated load config: {:?}", simulated_load_config);

        test_simulated_load_with_test_config(
            test_cluster,
            30,
            simulated_load_config,
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            false,
        )
        .await;
    }

    /// Tests conflicting transfer workload which creates contention by submitting
    /// conflicting transactions as soft bundles. The soft bundle ensures deterministic
    /// ordering: first transaction succeeds, subsequent ones fail with ObjectLockConflict.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_conflicting_transfers() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 10_000, 1).await;
        let mut simulated_load_config = SimulatedLoadConfig::default();
        // Use LocalValidatorAggregatorProxy for soft bundle support
        simulated_load_config.remote_env = false;
        // Enable conflicting transfer workload. Weight 2 keeps it on par with the
        // inherited default weights (randomized transaction, composite).
        simulated_load_config.conflicting_transfer_weight = 2;
        simulated_load_config.num_contested_objects = 5;
        // Disable other workloads to isolate testing
        simulated_load_config.shared_counter_weight = 0;
        simulated_load_config.transfer_object_weight = 2;
        simulated_load_config.delegation_weight = 0;
        simulated_load_config.batch_payment_weight = 0;
        simulated_load_config.shared_deletion_weight = 0;
        simulated_load_config.randomness_weight = 0;
        simulated_load_config.slow_weight = 0;
        // Gas double-spend creates the same object-lock contention this test asserts on.
        simulated_load_config.gas_double_spend_weight = 0;
        info!("Simulated load config: {:?}", simulated_load_config);

        test_simulated_load_with_test_config(
            test_cluster,
            30,
            simulated_load_config,
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            false, // disable surfer to isolate the test
        )
        .await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_restarts() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 0, 1).await;
        let node_restarter = test_cluster
            .random_node_restarter()
            .with_kill_interval_secs(5, 15)
            .with_restart_delay_secs(1, 10);
        node_restarter.run();
        test_simulated_load(test_cluster, 120).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_rolling_restarts_all_validators() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 330_000, 1).await;

        let validators = test_cluster.get_validator_pubkeys();
        let test_cluster_clone = test_cluster.clone();
        let restarter_task = tokio::task::spawn(async move {
            for _ in 0..4 {
                for validator in validators.iter() {
                    info!("Killing validator {:?}", validator.concise());
                    test_cluster_clone.stop_node(validator);
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    info!("Starting validator {:?}", validator.concise());
                    test_cluster_clone.start_node(validator).await;
                }
            }
        });
        test_simulated_load(test_cluster.clone(), 330).await;
        restarter_task.await.unwrap();
        test_cluster.wait_for_epoch_all_nodes(1).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_reconfig_restarts() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 10_000, 1).await;
        // Graceful stops let async tasks run briefly after blocking work is cancelled, which
        // hard kills cannot exercise.
        let node_restarter = test_cluster
            .random_node_restarter()
            .with_kill_interval_secs(2, 6)
            .with_restart_delay_secs(1, 5)
            .with_graceful_shutdown();
        node_restarter.run();

        // Conflicting transactions get reject votes, which sends them through the commit
        // finalizer's indirect finalization.
        let mut composite_config = CompositeWorkloadConfig::balanced();
        composite_config.conflicting_transaction_probability = 0.5;
        let simulated_load_config = SimulatedLoadConfig {
            composite_config: Some(composite_config),
            gas_double_spend_weight: 3,
            ..Default::default()
        };
        test_simulated_load_with_test_config(
            test_cluster,
            120,
            simulated_load_config,
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            true, // enable_surfer
        )
        .await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_small_committee_reconfig() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(1, 10_000, 0).await;
        test_simulated_load(test_cluster, 120).await;
    }

    /// Get a list of nodes that we don't want to kill in the crash recovery tests.
    /// This includes the client node which is the node that is running the test, as well as
    /// rpc fullnode which are needed to run the benchmark.
    fn get_keep_alive_nodes(cluster: &TestCluster) -> HashSet<sui_simulator::task::NodeId> {
        let mut keep_alive_nodes = HashSet::new();
        keep_alive_nodes.insert(
            cluster
                .fullnode_handle
                .sui_node
                .with(|n| n.get_sim_node_id()),
        );
        // The observer fullnode is deliberately NOT kept alive: the cluster holds no
        // handle to it, so the simulator can kill and restart it like any validator,
        // and the final catch-up assertion covers its crash recovery.
        keep_alive_nodes.insert(sui_simulator::current_simnode_id());
        keep_alive_nodes
    }

    fn handle_failpoint(
        dead_validator: Arc<Mutex<Option<DeadValidator>>>,
        keep_alive_nodes: HashSet<sui_simulator::task::NodeId>,
        grace_period: Arc<Mutex<Option<Instant>>>,
        probability: f64,
    ) {
        let mut dead_validator = dead_validator.lock().unwrap();
        let mut grace_period = grace_period.lock().unwrap();
        let cur_node = sui_simulator::current_simnode_id();

        if keep_alive_nodes.contains(&cur_node) {
            return;
        }

        // do not fail multiple nodes at a time.
        if let Some(dead) = &*dead_validator {
            if dead.node_id != cur_node && dead.dead_until > Instant::now() {
                return;
            }
        }

        // otherwise, possibly fail the current node
        let mut rng = thread_rng();
        if rng.gen_range(0.0..1.0) < probability {
            // clear grace period if expired
            if let Some(t) = *grace_period {
                if t < Instant::now() {
                    *grace_period = None;
                }
            }

            // check if any node is in grace period
            if grace_period.is_some() {
                trace!(?cur_node, "grace period in effect, not failing node");
                return;
            }

            let restart_after = Duration::from_millis(rng.gen_range(10000..20000));
            let dead_until = Instant::now() + restart_after;

            // Prevent the same node from being restarted again rapidly.
            let alive_until = dead_until + Duration::from_millis(rng.gen_range(5000..30000));
            *grace_period = Some(alive_until);

            error!(?cur_node, ?dead_until, ?alive_until, "killing node");

            *dead_validator = Some(DeadValidator {
                node_id: cur_node,
                dead_until,
            });

            // must manually release lock before calling kill_current_node, which panics
            // and would poison the lock.
            drop(grace_period);
            drop(dead_validator);

            sui_simulator::task::kill_current_node(Some(restart_after));
        }
    }

    // Runs object pruning and compaction for object table in `state` probabistically.
    async fn handle_failpoint_prune_and_compact(state: Arc<AuthorityState>, probability: f64) {
        {
            let mut rng = thread_rng();
            if rng.gen_range(0.0..1.0) > probability {
                return;
            }
        }
        state
            .database_for_testing()
            .prune_objects_and_compact_for_testing(state.get_checkpoint_store())
            .await;
    }

    async fn delay_failpoint<R>(range_ms: R, probability: f64)
    where
        R: SampleRange<u64>,
    {
        let duration = {
            let mut rng = thread_rng();
            if rng.gen_range(0.0..1.0) < probability {
                info!("Matched probability threshold for delay failpoint. Delaying...");
                Some(Duration::from_millis(rng.gen_range(range_ms)))
            } else {
                None
            }
        };
        if let Some(duration) = duration {
            tokio::time::sleep(duration).await;
        }
    }

    // Tests load with aggressive pruning and compaction.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_reconfig_with_prune_and_compact() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 10000, 0).await;

        let node_state = test_cluster.fullnode_handle.sui_node.clone().state();
        register_fail_point_async("prune-and-compact", move || {
            handle_failpoint_prune_and_compact(node_state.clone(), 0.5)
        });

        test_simulated_load(test_cluster, 60).await;
        // The fail point holds a reference to `node_state`, which we need to release before the test ends.
        clear_fail_point("prune-and-compact");
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_reconfig_with_crashes_and_delays() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        // In this test DKG normally completes at commit rounds 6-9. Placing the timeout inside
        // that range means that, with `allow_dkg_completion_after_timeout`, roughly half of the
        // epochs complete DKG on time and the rest time out first and recover a few commits
        // later, so the cancel-then-recover transition is exercised under crashes and delays.
        // Epochs where the rb-dkg fail point below drops sends still fail quickly rather than
        // at round 3000, which keeps the epoch transition within the surfer's 120s window.
        let _dkg_timeout_guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_random_beacon_dkg_timeout_round_for_testing(6);
            config
        });

        register_fail_point_if("select-random-cache", || true);

        // Randomize each node's execution concurrency limit (re-drawn on restart),
        // including limits small enough to force transactions through the causal-next
        // admission lane. Only this test does so: low draws cut cluster throughput,
        // which would skew the transaction-count assertions of other tests.
        register_fail_point_arg("execution-concurrency-limit", || {
            Some(thread_rng().gen_range(1..=8usize))
        });

        let test_cluster = Arc::new(
            init_test_cluster_builder(4, 10000)
                .with_num_unpruned_validators(4)
                .build()
                .await,
        );

        let dead_validator_orig: Arc<Mutex<Option<DeadValidator>>> = Default::default();
        let grace_period: Arc<Mutex<Option<Instant>>> = Default::default();

        let dead_validator = dead_validator_orig.clone();
        let keep_alive_nodes = get_keep_alive_nodes(&test_cluster);
        let keep_alive_nodes_clone = keep_alive_nodes.clone();
        let grace_period_clone = grace_period.clone();
        register_fail_points(
            &[
                "batch-write-before",
                "batch-write-after",
                "put-cf-before",
                "put-cf-after",
                "delete-cf-before",
                "delete-cf-after",
                "transaction-commit",
                "highest-executed-checkpoint",
            ],
            move || {
                handle_failpoint(
                    dead_validator.clone(),
                    keep_alive_nodes_clone.clone(),
                    grace_period_clone.clone(),
                    0.02,
                );
            },
        );

        let dead_validator = dead_validator_orig.clone();
        let keep_alive_nodes_clone = keep_alive_nodes.clone();
        let grace_period_clone = grace_period.clone();
        register_fail_point("crash", move || {
            handle_failpoint(
                dead_validator.clone(),
                keep_alive_nodes_clone.clone(),
                grace_period_clone.clone(),
                0.01,
            );
        });

        // Narwhal & Consensus 2.0 fail points.
        let dead_validator = dead_validator_orig.clone();
        let keep_alive_nodes_clone = keep_alive_nodes.clone();
        let grace_period_clone = grace_period.clone();
        register_fail_points(
            &[
                "narwhal-rpc-response",
                "narwhal-store-before-write",
                "narwhal-store-after-write",
                "consensus-store-before-write",
                "consensus-store-after-write",
                "consensus-after-propose",
                "consensus-after-leader-schedule-change",
                "consensus-after-handle-commit",
            ],
            move || {
                handle_failpoint(
                    dead_validator.clone(),
                    keep_alive_nodes_clone.clone(),
                    grace_period_clone.clone(),
                    0.001,
                );
            },
        );
        register_fail_point_async("narwhal-delay", || delay_failpoint(10..20, 0.001));

        let dead_validator = dead_validator_orig.clone();
        let keep_alive_nodes_clone = keep_alive_nodes.clone();
        let grace_period_clone = grace_period.clone();
        register_fail_point_async("consensus-rpc-response", move || {
            let dead_validator = dead_validator.clone();
            let keep_alive_nodes_clone = keep_alive_nodes_clone.clone();
            let grace_period_clone = grace_period_clone.clone();
            async move {
                handle_failpoint(
                    dead_validator.clone(),
                    keep_alive_nodes_clone.clone(),
                    grace_period_clone.clone(),
                    0.001,
                );
            }
        });
        register_fail_point_async("consensus-delay", || delay_failpoint(10..20, 0.001));
        register_fail_point_async("randomness-delay", || delay_failpoint(10..1000, 0.5));

        // Cause DKG to fail ~5% of the time. With 4 validators and crashes reducing the active
        // quorum, empirically ~6% per-validator skip rate produces ~5% DKG failure per epoch.
        register_fail_point_if("rb-dkg", || thread_rng().gen_bool(0.06));

        test_simulated_load(test_cluster, 120).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_reconfig_crashes_during_epoch_change() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 10000, 1).await;

        let dead_validator: Arc<Mutex<Option<DeadValidator>>> = Default::default();
        let keep_alive_nodes = get_keep_alive_nodes(&test_cluster);
        let grace_period: Arc<Mutex<Option<Instant>>> = Default::default();
        register_fail_points(&["before-open-new-epoch-store"], move || {
            handle_failpoint(
                dead_validator.clone(),
                keep_alive_nodes.clone(),
                grace_period.clone(),
                1.0,
            );
        });
        test_simulated_load(test_cluster, 120).await;
    }

    #[cfg(not(tidehunter))]
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_checkpoint_pruning() {
        let test_cluster = build_test_cluster(10, 10000, 0).await;
        test_simulated_load(test_cluster.clone(), 30).await;

        let swarm_dir = test_cluster.swarm.dir().join(AUTHORITIES_DB_NAME);
        let random_validator_path = std::fs::read_dir(swarm_dir).unwrap().next().unwrap();
        let validator_path = random_validator_path.unwrap().path();
        let checkpoint_store =
            CheckpointStore::open_readonly(&validator_path.join("live").join("checkpoints"));

        let pruned = checkpoint_store
            .watermarks
            .get(&CheckpointWatermark::HighestPruned)
            .unwrap()
            .unwrap()
            .0;
        assert!(pruned > 0);
    }

    // Tests cluster liveness when shared object congestion control is on.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_shared_object_congestion_control() {
        // Consensus commits land roughly this often in these simtests, which is how a deferral
        // round budget is converted into elapsed time below.
        const ASSUMED_COMMIT_PERIOD_MS: u64 = 200;
        const DEFAULT_LOAD_DURATION_SECS: u64 = 60;

        // How long the load phase actually runs. test_simulated_load_with_test_config applies the
        // same SIM_STRESS_TEST_DURATION_SECS override internally, but the deferral horizon picked
        // below has to be sized against the run, so it is needed here too. The nightly stress job
        // (scripts/simtest/simtest-run.sh) sets this to 300.
        let load_duration_secs =
            get_var("SIM_STRESS_TEST_DURATION_SECS", DEFAULT_LOAD_DURATION_SECS);

        let mode;
        let max_deferral_rounds;
        {
            let mut rng = thread_rng();
            // These knobs are drawn far wider than any production value on purpose: the point is to
            // put the scheduler under congestion regimes it would never meet on a real network and
            // check it stays live. The low end of target_utilization is the aggressive one - at a
            // few percent, each shared object's per-commit budget is a small fraction of a commit
            // period while a single transaction can cost hundreds of milliseconds of (synthetic)
            // execution time, so a hot object builds a deep queue of deferred transactions.
            mode = PerObjectCongestionControlMode::ExecutionTimeEstimate(
                ExecutionTimeEstimateParams {
                    target_utilization: rng.gen_range(1..=100),
                    allowed_txn_cost_overage_burst_limit_us: rng.gen_range(0..500_000),
                    randomness_scalar: rng.gen_range(10..=50),
                    max_estimate_us: 1_500_000,
                    stored_observations_num_included_checkpoints: 10,
                    stored_observations_limit: rng.gen_range(1..=20),
                    stake_weighted_median_threshold: 0,
                    default_none_duration_for_new_keys: true,
                    observations_chunk_size: Some(18),
                },
            );
            max_deferral_rounds = if rng.gen_bool(0.5) {
                // Short horizon: congested transactions exhaust their deferral budget quickly and
                // are cancelled. Covers the cancellation path.
                rng.gen_range(0..20)
            } else {
                // Long horizon: congested transactions stay deferred across many commits and have
                // to eventually execute rather than be cancelled. Covers the liveness path.
                //
                // The horizon has to fit inside the run rather than being a fixed range. A
                // transaction deferred for N rounds occupies about N * ASSUMED_COMMIT_PERIOD_MS
                // before it resolves. The cluster's epoch is 30s (see build_test_cluster below) and
                // this test disables the epoch close deadline, so epoch close waits for the entire
                // deferred backlog to drain. If the horizon outlives the run, the first epoch
                // boundary never completes: every validator moves to RejectAllCerts and rejects all
                // user transactions for the remainder of the test, so nothing past the 30s mark is
                // exercised at all.
                //
                // A fixed 500..1000 (100-200s of deferral) did exactly that under the default 60s
                // duration - it was sized for the 300s nightly profile. Cap the horizon at a
                // quarter of the run so the backlog drains, the epoch closes, and load keeps
                // flowing for the rest of the test. A duration of 0 means "run unbounded", in which
                // case there is no run length to fit inside.
                let max_rounds = if load_duration_secs == 0 {
                    1000
                } else {
                    (load_duration_secs * 1000 / 4 / ASSUMED_COMMIT_PERIOD_MS).clamp(20, 1000)
                };
                rng.gen_range(max_rounds / 2..=max_rounds)
            };
        }

        info!(
            "test_simulated_load_shared_object_congestion_control setup.
             mode: {mode:?},
             max_deferral_rounds: {max_deferral_rounds:?}",
        );

        let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
            config.set_per_object_congestion_control_mode_for_testing(mode);
            config.set_max_deferral_rounds_for_congestion_control_for_testing(max_deferral_rounds);
            // Production runs max_deferral_rounds = 10 and epoch_close_deadline_ms = Some(120_000):
            // deferrals resolve in seconds, so reaching the deadline means something is genuinely
            // stuck, and the failsafe abandons the deferred transactions and fires debug_fatal.
            // This test's long-horizon branch defers transactions for far longer than production
            // ever would, and those deferrals are still making progress - each round moves the
            // transaction closer to its round limit. The failsafe cannot tell the two apart, so it
            // would abandon them and panic the simtest (#27315). Disable it here so epoch close
            // instead waits for the deferrals to resolve, which is the liveness property this test
            // is about. The failsafe keeps its own unit tests and e2e simtest.
            //
            // Disabling it means epoch close has no upper bound in this test, which is why the
            // deferral horizon above is capped against the run length.
            config.disable_epoch_close_deadline_ms_for_testing();
            config
        });

        let test_cluster = build_test_cluster(4, 30000, 2).await;
        let mut simulated_load_config = SimulatedLoadConfig::default();
        {
            let mut rng = thread_rng();
            simulated_load_config.shared_counter_weight = if rng.gen_bool(0.5) { 10 } else { 100 };
            simulated_load_config.num_shared_counters = match rng.gen_range(0..=2) {
                0 => None, // shared_counter_hotness_factor is in play in this case.
                n => Some(n),
            };
            simulated_load_config.shared_counter_hotness_factor = rng.gen_range(50..=100);

            // Use shared_counter_max_tip to make transactions to have different gas prices.
            simulated_load_config.use_shared_counter_max_tip = rng.gen_bool(0.25);
            simulated_load_config.shared_counter_max_tip = rng.gen_range(1..=1000);
            simulated_load_config.shared_counter_gas_price_multiplier = rng.gen_range(1.0..=10.0);

            // Always enable the randomized tx workload in this test.
            simulated_load_config.randomized_transaction_weight = 2;
            // Disable concurrent transactions in congestion control test to avoid lock conflicts
            simulated_load_config.randomized_transaction_concurrency = 1;
            info!("Simulated load config: {:?}", simulated_load_config);
        }

        test_simulated_load_with_test_config(
            test_cluster,
            load_duration_secs,
            simulated_load_config,
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            true, // enable_surfer
        )
        .await;
    }

    // Tests cluster defense against failing transaction floods Traffic Control
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_expected_failure_traffic_control() {
        // TODO: can we get away with significantly increasing this?
        let target_qps = get_var("SIM_STRESS_TEST_QPS", 10);
        let num_workers = get_var("SIM_STRESS_TEST_WORKERS", 10);

        let expected_tps = target_qps * num_workers;
        let error_policy_type = PolicyType::FreqThreshold(FreqThresholdConfig {
            client_threshold: expected_tps / 2,
            window_size_secs: 5,
            update_interval_secs: 1,
            ..Default::default()
        });
        info!(
            "test_simulated_load_expected_failure_traffic_control setup.
             Policy type: {:?}",
            error_policy_type
        );

        let policy_config = PolicyConfig {
            connection_blocklist_ttl_sec: 1,
            error_policy_type,
            dry_run: false,
            ..Default::default()
        };
        ProtocolConfig::enable_small_checkpoint_tx_limits_in_tests();
        let network_config = ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(4).unwrap())
            .with_policy_config(Some(policy_config))
            .with_epoch_duration(10000)
            .build();
        let test_cluster = Arc::new(
            TestClusterBuilder::new()
                .set_network_config(network_config)
                .disable_fullnode_pruning()
                .with_test_speed_overrides(BENCHMARK_SPEED_OVERRIDES)
                .build()
                .await,
        );

        let mut simulated_load_config = SimulatedLoadConfig::default();
        {
            simulated_load_config.expected_failure_weight = 40;
            simulated_load_config.expected_failure_config.failure_type =
                ExpectedFailureType::try_from(0).unwrap();
            info!("Simulated load config: {:?}", simulated_load_config);
        }

        test_simulated_load_with_test_config(
            test_cluster,
            50,
            simulated_load_config,
            Some(target_qps),
            Some(num_workers),
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            true, // enable_surfer
        )
        .await;
    }

    // Tests cluster liveness across a DKG timeout. With `allow_dkg_completion_after_timeout`
    // enabled, DKG in this test completes shortly after the timeout round, so this exercises the
    // cancellation window followed by mid-epoch randomness recovery under load. See
    // `test_simulated_load_dkg_permanent_failure` for the case where DKG never completes.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_dkg_failure() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
            config.set_random_beacon_dkg_timeout_round_for_testing(0);
            // Late completion is not enabled on every chain yet.
            config.set_allow_dkg_completion_after_timeout_for_testing(true);
            config
        });

        // Fires on each validator (and observing fullnode) whose DKG completes past the timeout.
        let late_completions = Arc::new(AtomicUsize::new(0));
        let late_completions_clone = late_completions.clone();
        register_fail_point("rb-dkg-completed-after-timeout", move || {
            late_completions_clone.fetch_add(1, Ordering::Relaxed);
        });

        let test_cluster = build_test_cluster(4, 30_000, 1).await;
        test_simulated_load(test_cluster.clone(), 120).await;

        // Verify reconfiguration still completes after the DKG timeout/recovery cycles.
        test_cluster.wait_for_epoch(None).await;

        // Without this the test would also pass if DKG never recovered, which is what
        // `test_simulated_load_dkg_permanent_failure` covers.
        let late_completions = late_completions.load(Ordering::Relaxed);
        assert!(
            late_completions >= test_cluster.all_validator_handles().len(),
            "expected DKG to complete after its timeout on every validator, \
             saw {late_completions} late completions"
        );
        clear_fail_point("rb-dkg-completed-after-timeout");
    }

    // Tests cluster liveness (including epoch close) when DKG can never complete, since the
    // fail point suppresses all DKG sends for the entire test.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_dkg_permanent_failure() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
            config.set_random_beacon_dkg_timeout_round_for_testing(0);
            config
        });
        register_fail_point_if("rb-dkg", || true);

        let test_cluster = build_test_cluster(4, 30_000, 1).await;
        test_simulated_load(test_cluster.clone(), 60).await;

        // Verify epoch close is not blocked by the never-completing DKG: reconfiguration
        // must still complete (the fail point remains active during this wait).
        test_cluster.wait_for_epoch(None).await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_data_ingestion_pipeline() {
        let path = nondeterministic!(TempDir::new().unwrap()).keep();
        let test_cluster = Arc::new(
            init_test_cluster_builder(4, 10000)
                .with_data_ingestion_dir(path.clone())
                .build()
                .await,
        );
        test_simulated_load(test_cluster, 30).await;

        let checkpoint_files: Vec<_> = std::fs::read_dir(path)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| {
                        entry.path().is_file()
                            && entry
                                .path()
                                .to_str()
                                .is_some_and(|s| s.ends_with(".binpb.zst"))
                    })
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_else(|_| vec![]);
        assert!(checkpoint_files.len() > 0);
        let bytes = std::fs::read(checkpoint_files.first().unwrap()).unwrap();
        let decompressed = zstd::decode_all(&bytes[..]).expect("failed to decompress checkpoint");
        let proto_checkpoint =
            ProtoCheckpoint::decode(&decompressed[..]).expect("failed to decode checkpoint");
        let _checkpoint: sui_types::full_checkpoint_content::Checkpoint = (&proto_checkpoint)
            .try_into()
            .expect("failed to convert checkpoint");
    }

    // Tests the correctness of large consensus commit transaction due to large number
    // of cancelled transactions. Note that we use a low latency configuration since
    // simtest has low timeout tolerance and it is not designed to test performance.
    #[sim_test(config = "test_config_low_latency()")]
    async fn test_simulated_load_large_consensus_commit_prologue_size() {
        let mut additional_cancelled_txns = Vec::new();
        let num_txns = thread_rng().gen_range(500..2000);
        info!("Adding additional {num_txns} cancelled txns in consensus commit prologue.");

        // Note that we need to construct the additional assigned object versions outside of
        // fail point arg so that the same assigned object versions are used for all nodes in
        // all consensus commit to preserve the determinism.
        for _ in 0..num_txns {
            let num_objs = thread_rng().gen_range(1..15);
            let mut assigned_object_versions = Vec::new();
            for _ in 0..num_objs {
                assigned_object_versions.push((
                    (ObjectID::random(), SequenceNumber::UNKNOWN),
                    SequenceNumber::CONGESTED,
                ));
            }
            additional_cancelled_txns.push((TransactionDigest::random(), assigned_object_versions));
        }

        // Register the fail point before the cluster starts processing any consensus commits.
        // `register_fail_point_arg` mutates process-global state with no synchronization to
        // consensus rounds; registering it after `build_test_cluster` had already let validators
        // start committing meant different validators could observe it becoming active on
        // different rounds (whichever round each validator happened to be processing at the
        // moment the registration landed), causing them to build different (but individually
        // self-consistent) ConsensusCommitPrologue transactions for the same round - a real
        // checkpoint fork.
        register_fail_point_arg("additional_cancelled_txns_for_tests", move || {
            Some(additional_cancelled_txns.clone())
        });

        let test_cluster = build_test_cluster(4, 10_000, 1).await;

        test_simulated_load(test_cluster.clone(), 30).await;
    }

    // TODO add this back once flakiness is resolved
    #[ignore]
    #[cfg(not(tidehunter))]
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_pruning() {
        let epoch_duration_ms = 10_000;
        let test_cluster = build_test_cluster(4, epoch_duration_ms, 0).await;
        test_simulated_load(test_cluster.clone(), 30).await;

        let swarm_dir = test_cluster.swarm.dir().join(AUTHORITIES_DB_NAME);
        let random_validator_path = std::fs::read_dir(swarm_dir).unwrap().next().unwrap();
        let validator_path = random_validator_path.unwrap().path();
        let store = AuthorityPerpetualTables::open_readonly(&validator_path.join("store"));
        let checkpoint_store = CheckpointStore::open_readonly(&validator_path.join("checkpoints"));

        let pruned = store.pruned_checkpoint.get(&()).unwrap().unwrap();
        assert!(pruned > 0);
        let pruned_checkpoint: VerifiedCheckpoint = checkpoint_store
            .certified_checkpoints
            .get(&pruned)
            .unwrap()
            .unwrap()
            .into();
        let pruned_epoch = pruned_checkpoint.epoch();
        let expected_checkpoint = checkpoint_store
            .epoch_last_checkpoint_map
            .get(&pruned_epoch)
            .unwrap()
            .unwrap();
        assert_eq!(expected_checkpoint, pruned);
    }

    #[sim_test(config = "test_config()")]
    async fn test_upgrade_compatibility() {
        // The test starts on the previous protocol version, where deferral-key collisions retain
        // legacy behavior. Let the compatibility run continue until the gated fix activates.
        register_debug_fatal_handler!(
            "Deferral key collision displaced finalized transactions",
            || {}
        );

        // This test is intended to test the compatibility of the latest protocol version with
        // the previous protocol version. It does this by starting a network with
        // the previous protocol version that this binary supports, and then upgrading the network
        // to the latest protocol version.
        tokio::time::timeout(
            Duration::from_secs(1000),
            test_protocol_upgrade_compatibility_impl(),
        )
        .await
        .expect("testnet upgrade compatibility test timed out");
    }

    async fn test_protocol_upgrade_compatibility_impl() {
        // Override record_time_estimate_processed for protocol versions before 88 in tests
        // to correct for known issue that appeared on mainnet.
        let _guard = ProtocolConfig::apply_overrides_for_testing(|version, mut config| {
            if version.as_u64() <= 87 {
                config.set_record_time_estimate_processed_for_testing(true);
            }
            config.set_ignore_execution_time_observations_after_certs_closed_for_testing(true);
            config.set_record_time_estimate_processed_for_testing(true);
            config.set_prepend_prologue_tx_in_consensus_commit_in_checkpoints_for_testing(true);
            config.set_consensus_checkpoint_signature_key_includes_digest_for_testing(true);
            config.set_cancel_for_failed_dkg_early_for_testing(true);
            config.set_use_mfp_txns_in_load_initial_object_debts_for_testing(true);
            config.set_authority_capabilities_v2_for_testing(true);
            config
        });

        let max_ver = ProtocolVersion::MAX.as_u64();
        let manifest = sui_framework_snapshot::load_bytecode_snapshot_manifest();

        let Some((&starting_version, _)) = manifest.range(..max_ver).last() else {
            panic!("Couldn't find previously supported version");
        };

        let init_framework =
            sui_framework_snapshot::load_bytecode_snapshot(starting_version).unwrap();
        let test_cluster = Arc::new(
            init_test_cluster_builder(4, 15000)
                .with_protocol_version(ProtocolVersion::new(starting_version))
                .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                    starting_version,
                    starting_version,
                ))
                .with_fullnode_supported_protocol_versions_config(
                    SupportedProtocolVersions::new_for_testing(starting_version, max_ver),
                )
                .with_objects(init_framework.into_iter().map(|p| p.genesis_object()))
                .with_stake_subsidy_start_epoch(10)
                .build()
                .await,
        );
        let test_cluster_clone = test_cluster.clone();

        let finished = Arc::new(AtomicBool::new(false));
        let finished_clone = finished.clone();
        let _handle = tokio::task::spawn(async move {
            info!("Running from version {starting_version} to version {max_ver}");
            for version in starting_version..=max_ver {
                info!("Targeting protocol version: {version}");
                test_cluster.wait_for_all_nodes_upgrade_to(version).await;
                info!("All nodes are at protocol version: {version}");
                // Let all nodes run for a few epochs at this version
                tokio::time::sleep(Duration::from_secs(30)).await;
                if version == max_ver {
                    break;
                }
                let next_version = version + 1;
                let new_framework = sui_framework_snapshot::load_bytecode_snapshot(next_version);
                let new_framework_ref = match &new_framework {
                    Ok(f) => Some(f.iter().collect::<Vec<_>>()),
                    Err(_) => {
                        if next_version == max_ver {
                            Some(BuiltInFramework::iter_system_packages().collect::<Vec<_>>())
                        } else {
                            // Often we want to be able to create multiple protocol config versions
                            // on main that none have shipped to any production network. In this case,
                            // some of the protocol versions may not have a framework snapshot.
                            None
                        }
                    }
                };
                if let Some(new_framework_ref) = new_framework_ref {
                    for package in new_framework_ref {
                        framework_injection::set_override(package.id, package.modules().clone());
                    }
                    info!("Framework injected for next_version {next_version}");
                } else {
                    info!("No framework snapshot to inject for next_version {next_version}");
                }
                test_cluster
                    .update_validator_supported_versions(
                        SupportedProtocolVersions::new_for_testing(starting_version, next_version),
                    )
                    .await;
                info!("Updated validator supported versions to include next_version {next_version}")
            }
            finished_clone.store(true, Ordering::SeqCst);
        });

        test_simulated_load(test_cluster_clone, 150).await;
        for _ in 0..150 {
            if finished.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }

        assert!(finished.load(Ordering::SeqCst));
    }

    #[sim_test(config = "test_config()")]
    async fn test_randomness_partial_sig_failures() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(6, 20_000, 1).await;

        // Network should continue as long as f+1 nodes (in this case 3/6) are sending partial signatures.
        let eligible_nodes: HashSet<_> = test_cluster
            .swarm
            .validator_nodes()
            .take(3)
            .map(|v| v.get_node_handle().unwrap().with(|n| n.get_sim_node_id()))
            .collect();

        register_fail_point_if("rb-send-partial-signatures", move || {
            handle_bool_failpoint(&eligible_nodes, 1.0)
        });

        test_simulated_load(test_cluster, 60).await
    }

    #[sim_test(config = "test_config()")]
    async fn test_randomness_dkg_failures() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(6, 20_000, 1).await;

        // Network should continue as long as nodes are participating in DKG representing
        // stake equal to 2f+1 PLUS proportion of stake represented by the
        // `random_beacon_reduction_allowed_delta` ProtocolConfig option.
        // In this case we make sure it still works with 5/6 validators.
        let eligible_nodes: HashSet<_> = test_cluster
            .swarm
            .validator_nodes()
            .take(1)
            .map(|v| v.get_node_handle().unwrap().with(|n| n.get_sim_node_id()))
            .collect();

        register_fail_point_if("rb-dkg", move || {
            handle_bool_failpoint(&eligible_nodes, 1.0)
        });

        test_simulated_load(test_cluster, 60).await
    }

    async fn build_backpressure_test_cluster(epoch_duration_ms: u64) -> Arc<TestCluster> {
        let mut cache_config: ExecutionCacheConfig = Default::default();
        // make sure we don't halt even with absurdly low backpressure threshold
        // To validate this, change backpressure::Watermarks::should_suppress_backpressure() to
        // always return false and verify the test fails.
        match &mut cache_config {
            ExecutionCacheConfig::WritebackCache {
                backpressure_threshold,
                backpressure_threshold_for_rpc,
                ..
            } => {
                *backpressure_threshold = Some(1);
                // for the tests to pass we still need to be able to submit transactions
                // during backpressure.
                *backpressure_threshold_for_rpc = Some(10000);
            }
            _ => panic!(),
        }

        init_test_cluster_builder_without_small_checkpoints(4, epoch_duration_ms)
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Disable system overload checks for the test - during tests with crashes,
                // it is possible for overload protection to trigger due to validators
                // having queued certs which are missing dependencies.
                check_system_overload_at_signing: false,
                max_txn_age_in_queue: Duration::from_secs(10000),
                max_transaction_manager_queue_length: 10000,
                max_transaction_manager_per_object_queue_length: 10000,
                ..Default::default()
            })
            .with_execution_cache_config(cache_config)
            .build()
            .await
            .into()
    }

    #[sim_test(config = "test_config()")]
    async fn test_backpressure() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        ProtocolConfig::enable_small_checkpoint_tx_limits_in_tests();
        let test_cluster = build_backpressure_test_cluster(10000).await;
        test_simulated_load(test_cluster, 60).await;
    }

    fn handle_bool_failpoint(
        eligible_nodes: &HashSet<sui_simulator::task::NodeId>, // only given eligible nodes may fail
        probability: f64,
    ) -> bool {
        if !eligible_nodes.contains(&sui_simulator::current_simnode_id()) {
            return false; // don't fail ineligible nodes
        }
        let mut rng = thread_rng();
        if rng.gen_range(0.0..1.0) < probability {
            true
        } else {
            false
        }
    }

    fn fork_test_node_to_authority_map(
        test_cluster: &TestCluster,
    ) -> std::collections::HashMap<sui_simulator::task::NodeId, AuthorityName> {
        test_cluster
            .swarm
            .validator_nodes()
            .filter_map(|validator| {
                validator.get_node_handle().map(|handle| {
                    let node_id = handle.with(|node| node.get_sim_node_id());
                    (node_id, validator.name())
                })
            })
            .collect()
    }

    // Intercept fork fatal!s for forked validators, shutting the node down (so it can restart into
    // recovery) instead of aborting the sim.
    fn register_fork_kill_failpoints(
        forked_validators: Arc<Mutex<HashSet<AuthorityName>>>,
        checkpoint_overrides: Arc<Mutex<BTreeMap<u64, String>>>,
        resolve_authority: impl Fn(sui_simulator::task::NodeId) -> Option<AuthorityName>
        + Clone
        + Send
        + Sync
        + 'static,
    ) {
        register_fail_point_arg("kill_checkpoint_fork_node", {
            let forked_validators = forked_validators.clone();
            let checkpoint_overrides = checkpoint_overrides.clone();
            let resolve_authority = resolve_authority.clone();
            move || {
                let current = resolve_authority(sui_simulator::current_simnode_id())?;
                if forked_validators.lock().unwrap().contains(&current) {
                    Some(checkpoint_overrides.clone())
                } else {
                    None
                }
            }
        });
        register_fail_point_if("kill_transaction_fork_node", {
            let forked_validators = forked_validators.clone();
            let resolve_authority = resolve_authority.clone();
            move || {
                resolve_authority(sui_simulator::current_simnode_id())
                    .is_some_and(|current| forked_validators.lock().unwrap().contains(&current))
            }
        });
        // Split-brain bookkeeping: record the canonical (non-forked) digest into checkpoint_overrides.
        register_fail_point_arg("kill_split_brain_node", {
            let checkpoint_overrides = checkpoint_overrides.clone();
            let forked_validators = forked_validators.clone();
            move || Some((checkpoint_overrides.clone(), forked_validators.clone()))
        });
        // check_for_split_brain's debug_fatal! logs-and-continues in release; make the sim match that
        // (instead of panicking) so validators ride through split brain.
        register_debug_fatal_handler!(
            "Split brain detected in checkpoint signature aggregation",
            || {}
        );
    }

    fn clear_fork_kill_failpoints() {
        clear_fail_point("kill_checkpoint_fork_node");
        clear_fail_point("kill_transaction_fork_node");
        clear_fail_point("kill_split_brain_node");
    }

    async fn build_test_cluster(
        default_num_validators: usize,
        default_epoch_duration_ms: u64,
        default_num_of_unpruned_validators: usize,
    ) -> Arc<TestCluster> {
        assert!(
            default_num_of_unpruned_validators <= default_num_validators,
            "Provided number of unpruned validators is greater than the total number of validators"
        );
        init_test_cluster_builder(default_num_validators, default_epoch_duration_ms)
            .with_authority_overload_config(AuthorityOverloadConfig {
                // Disable system overload checks for the test - during tests with crashes,
                // it is possible for overload protection to trigger due to validators
                // having queued certs which are missing dependencies.
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .with_num_unpruned_validators(default_num_of_unpruned_validators)
            .build()
            .await
            .into()
    }

    // Checkpoint and randomness round timing stay at production values to keep coverage of
    // checkpoint building and randomness throughput under load.
    const BENCHMARK_SPEED_OVERRIDES: TestSpeedOverrides = TestSpeedOverrides {
        random_beacon_min_round_interval_ms: None,
        min_checkpoint_interval_ms: None,
        ..DEFAULT_TEST_SPEED_OVERRIDES
    };

    fn init_test_cluster_builder(
        default_num_validators: usize,
        default_epoch_duration_ms: u64,
    ) -> TestClusterBuilder {
        ProtocolConfig::enable_small_checkpoint_tx_limits_in_tests();
        init_test_cluster_builder_without_small_checkpoints(
            default_num_validators,
            default_epoch_duration_ms,
        )
    }

    fn init_test_cluster_builder_without_small_checkpoints(
        default_num_validators: usize,
        default_epoch_duration_ms: u64,
    ) -> TestClusterBuilder {
        let mut builder = TestClusterBuilder::new()
            .with_num_validators(get_var(
                "SIM_STRESS_TEST_NUM_VALIDATORS",
                default_num_validators,
            ))
            .disable_fullnode_pruning()
            .with_synthetic_execution_time_injection()
            .with_test_speed_overrides(BENCHMARK_SPEED_OVERRIDES);
        // The standard setup includes an observer fullnode subscribed to the first
        // validator, so that every scenario also exercises consensus block streaming.
        if get_var("SIM_STRESS_TEST_OBSERVER", 1u8) != 0 {
            builder = builder.with_observer_fullnode();
        }
        if std::env::var("CHECKPOINTS_PER_EPOCH").is_ok() {
            eprintln!("CHECKPOINTS_PER_EPOCH env var is deprecated, use EPOCH_DURATION_MS");
        }
        let epoch_duration_ms = get_var("EPOCH_DURATION_MS", default_epoch_duration_ms);
        if epoch_duration_ms > 0 {
            builder = builder.with_epoch_duration_ms(epoch_duration_ms);
        }
        builder
    }

    #[derive(Debug)]
    struct SimulatedLoadConfig {
        remote_env: bool,
        num_transfer_accounts: u64,
        shared_counter_weight: u32,
        large_transaction_weight: u32,
        large_transaction_size_bytes: u64,
        slow_weight: u32,
        transfer_object_weight: u32,
        delegation_weight: u32,
        batch_payment_weight: u32,
        shared_deletion_weight: u32,
        shared_counter_hotness_factor: u32,
        randomness_weight: u32,
        randomized_transaction_weight: u32,
        randomized_transaction_concurrency: u64,
        num_shared_counters: Option<u64>,
        use_shared_counter_max_tip: bool,
        shared_counter_max_tip: u64,
        shared_counter_gas_price_multiplier: f64,
        expected_failure_weight: u32,
        expected_failure_config: ExpectedFailurePayloadCfg,
        conflicting_transfer_weight: u32,
        num_contested_objects: u64,
        composite_weight: u32,
        composite_config: Option<CompositeWorkloadConfig>,
        gas_double_spend_weight: u32,
        gas_double_spend_copies: usize,
        gas_double_spend_submission: GasDoubleSpendSubmission,
    }

    impl Default for SimulatedLoadConfig {
        fn default() -> Self {
            Self {
                remote_env: true,
                // The enabled workloads run at weight 2 so that gas_double_spend (weight 1)
                // gets ~5% of the traffic; integer weights can't express 5% otherwise.
                shared_counter_weight: 2,
                large_transaction_weight: 0,
                large_transaction_size_bytes: 100_000,
                slow_weight: 2,
                transfer_object_weight: 2,
                num_transfer_accounts: 2,
                delegation_weight: 2,
                batch_payment_weight: 2,
                shared_deletion_weight: 2,
                shared_counter_hotness_factor: 50,
                randomness_weight: 2,
                randomized_transaction_weight: 2,
                randomized_transaction_concurrency: 4,
                num_shared_counters: Some(1),
                use_shared_counter_max_tip: false,
                shared_counter_max_tip: 0,
                shared_counter_gas_price_multiplier: 1.0,
                expected_failure_weight: 0,
                expected_failure_config: ExpectedFailurePayloadCfg {
                    failure_type: ExpectedFailureType::try_from(0).unwrap(),
                },
                conflicting_transfer_weight: 0,
                num_contested_objects: 2,
                composite_weight: 2,
                composite_config: Some(CompositeWorkloadConfig::balanced()),
                // Weight 1 out of a total of 19 across the default workloads, i.e. ~5% of
                // transactions race duplicate copies over the same gas object.
                gas_double_spend_weight: 1,
                gas_double_spend_copies: 2,
                gas_double_spend_submission: GasDoubleSpendSubmission::default(),
            }
        }
    }

    impl SimulatedLoadConfig {
        fn composite_only(
            config: sui_benchmark::workloads::composite::CompositeWorkloadConfig,
        ) -> Self {
            Self {
                composite_weight: 1,
                composite_config: Some(config),
                shared_counter_weight: 0,
                randomness_weight: 0,
                transfer_object_weight: 0,
                delegation_weight: 0,
                batch_payment_weight: 0,
                shared_deletion_weight: 0,
                slow_weight: 0,
                gas_double_spend_weight: 0,
                // Pinned so the composite/randomized mix stays 1:1 regardless of the
                // default weights above.
                randomized_transaction_weight: 1,
                ..Default::default()
            }
        }
    }

    /// Waits until the observer fullnode (if the cluster has one) has finalized at least
    /// the highest checkpoint the rpc fullnode has executed. The rpc fullnode catches up
    /// via checkpoint sync, while the observer finalizes checkpoints locally from streamed
    /// consensus blocks, so reaching the same sequence number proves block streaming kept
    /// the observer up to date with the rest of the network.
    async fn wait_for_observer_catch_up(test_cluster: &TestCluster, catch_up_timeout: Duration) {
        let Some(observer_node) = test_cluster.observer_node() else {
            return;
        };

        let target_checkpoint = test_cluster.fullnode_handle.sui_node.with(|node| {
            node.state()
                .get_checkpoint_store()
                .get_highest_executed_checkpoint_seq_number()
                .expect("checkpoint store read failed")
                .expect("fullnode should have executed checkpoints")
        });
        assert!(
            target_checkpoint > 0,
            "network should have produced checkpoints for the catch-up check to be meaningful"
        );

        info!(
            "Waiting for Observer node to catch up to checkpoint {} via block streaming",
            target_checkpoint
        );

        // Re-acquire the observer's node handle on every read and drop it right away:
        // holding a handle would keep a crashed instance's stores open and prevent the
        // simulator from restarting the node. The node may also be down mid-crash, in
        // which case the read yields None until the node is back up.
        let read_observer_checkpoint = || {
            observer_node.get_node_handle().and_then(|handle| {
                handle.with(|node| {
                    node.state()
                        .get_checkpoint_store()
                        .get_highest_executed_checkpoint_seq_number()
                        .expect("checkpoint store read failed")
                })
            })
        };
        let observer_checkpoint = tokio::time::timeout(catch_up_timeout, async {
            loop {
                if let Some(seq) = read_observer_checkpoint()
                    && seq >= target_checkpoint
                {
                    return seq;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "Observer node failed to catch up to checkpoint {} via block streaming within \
                 {:?}; highest finalized checkpoint was {:?}",
                target_checkpoint,
                catch_up_timeout,
                read_observer_checkpoint(),
            )
        });

        info!(
            "Observer node caught up to checkpoint {} (target {}) via block streaming",
            observer_checkpoint, target_checkpoint
        );
    }

    async fn test_simulated_load(test_cluster: Arc<TestCluster>, test_duration_secs: u64) {
        test_simulated_load_with_test_config(
            test_cluster,
            test_duration_secs,
            SimulatedLoadConfig::default(),
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            true, // enable_surfer
        )
        .await;
    }

    async fn test_simulated_load_with_test_config<F, Fut>(
        test_cluster: Arc<TestCluster>,
        test_duration_secs: u64,
        config: SimulatedLoadConfig,
        target_qps: Option<u64>,
        num_workers: Option<u64>,
        pre_load_setup: Option<F>,
        enable_surfer: bool,
    ) where
        F: FnOnce(Arc<TestCluster>) -> Fut + Send,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let sender = test_cluster.get_address_0();
        let keystore_path = test_cluster.swarm.dir().join(SUI_KEYSTORE_FILENAME);
        let genesis = test_cluster.swarm.config().genesis.clone();
        let primary_gas = test_cluster
            .wallet
            .get_one_gas_object_owned_by_address(sender)
            .await
            .unwrap()
            .unwrap();

        let ed25519_keypair =
            Arc::new(get_ed25519_keypair_from_keystore(keystore_path, &sender).unwrap());
        let primary_coin = (primary_gas, sender, ed25519_keypair.clone());

        let registry = prometheus::Registry::new();
        let metrics = BenchmarkProxyMetrics::new(&registry);

        // Create fullnode proxy for RPC reads
        let fullnode_proxy: Arc<dyn ValidatorProxy + Send + Sync> = Arc::new(
            FullNodeProxy::from_url(
                &test_cluster.fullnode_handle.rpc_url,
                &genesis.committee(),
                &metrics,
            )
            .await
            .unwrap(),
        );
        let fullnode_proxies = vec![fullnode_proxy.clone()];

        // Create execution proxy - either fullnode or validator aggregator
        let execution_proxy: Arc<dyn ValidatorProxy + Send + Sync> = if config.remote_env {
            fullnode_proxy.clone()
        } else {
            Arc::new(
                LocalValidatorAggregatorProxy::from_genesis(
                    &genesis,
                    &test_cluster.fullnode_handle.rpc_url,
                    &metrics,
                )
                .await,
            )
        };

        let bank = BenchmarkBank::new(
            execution_proxy.clone(),
            fullnode_proxies.clone(),
            primary_coin,
        );
        let system_state_observer = {
            let mut system_state_observer =
                SystemStateObserver::new_from_test_cluster(&test_cluster);
            if let Ok(_) = system_state_observer.state.changed().await {
                info!(
                    "Got the new state (reference gas price and/or protocol config) from system state object"
                );
            }
            Arc::new(system_state_observer)
        };

        // The default test parameters are somewhat conservative in order to keep the running time
        // of the test reasonable in CI.
        let target_qps = target_qps.unwrap_or(get_var("SIM_STRESS_TEST_QPS", 20));
        let num_workers = num_workers.unwrap_or(get_var("SIM_STRESS_TEST_WORKERS", 10));
        let in_flight_ratio = get_var("SIM_STRESS_TEST_IFR", 2);
        let batch_payment_size = get_var("SIM_BATCH_PAYMENT_SIZE", 15);

        // Run random payloads at 100% load
        let adversarial_cfg = AdversarialPayloadCfg::from_str("0-1.0").unwrap();
        let duration = Interval::from_str("unbounded").unwrap();

        // TODO: re-enable this when we figure out why it is causing connection errors and making
        // TODO: move adversarial cfg to TestSimulatedLoadConfig once enabled.
        // tests run for ever
        let adversarial_weight = 0;

        let shared_counter_max_tip = if config.use_shared_counter_max_tip {
            config.shared_counter_max_tip
        } else {
            0
        };
        let gas_request_chunk_size = 100;

        let weights = WorkloadWeights {
            shared_counter: config.shared_counter_weight,
            large_transaction: config.large_transaction_weight,
            transfer_object: config.transfer_object_weight,
            delegation: config.delegation_weight,
            batch_payment: config.batch_payment_weight,
            shared_deletion: config.shared_deletion_weight,
            randomness: config.randomness_weight,
            adversarial: adversarial_weight,
            expected_failure: config.expected_failure_weight,
            randomized_transaction: config.randomized_transaction_weight,
            slow: config.slow_weight,
            conflicting_transfer: config.conflicting_transfer_weight,
            composite: config.composite_weight,
            gas_double_spend: config.gas_double_spend_weight,
        };

        let workload_config = WorkloadConfig {
            group: 0,
            num_workers,
            num_transfer_accounts: config.num_transfer_accounts,
            weights,
            large_transaction_size_bytes: config.large_transaction_size_bytes,
            adversarial_cfg,
            expected_failure_cfg: config.expected_failure_config,
            batch_payment_size,
            shared_counter_hotness_factor: config.shared_counter_hotness_factor,
            num_shared_counters: config.num_shared_counters,
            shared_counter_max_tip,
            shared_counter_gas_price_multiplier: config.shared_counter_gas_price_multiplier,
            num_contested_objects: config.num_contested_objects,
            randomized_transaction_concurrency: config.randomized_transaction_concurrency,
            gas_double_spend_copies: config.gas_double_spend_copies,
            gas_double_spend_submission: config.gas_double_spend_submission,
            target_qps,
            in_flight_ratio,
            duration,
            composite_config: config.composite_config,
            deposit_target_addresses: vec![],
            deposit_seed_sui: 0,
        };

        let workloads_builders = WorkloadConfiguration::create_workload_builders(
            workload_config,
            system_state_observer.clone(),
        )
        .await
        .unwrap();

        // Duplicate/amplified validator submissions are only supported by the
        // LocalValidatorAggregatorProxy, which is used when remote_env is false.
        let submission_amplification_by_group = if config.remote_env {
            BTreeMap::new()
        } else {
            BTreeMap::from([(0, SubmissionAmplification::default_enabled())])
        };

        let workloads = WorkloadConfiguration::build(
            workloads_builders,
            bank,
            system_state_observer.clone(),
            gas_request_chunk_size,
            submission_amplification_by_group,
        )
        .await
        .unwrap();

        let test_duration_secs = get_var("SIM_STRESS_TEST_DURATION_SECS", test_duration_secs);
        let test_duration = if test_duration_secs == 0 {
            Duration::MAX
        } else {
            Duration::from_secs(test_duration_secs)
        };

        // Run any pre-load setup after gas creation but before load generation
        if let Some(setup_fn) = pre_load_setup {
            setup_fn(test_cluster.clone()).await;
        }

        let bench_task = tokio::spawn(async move {
            let driver = BenchDriver::new(5, false);

            // Use 0 for unbounded
            let interval = Interval::Time(test_duration);

            let show_progress = interval.is_unbounded();
            let (benchmark_stats, _) = driver
                .run(
                    vec![execution_proxy],
                    fullnode_proxies,
                    workloads,
                    system_state_observer,
                    &registry,
                    show_progress,
                    interval,
                )
                .await
                .unwrap();

            // TODO: make this stricter (== 0) when we have reliable error retrying on the client.
            tracing::info!("end of test {:?}", benchmark_stats);
            assert!(benchmark_stats.num_error_txes < 100);
        });

        if enable_surfer {
            let surfer_cluster = test_cluster.clone();
            let surfer_task = tokio::spawn(async move {
                // now do a sui-surfer test
                let mut test_packages_dir = benchmark_move_base_dir();
                test_packages_dir.extend(["..", "..", "crates", "sui-surfer", "tests"]);
                let test_package_paths: Vec<PathBuf> = std::fs::read_dir(test_packages_dir)
                    .unwrap()
                    .flat_map(|entry| {
                        let entry = entry.unwrap();
                        entry.metadata().unwrap().is_dir().then_some(entry.path())
                    })
                    .collect();
                info!("using sui_surfer test packages: {test_package_paths:?}");

                let surf_strategy = SurfStrategy::new(Duration::from_millis(400));
                let results = sui_surfer::run_with_test_cluster_and_strategy(
                    surf_strategy,
                    test_duration,
                    test_package_paths,
                    surfer_cluster,
                    1, // skip first account for use by bench_task
                )
                .await;
                info!("sui_surfer test complete with results: {results:?}");
                assert!(results.num_successful_transactions > 0);
                assert!(!results.unique_move_functions_called.is_empty());
            });

            let _ = futures::join!(bench_task, surfer_task);
        } else {
            info!("Surfer disabled, running only benchmark task");
            bench_task.await.unwrap();
        }

        // With load stopped, the observer (when present) must be able to reach the
        // network's latest checkpoint via block streaming, in any scenario.
        wait_for_observer_catch_up(&test_cluster, Duration::from_secs(120)).await;
    }

    // A checkpoint fork (vs the transaction fork below): one validator participates in consensus
    // live with fork injection on all execution paths, so its builder constructs a divergent
    // local checkpoint while the other three keep a quorum and certify the canonical one. After
    // the injection is cleared it restarts under RecoverOncePerVersion as a corrected binary,
    // clears its fork state, and rejoins.
    #[sim_test(config = "test_config()")]
    async fn test_auto_fork_recovery_checkpoint_fork() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        let test_cluster = build_test_cluster(4, 10_000, 4).await;

        let effects_overrides: Arc<Mutex<BTreeMap<String, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let checkpoint_overrides: Arc<Mutex<BTreeMap<u64, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let forked_validators: Arc<Mutex<HashSet<AuthorityName>>> =
            Arc::new(Mutex::new(HashSet::new()));

        let node_to_authority_map = fork_test_node_to_authority_map(&test_cluster);

        // Fork exactly one validator so the other three keep a quorum.
        let target = test_cluster.swarm.validator_nodes().next().unwrap().name();

        let mut load_config = SimulatedLoadConfig::default();
        load_config.composite_weight = 0;

        test_simulated_load_with_test_config(
            test_cluster.clone(),
            6,
            load_config,
            None,
            None,
            Some({
                let forked_validators = forked_validators.clone();
                let checkpoint_overrides = checkpoint_overrides.clone();
                let effects_overrides = effects_overrides.clone();
                let node_to_authority_map = node_to_authority_map.clone();
                move |_cluster: Arc<TestCluster>| async move {
                    // Only the target validator forks, so the fork stays a minority.
                    register_fail_point_arg("simulate_fork_during_execution", {
                        let forked_validators = forked_validators.clone();
                        let effects_overrides = effects_overrides.clone();
                        let node_to_authority_map = node_to_authority_map.clone();
                        move || {
                            let current =
                                node_to_authority_map.get(&sui_simulator::current_simnode_id())?;
                            if *current == target {
                                Some((
                                    forked_validators.clone(),
                                    /* full_halt: */ false,
                                    effects_overrides.clone(),
                                    1.0f32,
                                    /* executor_path_only: */ false,
                                ))
                            } else {
                                None
                            }
                        }
                    });

                    register_fork_kill_failpoints(
                        forked_validators.clone(),
                        checkpoint_overrides.clone(),
                        {
                            let node_to_authority_map = node_to_authority_map.clone();
                            move |id| node_to_authority_map.get(&id).copied()
                        },
                    );
                }
            }),
            false,
        )
        .await;

        // Exactly one validator forked and detected a checkpoint fork.
        assert_eq!(forked_validators.lock().unwrap().len(), 1);
        assert!(
            !checkpoint_overrides.lock().unwrap().is_empty(),
            "expected the forked validator to detect a checkpoint fork"
        );

        // Corrected binary: stop injecting forks and report a new binary version, since recovery
        // refuses to clear a fork under the version that produced it.
        clear_fail_point("simulate_fork_during_execution");
        register_fail_point_arg("override_binary_version", || {
            Some(std::sync::Arc::new(std::sync::Mutex::new(
                "corrected-binary".to_string(),
            )))
        });

        // Restart the forked validator under RecoverOncePerVersion (no overrides).
        for validator in test_cluster.swarm.validator_nodes() {
            if forked_validators
                .lock()
                .unwrap()
                .contains(&validator.name())
            {
                validator.stop();
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                {
                    let mut cfg = validator.config();
                    cfg.fork_recovery = Some(ForkRecoveryConfig {
                        transaction_overrides: Default::default(),
                        checkpoint_overrides: Default::default(),
                        fork_crash_behavior: ForkCrashBehavior::RecoverOncePerVersion,
                    });
                }
                validator.start().await.unwrap();
            }
        }

        tokio::time::sleep(std::time::Duration::from_secs(3)).await;

        clear_fork_kill_failpoints();
        clear_fail_point("override_binary_version");

        let target_name = *forked_validators
            .lock()
            .unwrap()
            .iter()
            .next()
            .expect("a validator forked");

        // The forked validator auto-recovered: fork markers cleared.
        test_cluster
            .swarm
            .validator_nodes()
            .find(|validator| validator.name() == target_name)
            .unwrap()
            .get_node_handle()
            .expect("forked validator should be running after auto-recovery")
            .with(|node| {
                let state = node.state();
                let cp = state.get_checkpoint_store();
                assert!(
                    cp.get_checkpoint_fork_detected().unwrap().is_none(),
                    "checkpoint fork marker should be cleared after auto-recovery"
                );
                assert!(
                    cp.get_transaction_fork_detected().unwrap().is_none(),
                    "transaction fork marker should be cleared after auto-recovery"
                );
            });

        // Liveness: every node, including the recovered validator, advances an epoch, proving it
        // rejoined (a fullnode-only wait could be satisfied by the other three).
        test_cluster.wait_for_next_epoch_all_nodes().await;
    }

    // A quorum-breaking fork: no checkpoint digest reaches quorum, so nothing certifies (split
    // brain). check_for_split_brain only logs in release (debug_fatal!), so recovery is manual:
    // restart with checkpoint_overrides naming the canonical digest. Reconvergence works because the
    // forked effects were never durably committed (the writeback dirty set is flushed only by the
    // checkpoint executor, on certified checkpoints), so the restart discards them and re-execution
    // is canonical; checkpoint_overrides clears the only durable forked state, locally_computed.
    #[sim_test(config = "test_config()")]
    async fn test_split_brain_recovery_via_checkpoint_overrides() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        let test_cluster = build_test_cluster(4, 10_000, 4).await;

        let effects_overrides: Arc<Mutex<BTreeMap<String, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let checkpoint_overrides: Arc<Mutex<BTreeMap<u64, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let forked_validators: Arc<Mutex<HashSet<AuthorityName>>> =
            Arc::new(Mutex::new(HashSet::new()));

        let node_to_authority_map = fork_test_node_to_authority_map(&test_cluster);

        let mut load_config = SimulatedLoadConfig::default();
        load_config.composite_weight = 0;

        // Split brain kills liveness, so the load never returns; run it in the background just to
        // drive traffic until the fork fires, then abort it.
        let load_task = tokio::spawn({
            let test_cluster = test_cluster.clone();
            let forked_validators = forked_validators.clone();
            let checkpoint_overrides = checkpoint_overrides.clone();
            let effects_overrides = effects_overrides.clone();
            let node_to_authority_map = node_to_authority_map.clone();
            async move {
                test_simulated_load_with_test_config(
                    test_cluster,
                    60,
                    load_config,
                    None,
                    None,
                    Some({
                        let forked_validators = forked_validators.clone();
                        let checkpoint_overrides = checkpoint_overrides.clone();
                        let effects_overrides = effects_overrides.clone();
                        let node_to_authority_map = node_to_authority_map.clone();
                        move |_cluster: Arc<TestCluster>| async move {
                            register_fail_point_arg("simulate_fork_during_execution", {
                                let forked_validators = forked_validators.clone();
                                let effects_overrides = effects_overrides.clone();
                                move || {
                                    Some((
                                        forked_validators.clone(),
                                        /* full_halt: */ true,
                                        effects_overrides.clone(),
                                        0.1f32,
                                        /* executor_path_only: */ false,
                                    ))
                                }
                            });
                            register_fork_kill_failpoints(
                                forked_validators.clone(),
                                checkpoint_overrides.clone(),
                                {
                                    let node_to_authority_map = node_to_authority_map.clone();
                                    move |id| node_to_authority_map.get(&id).copied()
                                },
                            );
                        }
                    }),
                    false,
                )
                .await;
            }
        });

        // Wait until split brain is detected (kill_split_brain recorded the canonical digest).
        let mut detected = false;
        for _ in 0..120 {
            if forked_validators.lock().unwrap().len() > 1
                && !checkpoint_overrides.lock().unwrap().is_empty()
            {
                detected = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        load_task.abort();
        assert!(
            detected,
            "expected a quorum-breaking fork with split brain detected"
        );

        // Corrected binary: stop injecting forks and clear the kill failpoints so they can't
        // interrupt reconvergence.
        clear_fail_point("simulate_fork_during_execution");
        clear_fork_kill_failpoints();

        // Operator recovery: stop all (discards the in-memory forked effects), then restart with
        // checkpoint_overrides naming the canonical digest. Forked validators clear locally_computed
        // and re-execute canonically, so quorum re-forms.
        let overrides = checkpoint_overrides.lock().unwrap().clone();
        for validator in test_cluster.swarm.validator_nodes() {
            validator.stop();
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        for validator in test_cluster.swarm.validator_nodes() {
            {
                let mut cfg = validator.config();
                cfg.fork_recovery = Some(ForkRecoveryConfig {
                    transaction_overrides: Default::default(),
                    checkpoint_overrides: overrides.clone(),
                    fork_crash_behavior: ForkCrashBehavior::AwaitForkRecovery,
                });
            }
            validator
                .start()
                .await
                .expect("validator should restart under operator checkpoint_overrides recovery");
        }

        // Liveness: every node, including both recovered validators, advances an epoch — i.e. quorum
        // re-formed and the forked validators rejoined.
        test_cluster.wait_for_next_epoch_all_nodes().await;
    }

    // A transaction fork (vs the checkpoint fork above): a fallen-behind validator
    // re-executes a certified checkpoint's transactions via the checkpoint executor (where
    // expected_effects_digest is set) and diverges, tripping the per-transaction fork check. The
    // executor_path_only injection flag forks only on that path, guaranteeing a transaction fork; it
    // then recovers under RecoverOncePerVersion.
    #[sim_test(config = "test_config()")]
    async fn test_auto_fork_recovery_transaction_fork() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        let test_cluster = build_test_cluster(4, 10_000, 4).await;

        let effects_overrides: Arc<Mutex<BTreeMap<String, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let checkpoint_overrides: Arc<Mutex<BTreeMap<u64, String>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let forked_validators: Arc<Mutex<HashSet<AuthorityName>>> =
            Arc::new(Mutex::new(HashSet::new()));

        let target = test_cluster.swarm.validator_nodes().next().unwrap().name();

        // Stop the target so it falls behind the tip.
        test_cluster
            .swarm
            .validator_nodes()
            .find(|validator| validator.name() == target)
            .unwrap()
            .stop();

        // The fork injection skips system transactions, so the target's catch-up must
        // re-execute a user transaction it has never executed. Land one to checkpoint
        // finality: submitted after the stop, the target cannot have executed it. Retrying
        // the same signed transaction on transient failures cannot equivocate the gas object.
        let tx_data = test_cluster
            .test_transaction_builder()
            .await
            .transfer_sui(Some(1), test_cluster.get_address_1())
            .build();
        let tx = test_cluster.sign_transaction(&tx_data).await;
        while test_cluster
            .wallet
            .execute_transaction_may_fail(tx.clone())
            .await
            .is_err()
        {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }

        // Wait for the epoch holding the transfer to close: a closed epoch can only be
        // replayed through the checkpoint executor (peers tear down its consensus at
        // reconfig), so the target's catch-up must re-execute the transfer there — and fork.
        let finality_epoch = test_cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.state().epoch_store_for_testing().epoch());
        test_cluster.wait_for_epoch(Some(finality_epoch + 1)).await;

        // Arm the injection and kill hooks BEFORE restarting the target: its catch-up
        // re-execution can complete inside start()'s internal awaits, so arming afterwards
        // races the executor and loses on some schedules (the fork window closes forever once
        // catch-up finishes — and a fork tripped before the kill hooks are armed would
        // fatal!-abort the sim). The target's new sim node id is unknowable until start()
        // returns, so match by exclusion instead: while the target is down, snapshot the sim
        // ids of every running node — any id outside that set executing transactions must be
        // the restarted target (nothing else starts during this test).
        let known_other_ids: std::collections::HashSet<sui_simulator::task::NodeId> = test_cluster
            .swarm
            .all_nodes()
            .filter_map(|node| {
                node.get_node_handle()
                    .map(|handle| handle.with(|n| n.get_sim_node_id()))
            })
            .collect();
        let node_to_authority_map = fork_test_node_to_authority_map(&test_cluster);

        // Fork the target only on the executor path, so its catch-up re-execution trips the tx check.
        register_fail_point_arg("simulate_fork_during_execution", {
            let forked_validators = forked_validators.clone();
            let effects_overrides = effects_overrides.clone();
            let known_other_ids = known_other_ids.clone();
            move || {
                if known_other_ids.contains(&sui_simulator::current_simnode_id()) {
                    None
                } else {
                    Some((
                        forked_validators.clone(),
                        /* full_halt: */ false,
                        effects_overrides.clone(),
                        1.0f32,
                        /* executor_path_only: */ true,
                    ))
                }
            }
        });
        register_fork_kill_failpoints(forked_validators.clone(), checkpoint_overrides.clone(), {
            let node_to_authority_map = node_to_authority_map.clone();
            let known_other_ids = known_other_ids.clone();
            move |id| {
                node_to_authority_map
                    .get(&id)
                    .copied()
                    .or_else(|| (!known_other_ids.contains(&id)).then_some(target))
            }
        });

        test_cluster
            .swarm
            .validator_nodes()
            .find(|validator| validator.name() == target)
            .unwrap()
            .start()
            .await
            .unwrap();

        // Wait until the target forks (after which kill_transaction_fork_node shuts it down).
        let mut forked = false;
        for _ in 0..60 {
            if forked_validators.lock().unwrap().contains(&target) {
                forked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        assert!(
            forked,
            "target should transaction-fork while catching up on the executor path"
        );

        // Corrected binary: stop injecting forks.
        clear_fail_point("simulate_fork_during_execution");

        // Confirm it was a transaction fork: checkpoint_overrides (set only by the checkpoint/split-
        // brain failpoints) is empty even though the target forked.
        assert!(
            checkpoint_overrides.lock().unwrap().is_empty(),
            "expected a transaction fork (no checkpoint fork should have been recorded)"
        );

        // Recover under RecoverOncePerVersion with a new binary version (recovery refuses to
        // clear a fork under the version that produced it): clears the tx fork marker and
        // re-executes canonically.
        register_fail_point_arg("override_binary_version", || {
            Some(std::sync::Arc::new(std::sync::Mutex::new(
                "corrected-binary".to_string(),
            )))
        });
        {
            let target_node = test_cluster
                .swarm
                .validator_nodes()
                .find(|validator| validator.name() == target)
                .unwrap();
            target_node.stop();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            {
                let mut cfg = target_node.config();
                cfg.fork_recovery = Some(ForkRecoveryConfig {
                    transaction_overrides: Default::default(),
                    checkpoint_overrides: Default::default(),
                    fork_crash_behavior: ForkCrashBehavior::RecoverOncePerVersion,
                });
            }
            target_node.start().await.unwrap();
        }

        clear_fork_kill_failpoints();
        clear_fail_point("override_binary_version");

        // The recovered validator cleared its transaction fork marker.
        test_cluster
            .swarm
            .validator_nodes()
            .find(|validator| validator.name() == target)
            .unwrap()
            .get_node_handle()
            .expect("target should be running after recovery")
            .with(|node| {
                let state = node.state();
                let cp = state.get_checkpoint_store();
                assert!(
                    cp.get_transaction_fork_detected().unwrap().is_none(),
                    "transaction fork marker should be cleared after recovery"
                );
            });

        // Liveness: every node, including the recovered validator, advances an epoch.
        test_cluster.wait_for_next_epoch_all_nodes().await;
    }

    /// Scans every executed checkpoint on the test cluster's fullnode, finds
    /// accumulator settlement transactions (ProgrammableSystemTransactions that
    /// take the accumulator root as a shared input), and returns the total
    /// number of objects deleted across their effects. A settlement transaction
    /// only deletes an object when an accumulator it updates reaches zero, so
    /// any non-zero count is direct evidence that accumulators were deleted.
    fn count_settlement_deletions(test_cluster: &Arc<TestCluster>) -> usize {
        test_cluster.fullnode_handle.sui_node.with(|node| {
            let state = node.state();
            let checkpoint_store = state.get_checkpoint_store();
            let highest = checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .expect("checkpoint store read failed")
                .expect("no executed checkpoints");

            let mut deletions = 0usize;
            for seq in 0..=highest {
                let Some(contents) = checkpoint_store
                    .get_full_checkpoint_contents_by_sequence_number(seq)
                    .expect("checkpoint contents read failed")
                else {
                    continue;
                };
                for exec_data in contents.iter() {
                    let kind = exec_data.transaction.transaction_data().kind();
                    if !is_accumulator_settlement_tx(kind) {
                        continue;
                    }
                    deletions += exec_data.effects.deleted().len();
                }
            }
            deletions
        })
    }

    fn is_accumulator_settlement_tx(kind: &TransactionKind) -> bool {
        matches!(kind, TransactionKind::ProgrammableSystemTransaction(_))
            && kind
                .shared_input_objects()
                .any(|obj| obj.id == SUI_ACCUMULATOR_ROOT_OBJECT_ID)
    }

    #[sim_test(config = "test_config()")]
    async fn test_composite_workload() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        // Gasless txs in the workload send SUI, which no chain allows by default.
        let _gasless_guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_gasless_allowed_token_types_for_testing(vec![(
                "0x2::sui::SUI".to_string(),
                0,
            )]);
            config
        });

        // Validators sometimes admit a transaction outside its timestamp window, as a validator
        // with a clock that is ahead or behind would, so that voting sees transactions before
        // their min_timestamp. The pool still rejects a transaction past its expiry deadline.
        register_fail_point_if("skip-timestamp-expiration-check-at-submission", || {
            thread_rng().gen_bool(0.2)
        });

        let test_cluster = build_test_cluster(4, 10000, 1).await;

        let protocol_config = sui_protocol_config::ProtocolConfig::get_for_version(
            sui_protocol_config::ProtocolVersion::max(),
            test_cluster.get_chain_identifier().chain(),
        );
        let address_balance_enabled = protocol_config.enable_address_balance_gas_payments();
        let address_aliases_enabled = protocol_config.address_aliases();
        let auth_events_enabled = protocol_config.enable_authenticated_event_streams();
        let allowances_enabled = protocol_config.enable_allowances();
        let allowed_proposers_enabled = protocol_config.allowed_proposers();

        let metrics = Arc::new(Mutex::new(
            sui_benchmark::workloads::composite::CompositionMetrics::new(),
        ));

        use sui_benchmark::workloads::composite::*;
        // When address balance is disabled, increase conflicting transaction probability
        // to compensate for fewer permanent failures from filtered-out operations.
        let conflicting_transaction_probability = if address_balance_enabled { 0.1 } else { 0.3 };
        let composite_config = CompositeWorkloadConfig {
            num_shared_counters: 2,
            shared_counter_hotness: 0.95,
            address_balance_amount: 1000,
            address_balance_gas_probability: 0.2,
            conflicting_transaction_probability,
            // A payload removes its alias after 3 successful alias txs. Batches of 6 txs leave
            // each payload only about 8 batches, so alias txs must be frequent.
            alias_tx_probability: if address_aliases_enabled { 0.5 } else { 0.0 },
            // The party lifecycle has the longest path to its version collisions, so it starts
            // more often than the others.
            party_object_probability: 0.8,
            shared_deletion_probability: 0.3,
            receive_probability: 0.3,
            upgrade_probability: 0.3,
            owned_object_probability: 0.3,
            gasless_probability: 0.2,
            sponsored_probability: 0.15,
            deny_probability: 0.2,
            multisig_probability: 0.2,
            allowed_proposers_probability: 0.2,
            timestamp_expiration_probability: 0.3,
            metrics: Some(metrics.clone()),
            ..Default::default()
        }
        .with_probability(SharedCounterIncrement::NAME, 0.35)
        .with_probability(SharedCounterRead::NAME, 0.1)
        .with_probability(RandomnessRead::NAME, 0.1)
        .with_probability(AddressBalanceDeposit::NAME, 0.1)
        .with_probability(AddressBalanceWithdraw::NAME, 0.1)
        .with_probability(ObjectBalanceDeposit::NAME, 0.1)
        .with_probability(ObjectBalanceWithdraw::NAME, 0.1)
        .with_probability(TestCoinMint::NAME, 0.1)
        .with_probability(TestCoinAddressDeposit::NAME, 0.1)
        .with_probability(TestCoinAddressWithdraw::NAME, 0.05)
        .with_probability(TestCoinObjectWithdraw::NAME, 0.05)
        .with_probability(AddressBalanceOverdraw::NAME, 0.3)
        .with_probability(AccumulatorBalanceRead::NAME, 0.3)
        .with_probability(AuthenticatedEventEmit::NAME, 0.1)
        .with_probability(CoinReservationWithdraw::NAME, 0.1)
        .with_probability(AllowanceWithdraw::NAME, 0.1)
        .with_probability(AllowanceSelfWithdraw::NAME, 0.1);

        let test_cluster_for_scan = test_cluster.clone();
        test_simulated_load_with_test_config(
            test_cluster,
            60,
            SimulatedLoadConfig::composite_only(composite_config),
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            false,
        )
        .await;

        let metrics = metrics.lock().unwrap();

        let metrics_sum = metrics.sum_all();

        info!("metrics: {:#?}", metrics.sum_all());

        // make sure the test did stuff. When address balance is disabled, fewer operation
        // types are available which may reduce throughput, so we use lower thresholds.
        assert!(metrics_sum.signed_and_sent_count > 500);
        if address_balance_enabled {
            assert!(metrics_sum.success_count > 200);
            assert!(metrics_sum.permanent_failure_count > 100);
            // insufficient_funds_count requires AddressBalanceOverdraw operations
            assert!(metrics_sum.insufficient_funds_count > 2);

            // Lifecycle ops share txs with sampled ops, so count every op set with a read.
            let accum_read_success_count: u64 = metrics
                .iter_stats()
                .filter(|(op_set, _)| op_set.contains(AccumulatorBalanceRead::NAME))
                .map(|(_, stats)| stats.success_count)
                .sum();
            info!("accumulator balance read metrics: success={accum_read_success_count}");
            assert!(
                accum_read_success_count > 0,
                "expected at least one accumulator balance read"
            );

            // Verify accumulators are actually being deleted by scanning all checkpoints
            // for settlement transactions with object deletions. A settlement transaction
            // only deletes an object when an accumulator it updates reaches zero and is
            // removed. This is a direct, on-chain signal of the coin-reservation round-trip
            // draining an account's accumulator, rather than relying on the workload's
            // own success counters.
            let accumulator_deletions = count_settlement_deletions(&test_cluster_for_scan);
            info!(
                "settlement transaction accumulator deletions: {}",
                accumulator_deletions
            );
            assert!(
                accumulator_deletions > 0,
                "expected at least one accumulator to be deleted by a settlement transaction"
            );
        } else {
            assert!(metrics_sum.success_count > 150);
            assert!(metrics_sum.permanent_failure_count > 50);
        }
        // Congestion-induced cancellations vary seed-to-seed in a narrow band that
        // can dip just below 100 (observed ~98-121 over a 200-seed sweep), making a
        // `> 100` bar flake ~3% of the time. A `> 50` bar still asserts that
        // shared-object congestion control actually kicked in, with comfortable
        // margin below the observed floor.
        assert!(
            metrics_sum.cancellation_count > 50,
            "cancellation_count too low: {}",
            metrics_sum.cancellation_count
        );

        if allowed_proposers_enabled {
            let mut restricted_successes = 0u64;
            for (op_set, stats) in metrics.iter_stats() {
                if op_set.contains(ALLOWED_PROPOSERS_TX) {
                    restricted_successes += stats.success_count;
                }
            }
            info!(
                "proposer-restricted transaction successes: {}",
                restricted_successes
            );
            assert!(
                restricted_successes > 0,
                "expected at least one proposer-restricted transaction to commit"
            );
        }

        if address_aliases_enabled {
            let alias_add_stats = metrics
                .get_stats(&OperationSet::new().with(ALIAS_ADD))
                .expect("expected alias add stats");
            let alias_remove_stats = metrics
                .get_stats(&OperationSet::new().with(ALIAS_REMOVE))
                .expect("expected alias remove stats");
            info!(
                "alias metrics: add_success={}, remove_success={}",
                alias_add_stats.success_count, alias_remove_stats.success_count
            );
            assert!(
                alias_add_stats.success_count > 0,
                "expected at least one alias add"
            );
            assert!(
                alias_remove_stats.success_count > 0,
                "expected at least one alias remove"
            );
        }

        if auth_events_enabled {
            let auth_event_success_count: u64 = metrics
                .iter_stats()
                .filter(|(op_set, _)| op_set.contains(AuthenticatedEventEmit::NAME))
                .map(|(_, stats)| stats.success_count)
                .sum();
            info!(
                "authenticated event success count: {}",
                auth_event_success_count
            );
            assert!(
                auth_event_success_count > 0,
                "expected at least one authenticated event emit"
            );
        }

        // Each group needs at least one success among its ops. Every seed starts lifecycles,
        // but some seeds do not reach their later steps in time, so reachability assertions
        // cover those steps instead.
        let groups: &[&[&str]] = &[
            &[PARTY_CREATE],
            &[SHARED_DELETE_CREATE],
            &[RECEIVE_CREATE_PARENT],
            &[OWNED_CREATE],
            &[GASLESS_TRANSFER],
            &[SPONSORED_TX],
            &[MULTISIG_TX],
        ];
        let success_counts: Vec<u64> = groups
            .iter()
            .map(|names| {
                let success_count = metrics
                    .iter_stats()
                    .filter(|(op_set, _)| names.iter().any(|name| op_set.contains(name)))
                    .map(|(_, stats)| stats.success_count)
                    .sum();
                info!("{names:?} success count: {success_count}");
                success_count
            })
            .collect();
        for (names, success_count) in groups.iter().zip(success_counts) {
            assert!(success_count > 0, "expected at least one {names:?} success");
        }

        if allowances_enabled {
            let sum_containing = |name: &str, counter: fn(&OperationSetStats) -> u64| -> u64 {
                metrics
                    .iter_stats()
                    .filter(|(op_set, _)| op_set.contains(name))
                    .map(|(_, stats)| counter(stats))
                    .sum()
            };

            for name in [AllowanceWithdraw::NAME, AllowanceSelfWithdraw::NAME] {
                let success_count = sum_containing(name, |s| s.success_count);
                // The failure mix is seed-dependent: logged, not asserted.
                info!(
                    "{name} metrics: success={}, insufficient_funds={}, rejected={}",
                    success_count,
                    sum_containing(name, |s| s.insufficient_funds_count),
                    sum_containing(name, |s| s.permanent_failure_count),
                );
                assert!(success_count > 0, "expected at least one {name} success");
            }
        }
    }

    /// Regression test for a panic at transaction_rewriting.rs where a coin-reservation
    /// transaction executes before the settlement transaction that creates the accumulator
    /// object it depends on. Uses execution delays to create adversarial scheduling.
    #[sim_test(config = "test_config()")]
    async fn test_coin_reservation_checkpoint_replay() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        register_fail_point_async("transaction_execution_delay", move || async move {
            if thread_rng().gen_range(0..10u64) == 0 {
                let delay = thread_rng().gen_range(0..1000u64);
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        });

        let test_cluster = build_test_cluster(4, 10000, 1).await;

        use sui_benchmark::workloads::composite::*;
        let composite_config = CompositeWorkloadConfig {
            num_shared_counters: 2,
            shared_counter_hotness: 0.95,
            address_balance_amount: 1000,
            address_balance_gas_probability: 0.5,
            conflicting_transaction_probability: 0.1,
            ..Default::default()
        }
        .with_probability(SharedCounterIncrement::NAME, 0.1)
        .with_probability(AddressBalanceDeposit::NAME, 0.1)
        .with_probability(AddressBalanceWithdraw::NAME, 0.1)
        .with_probability(AddressBalanceOverdraw::NAME, 0.3)
        .with_probability(CoinReservationWithdraw::NAME, 0.3);

        test_simulated_load_with_test_config(
            test_cluster,
            60,
            SimulatedLoadConfig::composite_only(composite_config),
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            false,
        )
        .await;
    }

    #[sim_test(config = "test_config()")]
    async fn test_composite_workload_shared_randomness() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        let test_cluster = build_test_cluster(4, 10000, 1).await;

        let metrics = Arc::new(Mutex::new(
            sui_benchmark::workloads::composite::CompositionMetrics::new(),
        ));

        use sui_benchmark::workloads::composite::*;
        let composite_config = CompositeWorkloadConfig {
            num_shared_counters: 1,
            shared_counter_hotness: 1.0,
            address_balance_amount: 0,
            address_balance_gas_probability: 0.0,
            metrics: Some(metrics.clone()),
            ..Default::default()
        }
        .with_probability(SharedCounterIncrement::NAME, 0.5)
        .with_probability(RandomnessRead::NAME, 0.5);

        test_simulated_load_with_test_config(
            test_cluster,
            60,
            SimulatedLoadConfig::composite_only(composite_config),
            None,
            None,
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            false,
        )
        .await;

        let metrics = metrics.lock().unwrap();

        let mut shared_plus_randomness_txns = 0u64;
        let mut shared_plus_randomness_cancellations = 0u64;

        for (op_set, stats) in metrics.iter_stats() {
            let has_shared_mutation = op_set.contains(SharedCounterIncrement::NAME);
            let has_randomness = op_set.contains(RandomnessRead::NAME);

            if has_shared_mutation && has_randomness {
                shared_plus_randomness_txns +=
                    stats.success_count + stats.abort_count + stats.cancellation_count;
                shared_plus_randomness_cancellations += stats.cancellation_count;
            }
        }

        assert!(shared_plus_randomness_txns > 0);
        assert!(shared_plus_randomness_cancellations > 0);
    }

    #[sim_test(config = "test_config()")]
    async fn test_addr_bal_deposit_workload() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();
        // Use an epoch duration longer than the 60s workload so that the test
        // does not span an epoch change (in-flight txs at an epoch boundary
        // surface as `permanent_failure` due to a retry gap in the bench
        // driver's soft-bundle helper).
        let test_cluster = build_test_cluster(4, 120_000, 1).await;

        let protocol_config = sui_protocol_config::ProtocolConfig::get_for_version(
            sui_protocol_config::ProtocolVersion::max(),
            test_cluster.get_chain_identifier().chain(),
        );
        if !protocol_config.enable_address_balance_gas_payments() {
            info!("Address balance gas payments not enabled, skipping test");
            return;
        }

        let targets: Vec<SuiAddress> = (0..4)
            .map(|_| SuiAddress::random_for_testing_only())
            .collect();
        let metrics = Arc::new(Mutex::new(
            sui_benchmark::workloads::addr_bal_deposit::AddrBalDepositMetrics::default(),
        ));
        let config = sui_benchmark::workloads::addr_bal_deposit::AddrBalDepositConfig {
            target_addresses: targets.clone(),
            deposit_amount: 1000,
            seed_amount: 100_000 * sui_types::gas_coin::MIST_PER_SUI,
            metrics: Some(metrics.clone()),
        };

        let sender = test_cluster.get_address_0();
        let keystore_path = test_cluster.swarm.dir().join(SUI_KEYSTORE_FILENAME);
        let genesis = test_cluster.swarm.config().genesis.clone();
        let primary_gas = test_cluster
            .wallet
            .get_one_gas_object_owned_by_address(sender)
            .await
            .unwrap()
            .unwrap();
        let ed25519_keypair =
            Arc::new(get_ed25519_keypair_from_keystore(keystore_path, &sender).unwrap());
        let primary_coin = (primary_gas, sender, ed25519_keypair);

        let registry = prometheus::Registry::new();
        let proxy_metrics = BenchmarkProxyMetrics::new(&registry);
        let fullnode_proxy: Arc<dyn ValidatorProxy + Send + Sync> = Arc::new(
            FullNodeProxy::from_url(
                &test_cluster.fullnode_handle.rpc_url,
                &genesis.committee(),
                &proxy_metrics,
            )
            .await
            .unwrap(),
        );

        let bank = BenchmarkBank::new(
            fullnode_proxy.clone(),
            vec![fullnode_proxy.clone()],
            primary_coin,
        );
        let system_state_observer = {
            let mut observer = SystemStateObserver::new_from_test_cluster(&test_cluster);
            let _ = observer.state.changed().await;
            Arc::new(observer)
        };

        let target_qps = 20u64;
        let num_workers = 10u64;
        let in_flight_ratio = 2u64;

        let builder_info =
            sui_benchmark::workloads::addr_bal_deposit::AddrBalDepositWorkloadBuilder::build_info(
                config,
                target_qps,
                num_workers,
                in_flight_ratio,
                Interval::from_str("unbounded").unwrap(),
                0,
            )
            .expect("builder should be created");

        let workloads = WorkloadConfiguration::build(
            vec![Some(builder_info)],
            bank,
            system_state_observer.clone(),
            100,
            BTreeMap::new(),
        )
        .await
        .unwrap();

        let query_proxy = fullnode_proxy.clone();
        let test_duration = Duration::from_secs(60);
        let bench_task = tokio::spawn(async move {
            let driver = BenchDriver::new(5, false);
            let interval = Interval::Time(test_duration);
            let (benchmark_stats, _) = driver
                .run(
                    vec![fullnode_proxy],
                    vec![],
                    workloads,
                    system_state_observer,
                    &registry,
                    false,
                    interval,
                )
                .await
                .unwrap();
            tracing::info!("end of test {:?}", benchmark_stats);
            assert!(benchmark_stats.num_error_txes < 100);

            // Verify all target addresses received deposits.
            for (i, target) in targets.iter().enumerate() {
                let target_balance = query_proxy
                    .get_sui_address_balance(*target)
                    .await
                    .unwrap_or(0);
                tracing::info!("target address {i} balance: {target_balance} MIST",);
                assert!(
                    target_balance > 0,
                    "target address {i} should have received deposits, but balance is 0",
                );
            }
        });

        bench_task.await.unwrap();

        let m = metrics.lock().unwrap();
        info!(
            "addr_bal_deposit metrics: sent={}, success={}, abort={}, permanent_failure={}, retriable={}, unknown={}",
            m.sent,
            m.success,
            m.abort,
            m.permanent_failure,
            m.retriable_failure,
            m.unknown_rejection,
        );

        assert!(
            m.success > 100,
            "expected >100 successes, got {}",
            m.success
        );
        assert_eq!(m.abort, 0, "no transactions should abort");
        assert_eq!(m.permanent_failure, 0, "no permanent failures expected");
    }

    /// Test that Observer nodes can connect to validators and stream consensus
    #[sim_test(config = "test_config()")]
    async fn test_network_with_observer_node() {
        use sui_benchmark::workloads::composite::*;

        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        info!("Setting up 4-validator network with an observer fullnode");

        // Build a 4-node validator network with an observer fullnode subscribed to the
        // first validator's observer server.
        let test_cluster = init_test_cluster_builder(4, 40_000)
            .with_authority_overload_config(AuthorityOverloadConfig {
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .with_observer_fullnode()
            .build()
            .await;

        // Scope all node-handle access: holding a handle or state Arc across the test
        // would prevent the simulator from restarting the observer if it crashes.
        let (observer_node_id, observer_role) = test_cluster
            .observer_node()
            .expect("cluster should have an observer fullnode")
            .get_node_handle()
            .unwrap()
            .with(|n| {
                (
                    n.get_sim_node_id(),
                    n.state().epoch_store_for_testing().node_role(),
                )
            });

        info!(
            "Observer node started with node_id: {:?}, node_role: {:?}, runs_consensus: {}",
            observer_node_id,
            observer_role,
            observer_role.runs_consensus()
        );

        // Let the Observer node stabilize
        tokio::time::sleep(Duration::from_secs(5)).await;

        info!("Running object-funds workload to verify Observer node doesn't crash");

        let composite_metrics = Arc::new(Mutex::new(CompositionMetrics::new()));
        let composite_config = CompositeWorkloadConfig {
            num_shared_counters: 1,
            address_balance_amount: 1000,
            address_balance_gas_probability: 0.0,
            mixed_gas_payment_probability: 0.0,
            conflicting_transaction_probability: 0.0,
            alias_tx_probability: 0.0,
            metrics: Some(composite_metrics.clone()),
            ..Default::default()
        }
        .with_probability(ObjectBalanceDeposit::NAME, 0.1)
        .with_probability(ObjectBalanceWithdraw::NAME, 0.3)
        .with_probability(ObjectBalanceOverdraw::NAME, 1.0)
        .with_probability(AccumulatorBalanceRead::NAME, 0.2);

        let test_cluster = Arc::new(test_cluster);
        let mut simulated_load_config = SimulatedLoadConfig::composite_only(composite_config);
        simulated_load_config.randomized_transaction_weight = 0;
        test_simulated_load_with_test_config(
            test_cluster.clone(),
            20,
            simulated_load_config,
            Some(30),
            Some(10),
            None::<fn(Arc<TestCluster>) -> std::future::Ready<()>>,
            false,
        )
        .await;

        let metrics_sum = composite_metrics.lock().unwrap().sum_all();
        info!("observer object-funds workload metrics: {metrics_sum:#?}");
        assert!(
            metrics_sum.insufficient_funds_count > 0,
            "observer workload must exercise object-funds insufficient execution"
        );

        wait_for_observer_catch_up(&test_cluster, Duration::from_secs(60)).await;

        // The Observer must still be running with the Observer role after catching up.
        let final_node_role = test_cluster
            .observer_node()
            .expect("cluster should have an observer fullnode")
            .get_node_handle()
            .unwrap()
            .with(|n| n.state().epoch_store_for_testing().node_role());
        info!(
            "Observer node final check - node_role: {:?}, runs_consensus: {}",
            final_node_role,
            final_node_role.runs_consensus()
        );

        info!("Observer node test completed successfully - caught up via block streaming");
    }

    /// Finds the most recent protocol version that uses an older execution version
    /// than the max protocol version.
    fn find_previous_execution_version_protocol() -> Option<u64> {
        let max_ver = ProtocolVersion::max().as_u64();
        let max_config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
        let max_exec_ver = max_config.execution_version_as_option().unwrap_or(0);

        for v in (1..max_ver).rev() {
            let config = ProtocolConfig::get_for_version(ProtocolVersion::new(v), Chain::Unknown);
            let exec_ver = config.execution_version_as_option().unwrap_or(0);
            if exec_ver < max_exec_ver {
                return Some(v);
            }
        }
        None
    }

    /// Smoke test that runs simulated load (including the composite workload) at
    /// the most recent protocol version with an older execution version. Catches
    /// bugs where shared code changes behavior unconditionally but only the latest
    /// execution adapter compensates.
    #[sim_test(config = "test_config()")]
    async fn test_simulated_load_previous_execution_version() {
        sui_protocol_config::ProtocolConfig::poison_get_for_min_version();

        // The consensus handler requires this flag; it is enabled on all chains at the
        // latest protocol version, but not at the older version this test targets.
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_split_checkpoints_in_consensus_handler_for_testing(true);
            config.set_merge_randomness_into_checkpoint_for_testing(true);
            config.set_timestamp_based_epoch_close_for_testing(true);
            config
        });

        let target_version = find_previous_execution_version_protocol()
            .expect("no protocol version found with an older execution version");
        info!(
            "Smoke testing at protocol version {} (execution version {})",
            target_version,
            ProtocolConfig::get_for_version(ProtocolVersion::new(target_version), Chain::Unknown)
                .execution_version_as_option()
                .unwrap_or(0),
        );

        let init_framework =
            sui_framework_snapshot::load_bytecode_snapshot(target_version).unwrap();
        let test_cluster = init_test_cluster_builder(2, 10_000)
            .with_authority_overload_config(AuthorityOverloadConfig {
                check_system_overload_at_signing: false,
                ..Default::default()
            })
            .with_num_unpruned_validators(1)
            .with_protocol_version(ProtocolVersion::new(target_version))
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                target_version,
                target_version,
            ))
            .with_objects(init_framework.into_iter().map(|p| p.genesis_object()))
            .build()
            .await
            .into();
        test_simulated_load(test_cluster, 30).await;
    }
}
