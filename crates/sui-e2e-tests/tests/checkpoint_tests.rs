// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use mysten_common::ZipDebugEqIteratorExt;
use mysten_common::register_debug_fatal_handler;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use sui_macros::register_fail_point_arg;
use sui_macros::sim_test;
use sui_protocol_config::ProtocolConfig;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_test_transaction_builder::make_transfer_sui_transaction;
use sui_types::address_alias::get_address_alias_state_obj_initial_shared_version;
use sui_types::base_types::AuthorityName;
use sui_types::transaction::{Argument, CallArg, Command, ObjectArg};
use sui_types::{SUI_ADDRESS_ALIAS_STATE_OBJECT_ID, SUI_FRAMEWORK_PACKAGE_ID};
use test_cluster::TestClusterBuilder;
use tokio::time::sleep;
use tracing::info;

#[sim_test]
async fn basic_checkpoints_integration_test() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let tx = make_transfer_sui_transaction(&test_cluster.wallet, None, None).await;
    let digest = *tx.digest();
    test_cluster.execute_transaction(tx).await;

    for _ in 0..600 {
        let all_included = test_cluster
            .swarm
            .validator_node_handles()
            .into_iter()
            .all(|handle| {
                handle.with(|node| {
                    node.state()
                        .epoch_store_for_testing()
                        .is_transaction_executed_in_checkpoint(&digest)
                        .unwrap()
                })
            });
        if all_included {
            // success
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    panic!("Did not include transaction in checkpoint in 60 seconds");
}

#[sim_test]
async fn test_checkpoint_split_brain() {
    #[cfg(msim)]
    {
        // this test intentionally halts the network by causing a fork, so we cannot panic on
        // loss of liveness
        use sui_core::authority::{CheckpointTimeoutConfig, init_checkpoint_timeout_config};
        init_checkpoint_timeout_config(CheckpointTimeoutConfig {
            warning_timeout: Duration::from_secs(2),
            panic_timeout: None,
        });
    }

    let committee_size = 9;
    // count number of nodes that have reached split brain condition
    let count_split_brain_nodes: Arc<Mutex<AtomicUsize>> = Default::default();
    let count_clone = count_split_brain_nodes.clone();

    register_debug_fatal_handler!(
        "Split brain detected in checkpoint signature aggregation",
        move || {
            let counter = count_clone.lock().unwrap();
            counter.fetch_add(1, Ordering::Relaxed);
        }
    );

    register_fail_point_arg("simulate_fork_during_execution", || {
        Some((
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::<
                AuthorityName,
            >::new())),
            true, // full_halt
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
                String,
                String,
            >::new())),
            1.0f32, // fork_probability
            false,  // executor_path_only
        ))
    });

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(committee_size)
        .build()
        .await;

    let tx = make_transfer_sui_transaction(&test_cluster.wallet, None, None).await;
    test_cluster
        .wallet
        .execute_transaction_may_fail(tx)
        .await
        .ok();

    // provide enough time for validators to detect split brain
    tokio::time::sleep(Duration::from_secs(20)).await;

    // all honest validators should eventually detect a split brain
    let final_count = count_split_brain_nodes.lock().unwrap();
    assert!(final_count.load(Ordering::Relaxed) >= 1);
}

#[sim_test]
async fn test_checkpoint_timestamps_non_decreasing() {
    let epoch_duration_ms = 10_000; // 10 seconds
    let num_epochs_to_run = 3;

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .with_epoch_duration_ms(epoch_duration_ms)
        .disable_fullnode_pruning()
        .build()
        .await;

    sleep(Duration::from_millis(
        epoch_duration_ms * num_epochs_to_run + epoch_duration_ms / 2,
    ))
    .await;

    // Retrieve checkpoints and verify timestamps from the first full node.
    let full_node = test_cluster
        .swarm
        .fullnodes()
        .next()
        .expect("No full node is found");

    let checkpoint_store = full_node
        .get_node_handle()
        .unwrap()
        .state()
        .checkpoint_store
        .clone();

    let highest_executed_checkpoint = checkpoint_store
        .get_highest_executed_checkpoint()
        .expect("Failed to get highest executed checkpoint")
        .expect("No executed checkpoints found in store");

    assert!(
        highest_executed_checkpoint.epoch() > 0,
        "Test did not run long enough to cross epochs"
    );

    let mut current_seq = *highest_executed_checkpoint.sequence_number();
    let mut prev_timestamp = highest_executed_checkpoint.timestamp();
    let mut checkpoints_checked = 0;

    // Iterate backwards from the highest checkpoint
    loop {
        if current_seq == 0 {
            info!("Reached checkpoint 0.");
            break;
        }
        current_seq -= 1;

        // Fetch the previous digest to continue iteration
        let current_checkpoint = checkpoint_store
            .get_checkpoint_by_sequence_number(current_seq)
            .expect("DB error getting current checkpoint")
            .unwrap_or_else(|| panic!("checkpoint missing for seq {}", current_seq));
        let current_timestamp = current_checkpoint.timestamp();
        assert!(
            current_timestamp <= prev_timestamp,
            "Timestamp decreased! current seq {}, {:?} vs {:?}",
            current_seq,
            current_timestamp,
            prev_timestamp,
        );
        prev_timestamp = current_timestamp;
        checkpoints_checked += 1;
    }

    assert!(checkpoints_checked > 0, "Test created only 1 checkpoint",);
}

#[sim_test]
async fn test_checkpoint_fork_detection_storage() {
    use sui_types::messages_checkpoint::CheckpointDigest;

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;

    // Get the first validator for testing
    let validator_handle = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .next()
        .expect("No validator found");

    // Test 1: Basic fork detection storage functionality
    validator_handle.with(|node| {
        let checkpoint_store = node.state().checkpoint_store.clone();
        let fork_seq = 42;
        let fork_digest = CheckpointDigest::random();

        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_none()
        );

        checkpoint_store
            .record_checkpoint_fork_detected(
                fork_seq,
                fork_digest,
                Some(CheckpointDigest::random()),
            )
            .expect("Failed to record checkpoint fork");

        let retrieved = checkpoint_store.get_checkpoint_fork_detected().unwrap();
        assert!(retrieved.is_some());
        let fork_info = retrieved.unwrap();
        assert_eq!(fork_info.checkpoint_seq, fork_seq);
        assert_eq!(fork_info.checkpoint_digest, fork_digest);

        checkpoint_store.clear_checkpoint_fork_detected().unwrap();
        let retrieved_after_clear = checkpoint_store.get_checkpoint_fork_detected().unwrap();
        assert!(
            retrieved_after_clear.is_none(),
            "Fork state should be cleared"
        );
    });
}

#[sim_test]
async fn test_checkpoint_contents_v2_alias_versions() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_address_aliases_for_testing(true);
        config
    });

    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(2)
        .with_state_sync_config(sui_config::p2p::StateSyncConfig {
            use_get_checkpoint_contents_v2: Some(true),
            ..Default::default()
        })
        .build()
        .await;

    let (account, gas_objects) = test_cluster.wallet.get_one_account().await.unwrap();
    let gas_price = test_cluster.wallet.get_reference_gas_price().await.unwrap();
    assert!(
        gas_objects.len() >= 3,
        "require at least three gas objects for this test"
    );

    let address_alias_state_initial_shared_version = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .next()
        .unwrap()
        .with(|node| {
            get_address_alias_state_obj_initial_shared_version(
                node.state().get_object_store().as_ref(),
            )
            .expect("failed to get alias state object")
            .expect("alias state object should exist")
        });

    // Submit two tx in a soft bundle. First one calls `enable`.
    // The soft bundle forces checkpoint output to contain out-of-order alias
    // versions: even though `enable` changes the alias config version,
    // the second tx (just a dummy transfer) should still report that it was
    // verified using the old `None` version of the alias config.
    let enable_tx = test_cluster
        .wallet
        .sign_transaction(
            &TestTransactionBuilder::new(account, gas_objects[0], gas_price)
                .move_call(
                    SUI_FRAMEWORK_PACKAGE_ID,
                    "address_alias",
                    "enable",
                    vec![CallArg::Object(ObjectArg::SharedObject {
                        id: SUI_ADDRESS_ALIAS_STATE_OBJECT_ID,
                        initial_shared_version: address_alias_state_initial_shared_version,
                        mutability: sui_types::transaction::SharedObjectMutability::Mutable,
                    })],
                )
                .build(),
        )
        .await;
    let enable_digest = *enable_tx.digest();
    let transfer_tx = {
        let mut builder = TestTransactionBuilder::new(account, gas_objects[1], gas_price);
        let ptb = builder.ptb_builder_mut();
        // Add dependency on shared object to force consensus.
        ptb.input(CallArg::Object(ObjectArg::SharedObject {
            id: SUI_ADDRESS_ALIAS_STATE_OBJECT_ID,
            initial_shared_version: address_alias_state_initial_shared_version,
            mutability: sui_types::transaction::SharedObjectMutability::Immutable,
        }))
        .unwrap();
        let recipient = ptb
            .input(CallArg::Pure(bcs::to_bytes(&account).unwrap()))
            .unwrap();
        ptb.command(Command::TransferObjects(vec![Argument::GasCoin], recipient));
        test_cluster.wallet.sign_transaction(&builder.build()).await
    };
    let transfer_digest = *transfer_tx.digest();

    let mut client = test_cluster
        .authority_aggregator()
        .authority_clients
        .iter()
        .next()
        .unwrap()
        .1
        .authority_client()
        .get_client_for_testing()
        .unwrap();
    let request = sui_types::messages_grpc::RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&enable_tx).unwrap().into(),
            bcs::to_bytes(&transfer_tx).unwrap().into(),
        ],
        submit_type: sui_types::messages_grpc::SubmitTxType::SoftBundle.into(),
    };
    let result = client
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();
    assert_eq!(result.results.len(), 2);
    assert!(matches!(
        result.results[0].inner,
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_))
    ));
    assert!(matches!(
        result.results[1].inner,
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_))
    ));

    let validator_handle = test_cluster
        .swarm
        .validator_node_handles()
        .into_iter()
        .next()
        .expect("No validator found");

    let mut checkpoint_seq = None;
    for _ in 0..600 {
        checkpoint_seq = validator_handle.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .get_transaction_checkpoint(&enable_digest)
                .unwrap()
        });
        if checkpoint_seq.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let checkpoint_seq =
        checkpoint_seq.expect("Did not include transaction in checkpoint in 60 seconds");

    let original_alias_versions = validator_handle.with(|node| {
        let checkpoint_store = node.state().checkpoint_store.clone();

        let checkpoint = checkpoint_store
            .get_checkpoint_by_sequence_number(checkpoint_seq)
            .unwrap()
            .expect("Checkpoint not found");

        let checkpoint_contents = checkpoint_store
            .get_checkpoint_contents(&checkpoint.content_digest)
            .unwrap()
            .expect("Checkpoint contents not found");

        let contents_view = checkpoint_contents.inner();

        // Find both of the tx. They must appear in the same checkpoint.
        let (enable_idx, transfer_idx) = contents_view.digests_iter().enumerate().fold(
            (None, None),
            |(enable, transfer), (idx, digest)| {
                let new_enable = if digest.transaction == enable_digest {
                    Some(idx)
                } else {
                    enable
                };
                let new_transfer = if digest.transaction == transfer_digest {
                    Some(idx)
                } else {
                    transfer
                };
                (new_enable, new_transfer)
            },
        );

        let enable_idx = enable_idx.expect("enable transaction not found in checkpoint contents");
        let transfer_idx =
            transfer_idx.expect("transfer transaction not found in checkpoint contents");
        assert!(enable_idx < transfer_idx, "enable transaction must appear before transfer transaction in checkpoint contents, got enable_idx: {}, transfer_idx: {}", enable_idx, transfer_idx);

        let enable_signatures = contents_view
            .user_signatures(enable_idx)
            .expect("enable transaction signatures not found");
        let transfer_signatures = contents_view
            .user_signatures(transfer_idx)
            .expect("transfer transaction signatures not found");

        // Make sure they both were verified using the same alias config versions, even though
        // the first tx changed the alias config.
        assert_eq!(
            enable_signatures.len(),
            transfer_signatures.len(),
            "Both transactions should have the same number of signatures"
        );
        for ((_, enable_version), (_, transfer_version)) in
            enable_signatures.iter().zip_debug_eq(transfer_signatures.iter())
        {
            assert_eq!(
                enable_version, transfer_version,
                "Alias version mismatch: enable {:?}, transfer {:?}",
                enable_version, transfer_version
            );
        }

        // Return the original alias versions for later comparison
        enable_signatures.iter().map(|(_, v)| *v).collect::<Vec<_>>()
    });

    // Submit a new transaction after enable has been executed.
    // This should use the new alias version (different from the soft bundle transactions).
    let post_enable_tx = test_cluster
        .wallet
        .sign_transaction(
            &TestTransactionBuilder::new(account, gas_objects[2], gas_price)
                .transfer_sui(None, account)
                .build(),
        )
        .await;
    let post_enable_digest = *post_enable_tx.digest();
    let result = client
        .submit_transaction(sui_types::messages_grpc::RawSubmitTxRequest {
            transactions: vec![bcs::to_bytes(&post_enable_tx).unwrap().into()],
            submit_type: sui_types::messages_grpc::SubmitTxType::Default.into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(result.results.len(), 1);
    assert!(matches!(
        result.results[0].inner,
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_))
    ));

    // Wait for the transaction to be included in a checkpoint
    let mut post_enable_checkpoint_seq = None;
    for _ in 0..600 {
        post_enable_checkpoint_seq = validator_handle.with(|node| {
            node.state()
                .epoch_store_for_testing()
                .get_transaction_checkpoint(&post_enable_digest)
                .unwrap()
        });
        if post_enable_checkpoint_seq.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let post_enable_checkpoint_seq = post_enable_checkpoint_seq
        .expect("Did not include post-enable transaction in checkpoint in 60 seconds");

    validator_handle.with(|node| {
        let checkpoint_store = node.state().checkpoint_store.clone();

        let checkpoint = checkpoint_store
            .get_checkpoint_by_sequence_number(post_enable_checkpoint_seq)
            .unwrap()
            .expect("Checkpoint not found");

        let checkpoint_contents = checkpoint_store
            .get_checkpoint_contents(&checkpoint.content_digest)
            .unwrap()
            .expect("Checkpoint contents not found");

        let contents_view = checkpoint_contents.inner();

        let post_enable_idx = contents_view
            .digests_iter()
            .enumerate()
            .find(|(_, digest)| digest.transaction == post_enable_digest)
            .map(|(idx, _)| idx)
            .expect("post-enable transaction not found in checkpoint contents");

        let post_enable_signatures = contents_view
            .user_signatures(post_enable_idx)
            .expect("post-enable transaction signatures not found");

        // Verify that the post-enable transaction uses a different alias version
        assert_eq!(
            post_enable_signatures.len(),
            original_alias_versions.len(),
            "Both transactions should have the same number of signatures"
        );
        for ((_, post_enable_version), original_version) in
            post_enable_signatures.iter().zip_debug_eq(original_alias_versions.iter())
        {
            assert_ne!(
                post_enable_version, original_version,
                "Post-enable transaction should use different alias version than soft bundle. post_enable: {:?}, original: {:?}",
                post_enable_version, original_version
            );
        }
    });
}

// A validator restarts while it holds checkpoints that it built but did not execute. Executing
// them requires rebuilding them from replayed consensus commits, so backpressure must stay
// suppressed until the rebuild completes, or the paused consensus handler deadlocks the node.
#[cfg(msim)]
#[sim_test]
async fn test_backpressure_suppressed_during_checkpoint_rebuild() {
    use std::collections::HashSet;
    use sui_config::ExecutionCacheConfig;
    use sui_config::node::AuthorityOverloadConfig;
    use sui_macros::{register_fail_point, register_fail_point_async};
    use sui_simulator::task::NodeId;
    use sui_types::effects::TransactionEffectsAPI;

    let mut cache_config = ExecutionCacheConfig::default();
    match &mut cache_config {
        ExecutionCacheConfig::WritebackCache {
            backpressure_threshold,
            backpressure_threshold_for_rpc,
            ..
        } => {
            *backpressure_threshold = Some(1);
            // The load must still be able to submit transactions during backpressure.
            *backpressure_threshold_for_rpc = Some(10000);
        }
        _ => panic!(),
    }
    let test_cluster = Arc::new(
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(600_000)
            .disable_fullnode_pruning()
            // A restarted validator holds queued certificates that are missing dependencies, which
            // can trigger overload protection.
            .with_authority_overload_config(AuthorityOverloadConfig {
                check_system_overload_at_signing: false,
                max_txn_age_in_queue: Duration::from_secs(10000),
                max_transaction_manager_queue_length: 10000,
                max_transaction_manager_per_object_queue_length: 10000,
                ..Default::default()
            })
            .with_execution_cache_config(cache_config)
            .build()
            .await,
    );

    let validator = test_cluster.get_validator_pubkeys()[0];
    let node_handle = || {
        test_cluster
            .swarm
            .node(&validator)
            .unwrap()
            .get_node_handle()
            .unwrap()
    };
    let highest_built = || {
        node_handle()
            .with(|node| node.clone_checkpoint_store())
            .get_latest_locally_computed_checkpoint()
            .unwrap()
            .map_or(0, |checkpoint| checkpoint.sequence_number)
    };
    let highest_executed = || {
        node_handle()
            .with(|node| node.clone_checkpoint_store())
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            .unwrap_or(0)
    };

    // Stall checkpoint execution on the validator so that it builds checkpoints it does not
    // execute.
    let stalled_node: Arc<Mutex<Option<NodeId>>> = Default::default();
    {
        let stalled_node = stalled_node.clone();
        register_fail_point_async("checkpoint-executor-before-execute", move || {
            let stalled =
                *stalled_node.lock().unwrap() == Some(sui_simulator::current_simnode_id());
            async move {
                if stalled {
                    std::future::pending::<()>().await;
                }
            }
        });
    }

    // Space out the replayed commits after the restart, so that the transactions of one commit
    // execute before the next commit checks for backpressure. The rebuild is then still pending
    // when backpressure first applies.
    let original_nodes: HashSet<NodeId> = test_cluster
        .all_node_handles()
        .iter()
        .map(|handle| handle.with(|node| node.get_sim_node_id()))
        .collect();
    let delayed_commits = Arc::new(AtomicUsize::new(0));
    register_fail_point_async("before-handle-consensus-commit", move || {
        let delay = !original_nodes.contains(&sui_simulator::current_simnode_id())
            && delayed_commits.fetch_add(1, Ordering::Relaxed) < 20;
        async move {
            if delay {
                sleep(Duration::from_millis(200)).await;
            }
        }
    });

    let suppressed_nodes: Arc<Mutex<HashSet<NodeId>>> = Default::default();
    {
        let suppressed_nodes = suppressed_nodes.clone();
        register_fail_point("backpressure-suppressed-by-rebuild", move || {
            suppressed_nodes
                .lock()
                .unwrap()
                .insert(sui_simulator::current_simnode_id());
        });
    }

    let paused_nodes: Arc<Mutex<HashSet<NodeId>>> = Default::default();
    {
        let paused_nodes = paused_nodes.clone();
        register_fail_point("backpressure-paused", move || {
            paused_nodes
                .lock()
                .unwrap()
                .insert(sui_simulator::current_simnode_id());
        });
    }

    // Each gas object pays for a sequence of transfers, so that commits hold several transactions.
    let gas_price = test_cluster.wallet.get_reference_gas_price().await.unwrap();
    let mut load = Vec::new();
    for (sender, gas_objects) in test_cluster
        .wallet
        .get_all_accounts_and_gas_objects()
        .await
        .unwrap()
    {
        for mut gas in gas_objects {
            let test_cluster = test_cluster.clone();
            load.push(tokio::spawn(async move {
                loop {
                    let tx = test_cluster
                        .wallet
                        .sign_transaction(
                            &TestTransactionBuilder::new(sender, gas, gas_price)
                                .transfer_sui(Some(1), sender)
                                .build(),
                        )
                        .await;
                    gas = match test_cluster.wallet.execute_transaction_may_fail(tx).await {
                        Ok(executed) => executed.effects.gas_object().unwrap().0,
                        // The restart can fail a transfer. Refresh the gas reference in case the
                        // transfer executed anyway.
                        Err(_) => {
                            sleep(Duration::from_millis(100)).await;
                            test_cluster.get_latest_object_ref(&gas.0).await
                        }
                    };
                }
            }));
        }
    }
    sleep(Duration::from_secs(5)).await;

    // After the stall starts, wait for checkpoint executions already past the failpoint to finish,
    // so that the executed checkpoint stays fixed.
    *stalled_node.lock().unwrap() = Some(node_handle().with(|node| node.get_sim_node_id()));
    sleep(Duration::from_secs(2)).await;
    tokio::time::timeout(Duration::from_secs(60), async {
        while highest_built() <= highest_executed() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("validator did not build checkpoints while its checkpoint execution was stalled");
    let executed_before_stop = highest_executed();
    sleep(Duration::from_secs(2)).await;
    assert_eq!(
        highest_executed(),
        executed_before_stop,
        "checkpoint execution did not stall"
    );

    let built_before_stop = highest_built();
    assert!(executed_before_stop < built_before_stop);
    info!(
        built_before_stop,
        executed_before_stop, "restarting validator"
    );
    test_cluster.stop_node(&validator);
    *stalled_node.lock().unwrap() = None;
    sleep(Duration::from_secs(5)).await;
    test_cluster.start_node(&validator).await;
    let node_id = node_handle().with(|node| node.get_sim_node_id());

    tokio::time::timeout(Duration::from_secs(60), async {
        while highest_executed() <= built_before_stop {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("restarted validator did not execute past its previously built checkpoint");
    assert!(
        suppressed_nodes.lock().unwrap().contains(&node_id),
        "backpressure was not suppressed during the checkpoint rebuild"
    );

    // Backpressure can pause the consensus handler only after the rebuild-pending flag is
    // cleared, so any pause of the restarted node shows that the flag was cleared. Stalling
    // execution again makes the pause certain.
    *stalled_node.lock().unwrap() = Some(node_id);
    tokio::time::timeout(Duration::from_secs(60), async {
        while !paused_nodes.lock().unwrap().contains(&node_id) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("backpressure did not engage after the checkpoint rebuild");

    for task in load {
        task.abort();
    }
}
