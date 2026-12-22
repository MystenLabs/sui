// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::future;
use itertools::Itertools;
use move_core_types::annotated_value::MoveStructLayout;
use move_core_types::ident_str;
use rand::rngs::OsRng;
use sui_config::node::RunWithRange;
use sui_keys::keystore::AccountKeystore;
use sui_macros::*;
use sui_move_build::BuildConfig;
use sui_node::SuiNodeHandle;
use sui_protocol_config::ProtocolConfig;
use sui_sdk::wallet_context::WalletContext;
use sui_test_transaction_builder::{
    TestTransactionBuilder, batch_make_transfer_transactions, create_nft, delete_nft,
    increment_counter, publish_basics_package, publish_basics_package_and_make_counter,
    publish_nfts_package, publish_package,
};
use sui_tool::restore_from_db_checkpoint;
use sui_types::base_types::{FullObjectRef, ObjectID, SuiAddress, TransactionDigest};
use sui_types::base_types::{ObjectRef, SequenceNumber};
use sui_types::crypto::{SuiKeyPair, get_key_pair};
use sui_types::effects::TransactionEffectsAPI;
use sui_types::error::{SuiErrorKind, UserInputError};
use sui_types::execution_status::{ExecutionErrorKind, ExecutionFailure, ExecutionStatus};
use sui_types::message_envelope::Message;
use sui_types::messages_grpc::TransactionInfoRequest;
use sui_types::object::{Object, ObjectRead, Owner, PastObjectRead};
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::storage::ObjectStore;
use sui_types::transaction::{
    CallArg, GasData, ObjectArg, TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
    TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionData, TransactionDataAPI, TransactionExpiration,
    TransactionKind,
};
use sui_types::transaction_driver_types::{
    ExecuteTransactionRequestType, ExecuteTransactionRequestV3,
};
use sui_types::utils::{
    to_sender_signed_transaction, to_sender_signed_transaction_with_multi_signers,
};
use test_cluster::TestClusterBuilder;
use tokio::sync::RwLock;
use tokio::time::{Duration, sleep};
use tracing::info;

#[sim_test]
async fn test_full_node_follows_txes() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new().build().await;
    let fullnode = test_cluster.spawn_new_fullnode().await.sui_node;

    let context = &mut test_cluster.wallet;

    // TODO: test fails on CI due to flakiness without this. Once https://github.com/MystenLabs/sui/pull/7056 is
    // merged we should be able to root out the flakiness.
    sleep(Duration::from_millis(10)).await;

    let (transferred_object, _, receiver, digest, _) = transfer_coin(context).await?;

    fullnode
        .state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &[digest])
        .await;

    // A small delay is needed for post processing operations following the transaction to finish.
    sleep(Duration::from_secs(1)).await;

    // verify that the node has seen the transfer
    let object_read = fullnode.state().get_object_read(&transferred_object)?;
    let object = object_read.into_object()?;

    assert_eq!(object.owner.get_owner_address().unwrap(), receiver);

    Ok(())
}

#[sim_test]
async fn test_full_node_shared_objects() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new().build().await;
    let handle = test_cluster.spawn_new_fullnode().await;

    let context = &mut test_cluster.wallet;

    let sender = context
        .config
        .keystore
        .addresses()
        .first()
        .cloned()
        .unwrap();
    let (package_ref, counter_ref) = publish_basics_package_and_make_counter(context).await;

    let response = increment_counter(
        context,
        sender,
        None,
        package_ref.0,
        counter_ref.0,
        counter_ref.1,
    )
    .await;
    let digest = response.transaction.digest();
    handle
        .sui_node
        .state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &[digest])
        .await;

    Ok(())
}

#[sim_test]
async fn test_sponsored_transaction() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();
    let test_cluster = TestClusterBuilder::new().build().await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let sender = test_cluster.get_address_0();
    let sponsor = test_cluster.get_address_1();
    let another_addr = test_cluster.get_address_2();

    // This makes sender send one coin to sponsor.
    // The sent coin is used as sponsor gas in the following sponsored tx.
    let (sent_coin, sender_, receiver, _, object_ref) =
        transfer_coin(&test_cluster.wallet).await.unwrap();
    assert_eq!(sender, sender_);
    assert_eq!(sponsor, receiver);
    let full_object_ref = test_cluster
        .wallet
        .get_full_object_ref(object_ref.0)
        .await?;
    let gas_obj = test_cluster.wallet.get_object_ref(sent_coin).await?;
    info!("updated obj ref: {:?}", object_ref);
    info!("updated gas ref: {:?}", gas_obj);

    // Construct the sponsored transaction
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(another_addr, full_object_ref)
            .unwrap();
        builder.finish()
    };
    let kind = TransactionKind::programmable(pt);
    let tx_data = TransactionData::new_with_gas_data(
        kind,
        sender,
        GasData {
            payment: vec![gas_obj],
            owner: sponsor,
            price: rgp,
            budget: rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        },
    );

    let tx = to_sender_signed_transaction_with_multi_signers(
        tx_data,
        vec![
            test_cluster.wallet.config.keystore.export(&sender).unwrap(),
            test_cluster
                .wallet
                .config
                .keystore
                .export(&sponsor)
                .unwrap(),
        ],
    );

    test_cluster.execute_transaction(tx).await;

    assert_eq!(
        sponsor,
        test_cluster
            .wallet
            .get_object_owner(&sent_coin)
            .await
            .unwrap(),
    );
    Ok(())
}

// Test for syncing a node to an authority that already has many txes.
#[sim_test]
async fn test_full_node_cold_sync() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new().build().await;

    let context = &mut test_cluster.wallet;
    let _ = transfer_coin(context).await?;
    let _ = transfer_coin(context).await?;
    let _ = transfer_coin(context).await?;
    let (_transferred_object, _, _, digest, ..) = transfer_coin(context).await?;

    // Make sure the validators are quiescent before bringing up the node.
    sleep(Duration::from_millis(1000)).await;

    // Start a new fullnode that is not on the write path
    let fullnode = test_cluster.spawn_new_fullnode().await.sui_node;

    fullnode
        .state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &[digest])
        .await;

    let info = fullnode
        .state()
        .handle_transaction_info_request(TransactionInfoRequest {
            transaction_digest: digest,
        })
        .await?;
    // Check that it has been executed.
    info.status.into_effects_for_testing();

    Ok(())
}

#[sim_test]
async fn test_full_node_sync_flood() {
    do_test_full_node_sync_flood().await
}

async fn do_test_full_node_sync_flood() {
    let mut test_cluster = TestClusterBuilder::new()
        .disable_fullnode_pruning()
        .build()
        .await;

    // Start a new fullnode that is not on the write path
    let fullnode = test_cluster.spawn_new_fullnode().await.sui_node;

    let test_cluster = Arc::new(RwLock::new(test_cluster));

    let mut futures = Vec::new();

    let (package_ref, counter_ref) =
        publish_basics_package_and_make_counter(&test_cluster.read().await.wallet).await;

    // Start up 5 different tasks that all spam txs at the authorities.
    for _i in 0..5 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let test_cluster = test_cluster.clone();
        tokio::task::spawn(async move {
            let (sender, object_to_split, gas_obj) = {
                let mut test_cluster = test_cluster.write().await;
                let context = &mut test_cluster.wallet;

                let sender = context
                    .config
                    .keystore
                    .addresses()
                    .first()
                    .cloned()
                    .unwrap();

                let mut coins = context.gas_objects(sender).await.unwrap();
                let object_to_split = coins.swap_remove(0).1.compute_object_reference();
                let gas_obj = coins.swap_remove(0).1.compute_object_reference();
                (sender, object_to_split, gas_obj)
            };

            let mut owned_tx_digest = None;
            let mut shared_tx_digest = None;
            let gas_object_id = gas_obj.0;
            for _ in 0..10 {
                let test_cluster = test_cluster.read().await;
                let res = {
                    let tx = TestTransactionBuilder::new(
                        sender,
                        gas_obj,
                        test_cluster.get_reference_gas_price().await,
                    )
                    .split_coin(object_to_split, vec![1])
                    .build();

                    let tx = test_cluster.wallet.sign_transaction(&tx).await;
                    test_cluster.execute_transaction(tx).await
                };

                owned_tx_digest = Some(res.transaction.digest());

                shared_tx_digest = Some(
                    increment_counter(
                        &test_cluster.wallet,
                        sender,
                        Some(gas_object_id),
                        package_ref.0,
                        counter_ref.0,
                        counter_ref.1,
                    )
                    .await
                    .transaction
                    .digest(),
                );
            }
            tx.send((owned_tx_digest.unwrap(), shared_tx_digest.unwrap()))
                .unwrap();
        });
        futures.push(rx);
    }

    // make sure the node syncs up to the last digest sent by each task.
    let digests: Vec<_> = future::join_all(futures)
        .await
        .iter()
        .map(|r| r.clone().unwrap())
        .flat_map(|(a, b)| std::iter::once(a).chain(std::iter::once(b)))
        .collect();
    fullnode
        .state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &digests)
        .await;
}

#[sim_test]
async fn test_full_node_transaction_orchestrator_basic() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new()
        .with_num_validators(4)
        .build()
        .await;
    let fullnode = test_cluster.spawn_new_fullnode().await.sui_node;

    let context = &mut test_cluster.wallet;
    let transaction_orchestrator = fullnode.with(|node| {
        node.transaction_orchestrator()
            .expect("Fullnode should have transaction orchestrator toggled on.")
    });

    let txn_count = 4;
    let mut txns = batch_make_transfer_transactions(context, txn_count).await;
    assert!(
        txns.len() >= txn_count,
        "Expect at least {} txns. Do we generate enough gas objects during genesis?",
        txn_count,
    );

    // Test WaitForLocalExecution
    let txn = txns.swap_remove(0);
    let digest = *txn.digest();
    let (response, is_executed_locally) = transaction_orchestrator
        .execute_transaction_block(
            ExecuteTransactionRequestV3 {
                transaction: txn,
                include_events: true,
                include_input_objects: true,
                include_output_objects: true,
                include_auxiliary_data: true,
            },
            ExecuteTransactionRequestType::WaitForLocalExecution,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("Failed to execute transaction {:?}: {:?}", digest, e));
    assert_eq!(*response.effects.effects.transaction_digest(), digest);
    assert!(is_executed_locally);
    assert!(response.events.is_none());
    assert!(response.input_objects.is_some());
    assert!(response.output_objects.is_some());
    assert!(response.auxiliary_data.is_none());
    // verify that the node has sequenced and executed the txn
    let (local_txn, local_effects) = fullnode.state().get_executed_transaction_and_effects(digest)
        .unwrap_or_else(|e| panic!("Fullnode does not know about the txn {:?} that was executed with WaitForLocalExecution: {:?}", digest, e));
    assert_eq!(*local_txn.digest(), digest);
    assert_eq!(local_effects.digest(), response.effects.effects.digest());

    // Test WaitForEffectsCert
    let txn = txns.swap_remove(0);
    let digest = *txn.digest();
    let (response, is_executed_locally) = transaction_orchestrator
        .execute_transaction_block(
            ExecuteTransactionRequestV3::new_v2(txn),
            ExecuteTransactionRequestType::WaitForEffectsCert,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("Failed to execute transaction {:?}: {:?}", digest, e));
    assert_eq!(*response.effects.effects.transaction_digest(), digest);
    assert!(response.input_objects.is_none());
    assert!(response.output_objects.is_none());
    assert!(response.auxiliary_data.is_none());
    assert!(!is_executed_locally);

    // wait for local execution
    fullnode
        .state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("test_full_node_transaction_orchestrator_basic", &[digest])
        .await;
    // verify that the node has sequenced and executed the txn
    let (local_txn, local_effects) = fullnode.state().get_executed_transaction_and_effects(digest)
        .unwrap_or_else(|e| panic!("Fullnode does not know about the txn {:?} that was executed with WaitForEffectsCert: {:?}", digest, e));
    assert_eq!(*local_txn.digest(), digest);
    assert_eq!(local_effects.digest(), response.effects.effects.digest());

    Ok(())
}

/// Test a validator node does not have transaction orchestrator
#[sim_test]
async fn test_validator_node_has_no_transaction_orchestrator() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let node_handle = test_cluster.swarm.validator_node_handles().pop().unwrap();
    node_handle.with(|node| {
        assert!(node.transaction_orchestrator().is_none());
    });
}

#[sim_test]
async fn test_execute_tx_with_serialized_signature() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new().build().await;
    let context = &mut test_cluster.wallet;
    context
        .config
        .keystore
        .import(None, SuiKeyPair::Secp256k1(get_key_pair().1))
        .await?;
    context
        .config
        .keystore
        .import(None, SuiKeyPair::Ed25519(get_key_pair().1))
        .await?;

    let mut grpc_client = test_cluster.fullnode_handle.grpc_client.clone();

    let txn_count = 4;
    let txns = batch_make_transfer_transactions(context, txn_count).await;
    for txn in txns {
        let executed = grpc_client.execute_transaction(&txn).await.unwrap();
        assert_eq!(executed.effects.transaction_digest(), txn.digest());
    }
    Ok(())
}

async fn get_obj_read_from_node(
    node: &SuiNodeHandle,
    object_id: ObjectID,
) -> Result<(ObjectRef, Object, Option<MoveStructLayout>), anyhow::Error> {
    if let ObjectRead::Exists(obj_ref, object, layout) = node.state().get_object_read(&object_id)? {
        Ok((obj_ref, object, layout))
    } else {
        anyhow::bail!("Can't find object {object_id:?} on fullnode.")
    }
}

async fn get_past_obj_read_from_node(
    node: &SuiNodeHandle,
    object_id: ObjectID,
    seq_num: SequenceNumber,
) -> Result<(ObjectRef, Object, Option<MoveStructLayout>), anyhow::Error> {
    if let PastObjectRead::VersionFound(obj_ref, object, layout) =
        node.state().get_past_object_read(&object_id, seq_num)?
    {
        Ok((obj_ref, object, layout))
    } else {
        anyhow::bail!("Can't find object {object_id:?} with seq {seq_num:?} on fullnode.")
    }
}

#[sim_test]
async fn test_get_objects_read() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();
    let test_cluster = TestClusterBuilder::new()
        .disable_fullnode_pruning()
        .build()
        .await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let node = &test_cluster.fullnode_handle.sui_node;
    let package_id = publish_nfts_package(&test_cluster.wallet).await.0;

    // Create the object
    let (sender, object_id, _) = create_nft(&test_cluster.wallet, package_id).await;

    let recipient = test_cluster.get_address_1();
    assert_ne!(sender, recipient);

    let (object_ref_v1, object_v1, _) = get_obj_read_from_node(node, object_id).await?;

    // Transfer the object from sender to recipient
    let gas_ref = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(sender)
        .await
        .unwrap()
        .unwrap();
    let nft_transfer_tx = test_cluster
        .wallet
        .sign_transaction(
            &TestTransactionBuilder::new(sender, gas_ref, rgp)
                .transfer(FullObjectRef::from_fastpath_ref(object_ref_v1), recipient)
                .build(),
        )
        .await;
    test_cluster.execute_transaction(nft_transfer_tx).await;
    sleep(Duration::from_secs(1)).await;

    let (object_ref_v2, object_v2, _) = get_obj_read_from_node(node, object_id).await?;
    assert_ne!(object_ref_v2, object_ref_v1);

    // Transfer some SUI to recipient
    transfer_coin(&test_cluster.wallet)
        .await
        .expect("Failed to transfer coins to recipient");

    // Delete the object
    let response = delete_nft(&test_cluster.wallet, recipient, package_id, object_ref_v2).await;
    assert!(response.effects.status().is_ok(),);
    sleep(Duration::from_secs(1)).await;

    // Now test get_object_read
    let object_ref_v3 = match node.state().get_object_read(&object_id)? {
        ObjectRead::Deleted(obj_ref) => obj_ref,
        other => anyhow::bail!("Expect object {object_id:?} deleted but got {other:?}."),
    };

    let read_ref_v3 = match node
        .state()
        .get_past_object_read(&object_id, object_ref_v3.1)?
    {
        PastObjectRead::ObjectDeleted(obj_ref) => obj_ref,
        other => anyhow::bail!("Expect object {object_id:?} deleted but got {other:?}."),
    };
    assert_eq!(object_ref_v3, read_ref_v3);

    let (read_ref_v2, read_obj_v2, _) =
        get_past_obj_read_from_node(node, object_id, object_ref_v2.1).await?;
    assert_eq!(read_ref_v2, object_ref_v2);
    assert_eq!(read_obj_v2, object_v2);
    assert_eq!(read_obj_v2.owner, Owner::AddressOwner(recipient));

    let (read_ref_v1, read_obj_v1, _) =
        get_past_obj_read_from_node(node, object_id, object_ref_v1.1).await?;
    assert_eq!(read_ref_v1, object_ref_v1);
    assert_eq!(read_obj_v1, object_v1);
    assert_eq!(read_obj_v1.owner, Owner::AddressOwner(sender));

    let too_high_version = SequenceNumber::lamport_increment([object_ref_v3.1]);

    match node
        .state()
        .get_past_object_read(&object_id, too_high_version)?
    {
        PastObjectRead::VersionTooHigh {
            object_id: obj_id,
            asked_version,
            latest_version,
        } => {
            assert_eq!(obj_id, object_id);
            assert_eq!(asked_version, too_high_version);
            assert_eq!(latest_version, object_ref_v3.1);
        }
        other => anyhow::bail!(
            "Expect SequenceNumberTooHigh for object {object_id:?} but got {other:?}."
        ),
    };

    Ok(())
}

// Test for restoring a full node from a db snapshot
#[sim_test]
async fn test_full_node_bootstrap_from_snapshot() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();
    let mut test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(10_000)
        // This will also do aggressive pruning and compaction of the snapshot
        .with_enable_db_checkpoints_fullnodes()
        .build()
        .await;

    let checkpoint_path = test_cluster
        .fullnode_handle
        .sui_node
        .with(|node| node.db_checkpoint_path());
    let config = test_cluster
        .fullnode_config_builder()
        .build(&mut OsRng, test_cluster.swarm.config());
    let epoch_0_db_path = config.db_path().join("store").join("epoch_0");
    let _ = transfer_coin(&test_cluster.wallet).await?;
    let _ = transfer_coin(&test_cluster.wallet).await?;
    let (_transferred_object, _, _, digest, ..) = transfer_coin(&test_cluster.wallet).await?;

    // Skip the first epoch change from epoch 0 to epoch 1, but wait for the second
    // epoch change from epoch 1 to epoch 2 at which point during reconfiguration we will take
    // the db snapshot for epoch 1
    loop {
        if checkpoint_path.join("epoch_1").exists() {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }

    // Spin up a new full node restored from the snapshot taken at the end of epoch 1
    restore_from_db_checkpoint(&config, &checkpoint_path.join("epoch_1")).await?;
    let node = test_cluster
        .start_fullnode_from_config(config)
        .await
        .sui_node;

    node.state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &[digest])
        .await;

    loop {
        // Ensure this full node is able to transition to the next epoch
        if node.with(|node| node.current_epoch_for_testing()) >= 2 {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }

    // Ensure this fullnode never processed older epoch (before snapshot) i.e. epoch_0 store was
    // doesn't exist
    assert!(!epoch_0_db_path.exists());

    let (_transferred_object, _, _, digest_after_restore, ..) =
        transfer_coin(&test_cluster.wallet).await?;
    node.state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &[digest_after_restore])
        .await;
    Ok(())
}

// Object fast path should be disabled and unused.
#[sim_test]
async fn test_pass_back_no_object() -> Result<(), anyhow::Error> {
    let mut test_cluster = TestClusterBuilder::new().build().await;
    let rgp = test_cluster.get_reference_gas_price().await;
    let fullnode = test_cluster.spawn_new_fullnode().await.sui_node;

    let context = &mut test_cluster.wallet;

    let sender = context
        .config
        .keystore
        .addresses()
        .first()
        .cloned()
        .unwrap();

    // TODO: this is publishing the wrong package - we should be publishing the one in `sui-core/src/unit_tests/data` instead.
    let package_ref = publish_basics_package(context).await;

    let gas_obj = context
        .get_one_gas_object_owned_by_address(sender)
        .await
        .unwrap()
        .unwrap();

    let transaction_orchestrator = fullnode.with(|node| {
        node.transaction_orchestrator()
            .expect("Fullnode should have transaction orchestrator toggled on.")
    });

    let tx_data = TransactionData::new_move_call(
        sender,
        package_ref.0,
        ident_str!("object_basics").to_owned(),
        ident_str!("use_clock").to_owned(),
        /* type_args */ vec![],
        gas_obj,
        vec![CallArg::CLOCK_IMM],
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS * rgp,
        rgp,
    )
    .unwrap();
    let tx =
        to_sender_signed_transaction(tx_data, context.config.keystore.export(&sender).unwrap());

    let digest = *tx.digest();
    let res = transaction_orchestrator
        .execute_transaction_block(
            ExecuteTransactionRequestV3::new_v2(tx),
            ExecuteTransactionRequestType::WaitForLocalExecution,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("Failed to execute transaction {:?}: {:?}", digest, e));
    let response = res.0;
    assert_eq!(*response.effects.effects.transaction_digest(), digest);
    assert!(response.input_objects.is_none());
    assert!(response.output_objects.is_none());
    assert!(response.auxiliary_data.is_none());

    let is_executed_locally = res.1;
    assert!(is_executed_locally);

    Ok(())
}

#[sim_test]
async fn test_access_old_object_pruned() {
    // This test checks that when we ask a validator to handle a transaction that uses
    // an old object that's already been pruned, it's able to return an non-retriable
    // error ObjectVersionUnavailableForConsumption, instead of the retriable error
    // ObjectNotFound.
    let test_cluster = TestClusterBuilder::new().build().await;
    let tx_builder = test_cluster.test_transaction_builder().await;
    let sender = tx_builder.sender();
    let gas_object = tx_builder.gas_object().unwrap();
    let effects = test_cluster
        .sign_and_execute_transaction(&tx_builder.transfer_sui(None, sender).build())
        .await
        .effects;
    let new_gas_version = effects.gas_object().unwrap().0.1;
    test_cluster.trigger_reconfiguration().await;
    // Construct a new transaction that uses the old gas object reference.
    let tx = test_cluster
        .sign_transaction(
            &test_cluster
                .test_transaction_builder_with_gas_object(sender, gas_object)
                .await
                // Make sure we are doing something different from the first transaction.
                // Otherwise we would just end up with the same digest.
                .transfer_sui(Some(1), sender)
                .build(),
        )
        .await;
    for validator in test_cluster.swarm.active_validators() {
        validator
            .get_node_handle()
            .unwrap()
            .with_async(|node| async {
                let state = node.state();
                state
                    .database_for_testing()
                    .prune_objects_and_compact_for_testing(state.get_checkpoint_store())
                    .await;
                // Make sure the old version of the object is already pruned.
                assert!(
                    state
                        .database_for_testing()
                        .get_object_by_key(&gas_object.0, gas_object.1)
                        .is_none()
                );
                let epoch_store = state.epoch_store_for_testing();
                assert_eq!(
                    state
                        .handle_vote_transaction(
                            &epoch_store,
                            epoch_store
                                .verify_transaction_require_no_aliases(tx.clone())
                                .unwrap()
                                .into_tx()
                        )
                        .unwrap_err(),
                    SuiErrorKind::UserInputError {
                        error: UserInputError::ObjectVersionUnavailableForConsumption {
                            provided_obj_ref: gas_object,
                            current_version: new_gas_version,
                        }
                    }
                );
            })
            .await;
    }

    // Check that fullnode would return the same error.
    let result = test_cluster.wallet.execute_transaction_may_fail(tx).await;
    assert!(
        result.unwrap_err().to_string().contains(
            &UserInputError::ObjectVersionUnavailableForConsumption {
                provided_obj_ref: gas_object,
                current_version: new_gas_version,
            }
            .to_string()
        )
    )
}

async fn transfer_coin(
    context: &WalletContext,
) -> Result<
    (
        ObjectID,
        SuiAddress,
        SuiAddress,
        TransactionDigest,
        ObjectRef,
    ),
    anyhow::Error,
> {
    let gas_price = context.get_reference_gas_price().await?;
    let accounts_and_objs = context.get_all_accounts_and_gas_objects().await.unwrap();
    let sender = accounts_and_objs[0].0;
    let receiver = accounts_and_objs[1].0;
    let gas_object = accounts_and_objs[0].1[0];
    let object_to_send = accounts_and_objs[0].1[1];
    let txn = context
        .sign_transaction(
            &TestTransactionBuilder::new(sender, gas_object, gas_price)
                .transfer(FullObjectRef::from_fastpath_ref(object_to_send), receiver)
                .build(),
        )
        .await;
    let resp = context.execute_transaction_must_succeed(txn).await;
    Ok((
        object_to_send.0,
        sender,
        receiver,
        resp.transaction.digest(),
        gas_object,
    ))
}

#[sim_test]
async fn test_full_node_run_with_range_checkpoint() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();
    let stop_after_checkpoint_seq = 5;
    let want_run_with_range = Some(RunWithRange::Checkpoint(stop_after_checkpoint_seq));
    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(10_000)
        .with_fullnode_run_with_range(want_run_with_range)
        .build()
        .await;

    // wait for node to signal that we reached and processed our desired epoch
    let got_run_with_range = test_cluster.wait_for_run_with_range_shutdown_signal().await;

    // ensure we got the expected RunWithRange on shutdown channel
    assert_eq!(got_run_with_range, want_run_with_range);

    // ensure the highest synced checkpoint matches
    assert!(test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_checkpoint_store()
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            == Some(stop_after_checkpoint_seq)
    }));

    // sleep some time to ensure we don't see further ccheckpoints executed
    tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;

    // verify again execution has not progressed beyond expectations
    assert!(test_cluster.fullnode_handle.sui_node.with(|node| {
        node.state()
            .get_checkpoint_store()
            .get_highest_executed_checkpoint_seq_number()
            .unwrap()
            == Some(stop_after_checkpoint_seq)
    }));

    // we dont want transaction orchestrator enabled when run_with_range != None
    assert!(
        test_cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.transaction_orchestrator())
            .is_none()
    );
    Ok(())
}

#[sim_test]
async fn test_full_node_run_with_range_epoch() -> Result<(), anyhow::Error> {
    telemetry_subscribers::init_for_testing();
    let stop_after_epoch = 2;
    let want_run_with_range = Some(RunWithRange::Epoch(stop_after_epoch));
    let test_cluster = TestClusterBuilder::new()
        .with_epoch_duration_ms(10_000)
        .with_fullnode_run_with_range(want_run_with_range)
        .build()
        .await;

    // wait for node to signal that we reached and processed our desired epoch
    let got_run_with_range = test_cluster.wait_for_run_with_range_shutdown_signal().await;

    // ensure we get the shutdown signal
    assert_eq!(got_run_with_range, want_run_with_range);

    // ensure we end up at epoch + 1
    // this is because we execute the target epoch, reconfigure, and then send shutdown signal at
    // epoch + 1
    assert!(
        test_cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.current_epoch_for_testing() == stop_after_epoch + 1)
    );

    // epoch duration is 10s for testing, lets sleep long enough that epoch would normally progress
    tokio::time::sleep(tokio::time::Duration::from_secs(15)).await;

    // ensure we are still at epoch + 1
    assert!(
        test_cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.current_epoch_for_testing() == stop_after_epoch + 1)
    );

    // we dont want transaction orchestrator enabled when run_with_range != None
    assert!(
        test_cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.transaction_orchestrator())
            .is_none()
    );

    Ok(())
}

// This test checks that the fullnode is able to resolve events emitted from a transaction
// that references the structs defined in the package published by the transaction itself,
// without local execution.
#[sim_test]
async fn publish_init_events_without_local_execution() {
    let test_cluster = TestClusterBuilder::new().build().await;
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/move_test_code");
    let tx_data = test_cluster
        .test_transaction_builder()
        .await
        .publish_async(path)
        .await
        .build();
    let tx = test_cluster.sign_transaction(&tx_data).await;
    let client = test_cluster.wallet.grpc_client().unwrap();
    let response = client
        .execute_transaction_and_wait_for_checkpoint(&tx)
        .await
        .unwrap();
    assert_eq!(response.events.unwrap().data.len(), 1);
}

/// Transactions sent through the full node must reach validators with the full node's client
/// identity, so validators count them under `client_type="fullnode"`. The transaction runs after
/// an epoch change. `trigger_reconfiguration` waits until the full node's transaction driver uses
/// the re-created aggregator, so the transaction goes through clients built during re-config.
#[sim_test]
async fn test_validators_count_full_node_requests_by_client_type() {
    let test_cluster = TestClusterBuilder::new().build().await;
    test_cluster.trigger_reconfiguration().await;

    let major_minor = concat!(
        env!("CARGO_PKG_VERSION_MAJOR"),
        ".",
        env!("CARGO_PKG_VERSION_MINOR")
    );
    let paths = [
        "/sui.validator.Validator/SubmitTransaction",
        "/sui.validator.Validator/WaitForEffects",
    ];
    let count_fullnode_requests = |path: &str| -> f64 {
        test_cluster
            .swarm
            .validator_node_handles()
            .iter()
            .map(|handle| {
                handle.with(|node| {
                    node.prometheus_metrics_for_testing()
                        .iter()
                        .filter(|family| family.name() == "grpc_requests_by_client")
                        .flat_map(|family| family.get_metric())
                        .filter(|metric| {
                            let labels: Vec<_> = metric
                                .get_label()
                                .iter()
                                .map(|pair| (pair.name(), pair.value()))
                                .collect();
                            labels.contains(&("path", path))
                                && labels.contains(&("client_type", "fullnode"))
                                && labels.contains(&("client_version", major_minor))
                        })
                        .map(|metric| metric.get_counter().value())
                        .sum::<f64>()
                })
            })
            .sum()
    };
    let before = paths.map(count_fullnode_requests);

    let tx_data = test_cluster
        .test_transaction_builder()
        .await
        .transfer_sui(Some(1), test_cluster.get_address_0())
        .build();
    test_cluster.sign_and_execute_transaction(&tx_data).await;

    for (path, before) in paths.iter().zip_eq(before) {
        assert!(
            count_fullnode_requests(path) > before,
            "no validator counted a {path} request from the full node after the epoch change"
        );
    }
}

// An expired Publish that runs out of gas while its inputs are charged reports
// `InsufficientGas`, not `TransactionExpired`. Validators skip the publish charge because the
// transaction expired. A fullnode must reach the same effects from the checkpoint. Validators now
// reject such a transaction at signing and charge an expired one the publish charge, so the tests
// restore the earlier behavior, under which devnet certified these transactions.
#[sim_test]
async fn test_full_node_executes_expired_publish_out_of_gas_on_inputs() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_timestamp_transaction_expiration_for_testing(true);
        config.set_charge_pre_execution_on_early_error_for_testing(false);
        config
    });
    execute_expired_publishes_out_of_gas_on_inputs(1).await;
}

// With a limit of one transaction per checkpoint, every consensus commit prologue is the only root
// of its checkpoint, so every transaction follows its prologue in an earlier checkpoint.
#[sim_test]
async fn test_full_node_executes_expired_publishes_in_split_commits() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_enable_timestamp_transaction_expiration_for_testing(true);
        config.set_charge_pre_execution_on_early_error_for_testing(false);
        config.set_randomize_checkpoint_tx_limit_in_tests_for_testing(false);
        config.set_max_transactions_per_checkpoint_for_testing(1);
        config
    });
    assert_eq!(execute_expired_publishes_out_of_gas_on_inputs(8).await, 8);
}

/// Returns how many of the transactions follow their consensus commit prologue in an earlier
/// checkpoint.
async fn execute_expired_publishes_out_of_gas_on_inputs(count: usize) -> usize {
    register_fail_point_if("skip-pre-execution-charge-check", || true);
    let test_cluster = TestClusterBuilder::new().build().await;
    let sender = test_cluster.get_address_0();
    let mut gas = test_cluster
        .wallet
        .get_one_gas_object_owned_by_address(sender)
        .await
        .unwrap()
        .unwrap();

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("tests/move_test_code");
    let package_id = publish_package(&test_cluster.wallet, path.clone()).await.0;
    gas = test_cluster.wallet.get_object_ref(gas.0).await.unwrap();

    let create_tx = test_cluster
        .test_transaction_builder_with_gas_object(sender, gas)
        .await
        .move_call(
            package_id,
            "gas_test",
            "create_frozen_object_with_size",
            vec![CallArg::Pure(bcs::to_bytes(&100_000u64).unwrap())],
        )
        .with_gas_budget(5_000_000_000)
        .build();
    let effects = test_cluster
        .sign_and_execute_transaction(&create_tx)
        .await
        .effects;
    let big = effects
        .created()
        .into_iter()
        .find(|(_, owner)| *owner == Owner::Immutable)
        .unwrap()
        .0;

    // Coins created by a transaction carry a storage rebate. The bug needs one: with a rebate
    // of 0, storage runs out of gas on both paths.
    gas = test_cluster.wallet.get_object_ref(gas.0).await.unwrap();
    let mut split_builder = test_cluster
        .test_transaction_builder_with_gas_object(sender, gas)
        .await;
    split_builder
        .ptb_builder_mut()
        .pay_sui(vec![sender; count], vec![1_000_000_000; count])
        .unwrap();
    let split_tx = split_builder.build();
    let effects = test_cluster
        .sign_and_execute_transaction(&split_tx)
        .await
        .effects;
    let coins: Vec<_> = effects
        .created()
        .into_iter()
        .map(|(object_ref, _)| object_ref)
        .collect();
    assert_eq!(coins.len(), count);

    let compiled_package = BuildConfig::new_for_testing()
        .build_async(&path)
        .await
        .unwrap();
    let epoch = test_cluster
        .fullnode_handle
        .sui_node
        .with(|node| node.state().epoch_store_for_testing().epoch());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let price = 100_000;
    let budget = 1_000 * price + price - 1;
    let mut txs = Vec::with_capacity(count);
    for coin in coins {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.obj(ObjectArg::ImmOrOwnedObject(big)).unwrap();
        let cap = builder.publish_upgradeable(
            compiled_package.get_package_bytes(false),
            compiled_package.get_dependency_storage_package_ids(),
        );
        builder.transfer_arg(sender, cap);
        let mut tx_data =
            TransactionData::new_programmable(sender, vec![coin], builder.finish(), budget, price);
        *tx_data.expiration_mut_for_testing() = TransactionExpiration::ValidDuring {
            min_epoch: Some(epoch),
            max_epoch: Some(epoch),
            min_timestamp: None,
            max_timestamp: Some(now_secs - 2),
            chain: test_cluster.get_chain_identifier(),
            nonce: 0,
        };
        txs.push(test_cluster.sign_transaction(&tx_data).await);
    }

    let results = future::join_all(txs.into_iter().map(|tx| {
        let test_cluster = &test_cluster;
        async move {
            let digest = *tx.digest();
            let (effects, _) = test_cluster
                .execute_transaction_return_raw_effects(tx)
                .await
                .unwrap();
            (digest, effects)
        }
    }))
    .await;

    let mut split = 0;
    for (digest, validator_effects) in results {
        info!(
            "status {:?} gas {:?}",
            validator_effects.status(),
            validator_effects.gas_cost_summary()
        );
        assert!(matches!(
            validator_effects.status(),
            ExecutionStatus::Failure(ExecutionFailure {
                error: ExecutionErrorKind::InsufficientGas,
                ..
            })
        ));
        // On the validator the transaction expired, so the publish charge, which exceeds the
        // budget, was skipped.
        assert!(validator_effects.gas_cost_summary().computation_cost < budget);

        let fullnode_effects = test_cluster
            .fullnode_handle
            .sui_node
            .with_async(|node| async move {
                node.state()
                    .get_transaction_cache_reader()
                    .notify_read_executed_effects("test", &[digest])
                    .await
                    .pop()
                    .unwrap()
            })
            .await;
        assert_eq!(fullnode_effects.digest(), validator_effects.digest());

        let follows_prologue_in_checkpoint = test_cluster.fullnode_handle.sui_node.with(|node| {
            let state = node.state();
            let checkpoint = state
                .get_transaction_checkpoint_for_tests(&digest, &state.epoch_store_for_testing())
                .unwrap()
                .unwrap();
            let preceding: Vec<_> = state
                .get_checkpoint_store()
                .get_checkpoint_contents(&checkpoint.content_digest)
                .unwrap()
                .unwrap()
                .iter()
                .map(|digests| digests.transaction)
                .take_while(|tx_digest| *tx_digest != digest)
                .collect();
            state
                .get_transaction_cache_reader()
                .multi_get_transaction_blocks(&preceding)
                .into_iter()
                .any(|tx| {
                    tx.unwrap()
                        .transaction_data()
                        .kind()
                        .consensus_commit_prologue_timestamp_ms()
                        .is_some()
                })
        });
        if !follows_prologue_in_checkpoint {
            split += 1;
        }
    }
    split
}
