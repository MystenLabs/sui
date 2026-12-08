// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use futures::future::join_all;
use move_core_types::ident_str;
use move_core_types::language_storage::{StructTag, TypeTag};
use mysten_common::ZipDebugEqIteratorExt;
use prometheus::Registry;
use std::path::PathBuf;
use std::sync::Arc;
use sui_core::authority::AuthorityState;
use sui_core::authority::shared_object_congestion_tracker::SharedObjectCongestionTracker;
use sui_macros::{clear_fail_point, register_fail_point_arg, sim_test};
use sui_protocol_config::ExecutionTimeEstimateParams;
use sui_rpc::field::{FieldMask, FieldMaskUtil};
use sui_rpc::proto::sui::rpc::v2::ledger_service_client::LedgerServiceClient;
use sui_rpc::proto::sui::rpc::v2::state_service_client::StateServiceClient;
use sui_rpc::proto::sui::rpc::v2::{GetObjectRequest, ListOwnedObjectsRequest};
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::accumulator_root::EmptyUnsettledObjectFunds;
use sui_types::balance::Balance;
use sui_types::base_types::{
    FullObjectRef, ObjectID, ObjectRef, SequenceNumber, SuiAddress, SystemObjectVersions,
};
use sui_types::coin::Coin;
use sui_types::coin_regulation::coin_type_name;
use sui_types::digests::TransactionDigest;
use sui_types::effects::{
    AccumulatorOperation, AccumulatorValue, InputConsensusObject, TransactionEffects,
    TransactionEffectsAPI,
};
use sui_types::error::{SuiError, SuiErrorKind, UserInputError};
use sui_types::execution_params::ExecutionOrEarlyError;
use sui_types::execution_status::{CongestedObjects, ExecutionErrorKind, ExecutionStatus};
use sui_types::gas_coin::GAS;
use sui_types::messages_grpc::{
    RawSubmitTxRequest, SubmitTxResult, SubmitTxType, WaitForEffectsRequest, WaitForEffectsResponse,
};
use sui_types::metrics::ExecutionMetrics;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::supported_protocol_versions::SupportedProtocolVersions;
use sui_types::transaction::{
    Argument, CallArg, CheckedInputObjects, Command, FundsWithdrawalArg, InputObjectKind,
    InputObjects, ObjectArg, ObjectReadResult, ObjectReadResultKind, SharedObjectMutability,
    Transaction, TransactionData, TransactionDataAPI,
};
use sui_types::transaction_executor::TransactionChecks;
use sui_types::{
    SUI_COIN_REGISTRY_OBJECT_ID, SUI_DENY_LIST_OBJECT_ID, SUI_FRAMEWORK_ADDRESS,
    SUI_FRAMEWORK_PACKAGE_ID, SUI_FREEZE_LIST_OBJECT_ID,
};
use test_cluster::addr_balance_test_env::{TestEnv, TestEnvBuilder, get_balance};
use test_cluster::{TestCluster, TestClusterBuilder};
use tonic::IntoRequest;

/// The FreezeList must be created by the end-of-epoch transaction when a chain upgrades to
/// protocol version 146, since only freshly-created networks get it at genesis.
#[sim_test]
async fn test_create_freeze_list_object_at_upgrade() {
    let test_cluster = TestClusterBuilder::new()
        .with_protocol_version(145.into())
        .with_epoch_duration_ms(10000)
        .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(145, 146))
        .build()
        .await;

    let handles = test_cluster.all_node_handles();

    for h in &handles {
        h.with(|node| {
            assert!(
                node.state()
                    .get_object_cache_reader()
                    .get_latest_object_ref_or_tombstone(SUI_FREEZE_LIST_OBJECT_ID)
                    .is_none()
            );
        });
    }

    test_cluster.wait_for_protocol_version(146.into()).await;
    // The upgrade completes in epoch 1, whose end-of-epoch transaction creates the FreezeList.
    test_cluster.wait_for_epoch_all_nodes(2).await;

    for h in &handles {
        h.with(|node| {
            let state = node.state();
            let freeze_list = state
                .get_object_cache_reader()
                .get_object(&SUI_FREEZE_LIST_OBJECT_ID)
                .expect("freeze list object should exist");
            let Owner::Shared {
                initial_shared_version,
            } = freeze_list.owner
            else {
                panic!("the freeze list must be shared");
            };
            assert_eq!(
                state
                    .epoch_store_for_testing()
                    .epoch_start_config()
                    .freeze_list_obj_initial_shared_version(),
                Some(initial_shared_version),
            );
        });
    }
}

/// A frozen sender and a paused coin are rejected when the validator signs, before consensus.
#[sim_test]
async fn test_signing_rejects_frozen_sender_and_paused_coin() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let user = env.env.get_sender(1);
    env.transfer_coin(issuer, env.coins[0], user).await;

    env.regulate("freeze_address", Some(user)).await;
    let tx = env.transfer_coin_tx(user, env.coins[0], issuer).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::AddressDeniedForCoin {
            address: user,
            coin_type: env.coin_type_name(),
        }
    );
    env.env.transfer_sui(user, issuer, 1).await;

    env.regulate("enable_global_pause", None).await;
    let tx = env.transfer_coin_tx(issuer, env.coins[1], user).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::CoinTypeGlobalPause {
            coin_type: env.coin_type_name(),
        }
    );

    env.regulate("disable_global_pause", None).await;
    env.regulate("unfreeze_address", Some(user)).await;
    env.transfer_coin(user, env.coins[0], issuer).await;
}

/// One soft bundle puts a transfer, a freeze of its recipient, and a second transfer into one
/// consensus commit. The transfers read the FreezeList implicitly at the versions before and
/// after the freeze's explicit mutable use, and every node reproduces the validators' effects.
#[sim_test]
async fn test_freeze_visible_to_later_transaction_in_same_commit() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let sender = env.env.get_sender(1);
    let recipient = env.env.get_sender(2);
    env.transfer_coin(issuer, env.coins[0], sender).await;
    env.transfer_coin(issuer, env.coins[1], sender).await;

    let sender_gas = env.env.get_gas_for_sender(sender);
    let before = env
        .transfer_coin_tx_with_gas(sender, env.coins[0], recipient, sender_gas[0])
        .await;
    let freeze = env.regulation_tx("freeze_address", Some(recipient)).await;
    let after = env
        .transfer_coin_tx_with_gas(sender, env.coins[1], recipient, sender_gas[1])
        .await;
    let results = env
        .env
        .cluster
        .sign_and_execute_txns_in_soft_bundle(&[before, freeze, after])
        .await
        .unwrap();
    let [(before, before_fx), (freeze, freeze_fx), (after, after_fx)] = results.as_slice() else {
        panic!("expected three results, got {results:?}");
    };

    assert!(before_fx.status().is_ok(), "{:?}", before_fx.status());
    assert!(freeze_fx.status().is_ok(), "{:?}", freeze_fx.status());
    assert_eq!(
        execution_error(after_fx),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: recipient,
            coin_type: env.coin_type_name(),
        },
    );

    let Some(InputConsensusObject::ReadOnly((_, before_version, _))) =
        freeze_list_access(before_fx)
    else {
        panic!("{before}: expected an implicit FreezeList read");
    };
    let Some(InputConsensusObject::Mutate((_, freeze_input_version, _))) =
        freeze_list_access(freeze_fx)
    else {
        panic!("{freeze}: expected a mutable FreezeList input");
    };
    let Some(InputConsensusObject::ReadOnly((_, after_version, _))) = freeze_list_access(after_fx)
    else {
        panic!("{after}: expected an implicit FreezeList read");
    };
    assert_eq!(before_version, freeze_input_version);
    assert_eq!(after_version, freeze_fx.lamport_version());

    let digests = [*before, *freeze, *after];
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&digests)
        .await;
    assert_in_one_commit(&env.env.cluster.fullnode_handle.sui_node.state(), &digests);
    assert_effects_match_on_all_nodes(&env.env, &[before_fx, freeze_fx, after_fx]);
}

/// A freeze of a sender, and then a pause, each share a commit with a later use of the coin that
/// the validators signed before the freeze or pause executed. Execution reads the FreezeList after
/// the freeze or pause and fails the use.
#[sim_test]
async fn test_freeze_and_pause_between_signing_and_execution() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let user = env.env.get_sender(2);
    env.transfer_coin(issuer, env.coins[0], frozen).await;
    env.transfer_coin(issuer, env.coins[1], user).await;

    let cases = [
        (
            "freeze_address",
            Some(frozen),
            frozen,
            env.coins[0],
            ExecutionErrorKind::AddressDeniedForCoin {
                address: frozen,
                coin_type: env.coin_type_name(),
            },
        ),
        (
            "enable_global_pause",
            None,
            user,
            env.coins[1],
            ExecutionErrorKind::CoinTypeGlobalPause {
                coin_type: env.coin_type_name(),
            },
        ),
    ];
    for (function, addr, spender, coin, expected) in cases {
        let txs = [
            env.regulation_tx(function, addr).await,
            env.transfer_coin_tx(spender, coin, issuer).await,
        ];
        let [regulate_fx, spend_fx] = execute_in_one_commit(&env, txs).await;
        assert!(regulate_fx.status().is_ok(), "{:?}", regulate_fx.status());
        assert_eq!(execution_error(&spend_fx), expected);
        assert_eq!(
            freeze_list_access(&spend_fx).map(|o| o.id_and_version().1),
            Some(regulate_fx.lamport_version())
        );
        env.env.update_all_gas().await;
    }
}

/// A freeze cancelled for congestion on the FreezeList shares a commit with transfers that read the
/// FreezeList. The transfers read the version before the commit, which has the earlier freeze and
/// not the cancelled one, and every node produces the same effects.
#[sim_test]
async fn test_freeze_cancelled_for_congestion() {
    let builder = TestEnvBuilder::new()
        .with_num_validators(4)
        .with_proto_override_cb(Box::new(|_, mut config| {
            config.set_max_deferral_rounds_for_congestion_control_for_testing(0);
            config
        }))
        .with_test_cluster_builder_cb(Box::new(|builder| builder.disable_fullnode_pruning()));
    let mut env = RegulatedCoinEnv::build(builder).await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let unfrozen = env.env.get_sender(2);
    env.transfer_coin(issuer, env.coins[1], unfrozen).await;
    let (_, freeze_fx) = env.regulate("freeze_address", Some(frozen)).await;
    let version = freeze_fx.lamport_version();

    let issuer_gas = env.env.get_gas_for_sender(issuer)[1];
    let txs = [
        env.regulation_tx("freeze_address", Some(unfrozen)).await,
        env.transfer_coin_tx(unfrozen, env.coins[1], issuer).await,
        env.transfer_coin_tx_with_gas(issuer, env.coins[0], frozen, issuer_gas)
            .await,
    ];
    // With no deferral allowed, any FreezeList debt over the zero default budget cancels a
    // transaction that declares it.
    register_fail_point_arg("initial_congestion_tracker", || {
        Some(SharedObjectCongestionTracker::new(
            [(SUI_FREEZE_LIST_OBJECT_ID, 1)],
            ExecutionTimeEstimateParams::default(),
            false,
            false,
        ))
    });
    let [cancelled_fx, unfrozen_fx, frozen_fx] = execute_in_one_commit(&env, txs).await;
    clear_fail_point("initial_congestion_tracker");

    assert_eq!(
        execution_error(&cancelled_fx),
        ExecutionErrorKind::ExecutionCancelledDueToSharedObjectCongestion {
            congested_objects: CongestedObjects(vec![SUI_FREEZE_LIST_OBJECT_ID]),
        }
    );
    assert_eq!(
        freeze_list_access(&cancelled_fx),
        Some(InputConsensusObject::Cancelled(
            SUI_FREEZE_LIST_OBJECT_ID,
            SequenceNumber::CONGESTED
        ))
    );
    assert!(unfrozen_fx.status().is_ok(), "{:?}", unfrozen_fx.status());
    assert_eq!(
        execution_error(&frozen_fx),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: frozen,
            coin_type: env.coin_type_name(),
        }
    );
    for effects in [&unfrozen_fx, &frozen_fx] {
        let Some(InputConsensusObject::ReadOnly((_, read_version, _))) =
            freeze_list_access(effects)
        else {
            panic!("expected an implicit FreezeList read: {effects:?}");
        };
        assert_eq!(read_version, version);
    }
    assert_eq!(env.object_ref(SUI_FREEZE_LIST_OBJECT_ID).await.1, version);
}

/// Executions pinned to an earlier FreezeList version never observe later freezes or
/// unfreezes, both when re-executed against a store that already holds the later state and
/// when a new fullnode replays every checkpoint.
#[sim_test]
async fn test_historical_reads_ignore_later_changes() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let sender = env.env.get_sender(1);
    let recipient = env.env.get_sender(2);
    env.transfer_coin(issuer, env.coins[0], sender).await;
    env.transfer_coin(issuer, env.coins[1], sender).await;

    let (passed, passed_fx) = env
        .execute(env.transfer_coin_tx(sender, env.coins[0], recipient).await)
        .await;
    assert!(passed_fx.status().is_ok(), "{:?}", passed_fx.status());
    env.regulate("freeze_address", Some(recipient)).await;
    let (failed, failed_fx) = env
        .execute(env.transfer_coin_tx(sender, env.coins[1], recipient).await)
        .await;
    assert_eq!(
        execution_error(&failed_fx),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: recipient,
            coin_type: env.coin_type_name(),
        }
    );

    // Invert the state both transactions saw: the sender becomes frozen, the recipient not.
    env.regulate("unfreeze_address", Some(recipient)).await;
    env.regulate("freeze_address", Some(sender)).await;

    let fullnode = env.env.cluster.fullnode_handle.sui_node.state();
    for (digest, effects) in [(passed, &passed_fx), (failed, &failed_fx)] {
        assert_eq!(&reexecute(&fullnode, &digest), effects);
    }

    let new_fullnode = env.env.cluster.spawn_new_fullnode().await;
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[passed, failed])
        .await;
    new_fullnode.sui_node.with(|node| {
        let cache = node.state().get_transaction_cache_reader().clone();
        assert_eq!(cache.get_executed_effects(&passed).unwrap(), passed_fx);
        assert_eq!(cache.get_executed_effects(&failed).unwrap(), failed_fx);
    });
}

/// Simulation, with and without transaction checks, reads the FreezeList at the fullnode's
/// latest version. Without checks, balances are not tracked, so freezes are not enforced.
#[sim_test]
async fn test_simulation_reads_latest_state() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let recipient = env.env.get_sender(1);
    let tx = env.transfer_coin_tx(issuer, env.coins[0], recipient).await;

    let (freeze, freeze_fx) = env.regulate("freeze_address", Some(recipient)).await;
    env.env.cluster.wait_for_tx_settlement(&[freeze]).await;
    let checked = env.simulate(tx.clone(), TransactionChecks::Enabled);
    assert_eq!(
        execution_error(&checked),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: recipient,
            coin_type: env.coin_type_name(),
        },
    );
    let unchecked = env.simulate(tx.clone(), TransactionChecks::Disabled);
    assert!(unchecked.status().is_ok(), "{:?}", unchecked.status());
    for effects in [checked, unchecked] {
        assert_eq!(
            freeze_list_access(&effects).map(|o| o.id_and_version().1),
            Some(freeze_fx.lamport_version())
        );
    }

    let (unfreeze, unfreeze_fx) = env.regulate("unfreeze_address", Some(recipient)).await;
    env.env.cluster.wait_for_tx_settlement(&[unfreeze]).await;
    for checks in [TransactionChecks::Enabled, TransactionChecks::Disabled] {
        let effects = env.simulate(tx.clone(), checks);
        assert!(
            effects.status().is_ok(),
            "{checks:?}: {:?}",
            effects.status()
        );
        assert_eq!(
            freeze_list_access(&effects).map(|o| o.id_and_version().1),
            Some(unfreeze_fx.lamport_version())
        );
    }
}

/// Migration replaces the DenyCapV2 with a ComplianceCap at the same ID, which the fullnode's
/// object reads and owner index report under the new type, and freezes only the listed denied
/// addresses.
#[sim_test]
async fn test_migration_end_to_end() {
    let mut env = RegulatedCoinEnv::new().await;
    let issuer = env.issuer;
    let listed = env.env.get_sender(1);
    let omitted = env.env.get_sender(2);
    for addr in [listed, omitted] {
        env.legacy_deny(addr).await;
    }

    let deny_cap = env.object(env.cap).await;
    assert!(deny_cap.type_().unwrap().is_coin_deny_cap_v2());
    let migrate_fx = env.migrate(vec![listed]).await;
    assert!(
        migrate_fx
            .mutated()
            .iter()
            .any(|((id, version, _), owner)| *id == env.cap
                && *version == migrate_fx.lamport_version()
                && *owner == Owner::AddressOwner(issuer))
    );
    assert!(migrate_fx.created().iter().all(|(r, _)| r.0 != env.cap));
    assert!(migrate_fx.deleted().iter().all(|r| r.0 != env.cap));
    assert!(
        migrate_fx
            .modified_at_versions()
            .contains(&(env.cap, deny_cap.version()))
    );

    let compliance_cap_type = StructTag {
        address: SUI_FRAMEWORK_ADDRESS,
        module: ident_str!("coin_regulation").to_owned(),
        name: ident_str!("ComplianceCap").to_owned(),
        type_params: vec![env.coin_type.clone()],
    };
    let compliance_cap = env.object(env.cap).await;
    assert_eq!(
        compliance_cap.struct_tag().unwrap(),
        compliance_cap_type.clone()
    );

    let channel = tonic::transport::Channel::from_shared(env.env.cluster.rpc_url().to_owned())
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut ledger = LedgerServiceClient::new(channel.clone());
    let mut state = StateServiceClient::new(channel);
    let cap_id = env.cap.to_canonical_string(true);
    for (version, expected) in [
        (None, compliance_cap_type.clone()),
        (
            Some(deny_cap.version()),
            deny_cap.struct_tag().unwrap().clone(),
        ),
    ] {
        let object = ledger
            .get_object({
                let mut message = GetObjectRequest::default();
                message.object_id = Some(cap_id.clone());
                message.version = version.map(|v| v.value());
                message.read_mask = Some(FieldMask::from_paths(["object_type"]));
                message
            })
            .await
            .unwrap()
            .into_inner()
            .object
            .unwrap();
        assert_eq!(
            object.object_type().parse::<StructTag>().unwrap(),
            expected,
            "{version:?}"
        );
    }
    for (object_type, listed) in [
        ("0x2::coin_regulation::ComplianceCap", true),
        ("0x2::coin::DenyCapV2", false),
    ] {
        let objects = state
            .list_owned_objects({
                let mut message = ListOwnedObjectsRequest::default();
                message.owner = Some(issuer.to_string());
                message.object_type = Some(object_type.to_owned());
                message
            })
            .await
            .unwrap()
            .into_inner()
            .objects;
        assert_eq!(
            objects.iter().any(|o| o.object_id() == cap_id),
            listed,
            "{object_type}"
        );
    }

    // The legacy deny list is ignored after migration, so only the listed address is frozen.
    let (_, effects) = env
        .execute(env.transfer_coin_tx(issuer, env.coins[0], listed).await)
        .await;
    assert_eq!(
        execution_error(&effects),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: listed,
            coin_type: env.coin_type_name(),
        },
    );
    let (_, effects) = env
        .execute(env.transfer_coin_tx(issuer, env.coins[1], omitted).await)
        .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}

/// A chain upgrades from protocol version 145 to 146, which enables coin regulation. In the
/// upgrade epoch the FreezeList does not exist yet, so the legacy deny list decides, every node
/// agrees on the effects, and no effects list the FreezeList. Once it exists, a freeze is enforced.
#[sim_test]
async fn test_regulated_coin_in_upgrade_epoch() {
    let builder = TestEnvBuilder::new()
        .with_num_validators(4)
        .with_test_cluster_builder_cb(Box::new(|builder| {
            builder
                .with_protocol_version(145.into())
                .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                    145, 146,
                ))
                .disable_fullnode_pruning()
        }));
    let mut env = RegulatedCoinEnv::build(builder).await;
    let issuer = env.issuer;
    let denied = env.env.get_sender(1);
    let clean = env.env.get_sender(2);
    let denied_in_upgrade_epoch = env.env.get_sender(3);
    let frozen = env.env.get_sender(4);
    let coin_type_name = env.coin_type_name();
    let denied_for_coin = |address| ExecutionErrorKind::AddressDeniedForCoin {
        address,
        coin_type: coin_type_name.clone(),
    };

    assert_epoch_state(&env.env, 0, 145, false);
    env.transfer_coin(issuer, env.coins[0], denied).await;
    env.legacy_deny(denied).await;

    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;
    assert_epoch_state(&env.env, 1, 146, false);

    let mut upgrade_epoch_fx = vec![];
    let tx = env
        .env
        .tx_builder(clean)
        .transfer_sui(Some(1), issuer)
        .build();
    upgrade_epoch_fx.push(env.execute_ok(tx).await.1);

    for (coin, recipient) in [(env.coins[1], clean), (env.coins[2], frozen)] {
        let tx = env.transfer_coin_tx(issuer, coin, recipient).await;
        upgrade_epoch_fx.push(env.execute_ok(tx).await.1);
    }

    // The legacy deny list still decides, at execution and at signing.
    let tx = env.transfer_coin_tx(issuer, env.coins[3], denied).await;
    let (_, effects) = env.execute(tx).await;
    assert_eq!(execution_error(&effects), denied_for_coin(denied));
    upgrade_epoch_fx.push(effects);
    let tx = env.transfer_coin_tx(denied, env.coins[0], issuer).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::AddressDeniedForCoin {
            address: denied,
            coin_type: coin_type_name.clone(),
        }
    );

    // The same through address balances: a deposit, then a declared withdrawal.
    let (_, effects) = env.send_funds(env.coins[4], clean).await;
    upgrade_epoch_fx.push(effects);
    let gas = env.env.get_gas_for_sender(clean)[0];
    let tx = env.send_balance_tx(env.coin_type.clone(), clean, 40, issuer, gas);
    let (withdraw, effects) = env.execute_ok(tx).await;
    assert_balance_writes(
        &effects,
        &env.coin_type,
        &[
            (clean, AccumulatorOperation::Split, 40),
            (issuer, AccumulatorOperation::Merge, 40),
        ],
    );
    upgrade_epoch_fx.push(effects);
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[withdraw])
        .await;
    let gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env.send_balance_tx(env.coin_type.clone(), issuer, 40, denied, gas);
    let (_, effects) = env.execute(tx).await;
    assert_eq!(execution_error(&effects), denied_for_coin(denied));
    upgrade_epoch_fx.push(effects);

    let (_, effects) = env.legacy_deny(denied_in_upgrade_epoch).await;
    upgrade_epoch_fx.push(effects);

    let digests: Vec<_> = upgrade_epoch_fx
        .iter()
        .map(|fx| *fx.transaction_digest())
        .collect();
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&digests)
        .await;
    assert_effects_match_on_all_nodes(&env.env, &upgrade_epoch_fx.iter().collect::<Vec<_>>());
    for effects in &upgrade_epoch_fx {
        let digest = effects.transaction_digest();
        assert_eq!(effects.executed_epoch(), 1, "{digest}");
        assert!(!lists_freeze_list(effects), "{digest} lists the FreezeList");
    }
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(clean, COIN_VALUE - 40), (issuer, 40)],
    );
    assert_epoch_state(&env.env, 1, 146, false);

    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;
    assert_epoch_state(&env.env, 2, 146, true);

    // The deny list entry written in the upgrade epoch is in force.
    let tx = env
        .transfer_coin_tx(issuer, env.coins[3], denied_in_upgrade_epoch)
        .await;
    let (_, effects) = env.execute(tx).await;
    assert_eq!(
        execution_error(&effects),
        denied_for_coin(denied_in_upgrade_epoch)
    );

    env.migrate(vec![]).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let tx = env.transfer_coin_tx(issuer, env.coins[3], frozen).await;
    let (_, effects) = env.execute(tx).await;
    assert_eq!(execution_error(&effects), denied_for_coin(frozen));
    assert!(matches!(
        freeze_list_access(&effects),
        Some(InputConsensusObject::ReadOnly(_))
    ));
    let tx = env.transfer_coin_tx(frozen, env.coins[2], issuer).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::AddressDeniedForCoin {
            address: frozen,
            coin_type: coin_type_name.clone(),
        }
    );
    // Migration with an empty address list drops the legacy entries.
    for (coin, recipient) in [(env.coins[3], clean), (env.coins[5], denied)] {
        let tx = env.transfer_coin_tx(issuer, coin, recipient).await;
        env.execute_ok(tx).await;
    }
}

/// Signing rejects a `FrozenAddress` withdrawal in the freeze epoch. In a later epoch the issuer
/// seizes part of the frozen address's balance, and every node settles the same balances.
#[sim_test]
async fn test_seize_address_balance() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    env.send_funds(env.coins[0], frozen).await;
    let (_, freeze_fx) = env.regulate("freeze_address", Some(frozen)).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;

    let tx = env
        .seize_balance_tx(frozen, 400, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: format!(
                "Seize auth {seize_auth} is for a freeze in epoch {}, so it cannot be used before \
                 a later epoch",
                freeze_fx.executed_epoch()
            ),
        }
    );

    env.env.cluster.trigger_reconfiguration().await;
    let tx = env
        .seize_balance_tx(frozen, 400, env.coin_type.clone(), seize_auth)
        .await;
    let (digest, effects) = env.execute_ok(tx).await;
    let balance_type = Balance::type_tag(env.coin_type.clone());
    let mut writes: Vec<_> = effects
        .accumulator_events()
        .into_iter()
        .map(|event| {
            assert_eq!(event.write.address.ty, balance_type);
            (
                event.write.address.address,
                event.write.operation,
                event.write.value,
            )
        })
        .collect();
    writes.sort_by_key(|(address, _, _)| *address != frozen);
    assert_eq!(
        writes,
        vec![
            (
                frozen,
                AccumulatorOperation::Split,
                AccumulatorValue::Integer(400)
            ),
            (
                issuer,
                AccumulatorOperation::Merge,
                AccumulatorValue::Integer(400)
            ),
        ]
    );

    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[digest])
        .await;
    assert_effects_match_on_all_nodes(&env.env, &[&effects]);
    assert_balances_on_all_nodes(&env.env, &env.coin_type, &[(frozen, 600), (issuer, 400)]);
}

/// Signing rejects a `FrozenAddress` withdrawal whose `SeizeAuth` names another coin type or
/// another frozen address.
#[sim_test]
async fn test_signing_rejects_mismatched_seize_auth() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let other = env.env.get_sender(2);
    // Balance sufficiency is checked before the SeizeAuth, so each named balance must exist.
    env.env.fund_one_address_balance(frozen, 1_000).await;
    env.send_funds(env.coins[0], other).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;

    let tx = env
        .seize_balance_tx(frozen, 100, GAS::type_tag(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: format!(
                "Seize auth {seize_auth} is for {}, not {}",
                env.coin_type,
                GAS::type_tag()
            ),
        }
    );

    let tx = env
        .seize_balance_tx(other, 100, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: format!("Seize auth {seize_auth} is for {frozen}, not {other}"),
        }
    );
}

/// Simulation, with and without transaction checks, applies the signing rules for a
/// `FrozenAddress` withdrawal.
#[sim_test]
async fn test_simulate_checks_seize_auth() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let other = env.env.get_sender(2);
    env.send_funds(env.coins[0], frozen).await;
    env.send_funds(env.coins[1], other).await;
    let (_, freeze_fx) = env.regulate("freeze_address", Some(frozen)).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;
    let all_checks = [TransactionChecks::Enabled, TransactionChecks::Disabled];

    for checks in all_checks {
        let tx = env
            .seize_balance_tx(frozen, 400, env.coin_type.clone(), seize_auth)
            .await;
        let err = env.try_simulate(tx, checks).unwrap_err();
        assert_eq!(
            user_input_error(err),
            UserInputError::InvalidWithdrawReservation {
                error: format!(
                    "Seize auth {seize_auth} is for a freeze in epoch {}, so it cannot be used \
                     before a later epoch",
                    freeze_fx.executed_epoch()
                ),
            },
            "{checks:?}"
        );
    }

    env.env.cluster.trigger_reconfiguration().await;
    for checks in all_checks {
        let tx = env
            .seize_balance_tx(other, 400, env.coin_type.clone(), seize_auth)
            .await;
        let err = env.try_simulate(tx, checks).unwrap_err();
        assert_eq!(
            user_input_error(err),
            UserInputError::InvalidWithdrawReservation {
                error: format!("Seize auth {seize_auth} is for {frozen}, not {other}"),
            },
            "{checks:?}"
        );
        let tx = env
            .seize_balance_tx(frozen, 400, env.coin_type.clone(), seize_auth)
            .await;
        let effects = env.simulate(tx, checks);
        assert!(
            effects.status().is_ok(),
            "{checks:?}: {:?}",
            effects.status()
        );
    }
}

/// The issuer splits from a frozen owner's coin with a `SeizeAuth` in an epoch after the freeze,
/// then transfers the coin to itself.
#[sim_test]
async fn test_seize_coin() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let coin = env.coins[0];
    env.transfer_coin(issuer, coin, frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;

    let issuer_gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env
        .split_coin_tx(issuer, coin, 400, Some(seize_auth), issuer_gas)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert!(
        matches!(
            user_input_error(err),
            UserInputError::IncorrectUserSignature { .. }
        ),
        "a SeizeAuth authorizes nothing in the freeze epoch"
    );

    env.env.cluster.trigger_reconfiguration().await;
    let issuer_gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env.split_coin_tx(issuer, coin, 400, None, issuer_gas).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert!(
        matches!(
            user_input_error(err),
            UserInputError::IncorrectUserSignature { .. }
        ),
        "a coin of another owner needs a SeizeAuth"
    );

    let issuer_gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env
        .split_coin_tx(issuer, coin, 400, Some(seize_auth), issuer_gas)
        .await;
    let (split, split_fx) = env.execute_ok(tx).await;
    let [((seized, _, _), Owner::AddressOwner(owner))] = split_fx.created()[..] else {
        panic!("expected one coin created for the issuer: {split_fx:?}");
    };
    assert_eq!(owner, issuer);
    assert_eq!(env.env.get_coin_balance(seized).await, 400);
    assert_coin(&env, coin, frozen, 600).await;

    let tx = env.seize_transfer_tx(coin, seize_auth, issuer).await;
    let (transfer, transfer_fx) = env.execute_ok(tx).await;
    assert_coin(&env, coin, issuer, 600).await;

    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[split, transfer])
        .await;
    assert_effects_match_on_all_nodes(&env.env, &[&split_fx, &transfer_fx]);
}

/// The frozen owner cannot use its coin, even with a `SeizeAuth` of its own. Two `SeizeAuth`
/// holders use the same version of the owner's coin in one soft bundle: whichever is sequenced
/// first executes, and every validator rejects the other with an owned-object lock conflict.
#[sim_test]
async fn test_seize_auth_holders_contend_for_coin() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let other = env.env.get_sender(2);
    for coin in [env.coins[0], env.coins[1]] {
        env.transfer_coin(issuer, coin, frozen).await;
    }
    env.regulate("freeze_address", Some(frozen)).await;
    let issuer_auth = env.issue_seize_auth(frozen, issuer).await;
    let other_auth = env.issue_seize_auth(frozen, other).await;
    let owner_auth = env.issue_seize_auth(frozen, frozen).await;
    env.env.cluster.trigger_reconfiguration().await;

    for seize_auth in [None, Some(owner_auth)] {
        let frozen_gas = env.env.get_gas_for_sender(frozen)[0];
        let tx = env
            .split_coin_tx(frozen, env.coins[0], 100, seize_auth, frozen_gas)
            .await;
        let err = env.env.exec_tx_directly(tx).await.unwrap_err();
        assert_eq!(
            user_input_error(err),
            UserInputError::AddressDeniedForCoin {
                address: frozen,
                coin_type: env.coin_type_name(),
            }
        );
    }

    for (coin, issuer_first) in [(env.coins[0], true), (env.coins[1], false)] {
        let coin_ref = env.object_ref(coin).await;
        let issuer_gas = env.env.get_gas_for_sender(issuer)[0];
        let other_gas = env.env.get_gas_for_sender(other)[0];
        let issuer_tx = env
            .split_coin_tx(issuer, coin, 100, Some(issuer_auth), issuer_gas)
            .await;
        let other_tx = env
            .split_coin_tx(other, coin, 100, Some(other_auth), other_gas)
            .await;
        let (first, second) = if issuer_first {
            (issuer_tx, other_tx)
        } else {
            (other_tx, issuer_tx)
        };
        let wallet = &env.env.cluster.wallet;
        let txs = [
            wallet.sign_transaction(&first).await,
            wallet.sign_transaction(&second).await,
        ];
        let (winner, loser) = (*txs[0].digest(), *txs[1].digest());

        let [winner_outcomes, loser_outcomes] =
            <[_; 2]>::try_from(soft_bundle_outcomes(&env.env.cluster, &txs).await).unwrap();
        let winner_fx: Vec<TransactionEffects> = winner_outcomes
            .into_iter()
            .map(|outcome| match outcome {
                WaitForEffectsResponse::Executed {
                    details: Some(details),
                    ..
                } => details.effects,
                other => panic!("{winner} was not executed: {other:?}"),
            })
            .collect();
        assert!(winner_fx[0].status().is_ok(), "{:?}", winner_fx[0].status());
        assert!(winner_fx.iter().all(|fx| *fx == winner_fx[0]));
        for outcome in loser_outcomes {
            let WaitForEffectsResponse::Rejected { error: Some(error) } = outcome else {
                panic!("{loser} was not rejected: {outcome:?}");
            };
            assert_eq!(
                error.into_inner(),
                SuiErrorKind::ObjectLockConflict {
                    obj_ref: coin_ref,
                    pending_transaction: winner,
                }
            );
        }

        env.env
            .cluster
            .wait_for_tx_settlement_all_nodes(&[winner])
            .await;
        assert_effects_match_on_all_nodes(&env.env, &[&winner_fx[0]]);
        for handle in env.env.cluster.all_node_handles() {
            handle.with(|node| {
                let cache = node.state().get_transaction_cache_reader().clone();
                assert!(cache.get_executed_effects(&loser).is_none(), "{loser}");
            });
        }
        assert_coin(&env, coin, frozen, COIN_VALUE - 100).await;
        env.env.update_all_gas().await;
    }
}

/// A `SeizeAuth` holder seizes a coin owned by a frozen object's address. Receiving inputs are not
/// locked, so a receive of the same coin version through the object in the same commit would
/// consume the coin twice. Signing rejects the receive with or without a `SeizeAuth` for the
/// object, and only the seize consumes the coin.
#[sim_test]
async fn test_seized_coin_cannot_be_received() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vault_id = env.new_vault().await;
    let vault = SuiAddress::from(vault_id);
    let coin = env.coins[0];
    env.transfer_coin(issuer, coin, vault).await;
    env.regulate("freeze_address", Some(vault)).await;
    let seize_auth = env.issue_seize_auth(vault, issuer).await;
    let receive_auth = env.issue_seize_auth(vault, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;

    let coin_ref = env.object_ref(coin).await;
    let gas = env.env.get_gas_for_sender(issuer);
    let tx = env
        .receive_coin_tx(vault_id, coin_ref, Some(receive_auth), gas[1])
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: "A transaction with a seize auth may not have Receiving inputs".to_owned(),
        }
    );
    let tx = env.receive_coin_tx(vault_id, coin_ref, None, gas[1]).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::AddressDeniedForCoin {
            address: vault,
            coin_type: env.coin_type_name(),
        }
    );

    let tx = env
        .split_coin_tx(issuer, coin, 100, Some(seize_auth), gas[0])
        .await;
    let (seize, seize_fx) = env.execute_ok(tx).await;
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[seize])
        .await;
    assert_effects_match_on_all_nodes(&env.env, &[&seize_fx]);
    assert_coin(&env, coin, vault, COIN_VALUE - 100).await;
}

/// The issuer seizes part of a frozen object account's balance in an epoch after the freeze,
/// and every node settles the same balances. The owner's runtime withdrawal from the frozen
/// vault fails.
#[sim_test]
async fn test_seize_object_account_balance() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vault_id = env.new_vault().await;
    let vault = SuiAddress::from(vault_id);
    env.send_funds(env.coins[0], vault).await;
    let (_, freeze_fx) = env.regulate("freeze_address", Some(vault)).await;
    let seize_auth = env.issue_seize_auth(vault, issuer).await;

    let tx = env
        .seize_balance_tx(vault, 40, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: format!(
                "Seize auth {seize_auth} is for a freeze in epoch {}, so it cannot be used before \
                 a later epoch",
                freeze_fx.executed_epoch()
            ),
        }
    );

    env.env.cluster.trigger_reconfiguration().await;
    let tx = env
        .seize_balance_tx(vault, 40, env.coin_type.clone(), seize_auth)
        .await;
    let (seize, seize_fx) = env.execute_ok(tx).await;
    assert_balance_writes(
        &seize_fx,
        &env.coin_type,
        &[
            (vault, AccumulatorOperation::Split, 40),
            (issuer, AccumulatorOperation::Merge, 40),
        ],
    );

    let gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env.withdraw_to_tx(vault_id, 10, issuer, gas).await;
    let (withdraw, withdraw_fx) = env.execute(tx).await;
    assert_eq!(
        execution_error(&withdraw_fx),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: vault,
            coin_type: env.coin_type_name(),
        }
    );

    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[seize, withdraw])
        .await;
    assert_effects_match_on_all_nodes(&env.env, &[&seize_fx, &withdraw_fx]);
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(vault, COIN_VALUE - 40), (issuer, 40)],
    );
}

/// A runtime withdrawal from a vault and the vault's freeze land in one commit, and the epoch
/// changes later. In the next epoch the seizable balance is what the withdrawal left.
#[sim_test]
async fn test_seize_object_account_after_withdrawal_in_freeze_epoch() {
    seize_after_withdrawal_in_freeze_epoch(false).await;
}

/// As `test_seize_object_account_after_withdrawal_in_freeze_epoch`, for a vault that was frozen
/// and unfrozen in an earlier epoch. The seize waits for the epoch after the refreeze.
#[sim_test]
async fn test_seize_wait_restarts_on_refreeze() {
    seize_after_withdrawal_in_freeze_epoch(true).await;
}

async fn seize_after_withdrawal_in_freeze_epoch(refreeze: bool) {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vault_id = env.new_vault().await;
    let vault = SuiAddress::from(vault_id);
    env.send_funds(env.coins[0], vault).await;
    if refreeze {
        env.regulate("freeze_address", Some(vault)).await;
        env.regulate("unfreeze_address", Some(vault)).await;
        env.env.cluster.trigger_reconfiguration().await;
        env.env.update_all_gas().await;
    }

    let gas = env.env.get_gas_for_sender(issuer);
    let withdraw = env.withdraw_to_tx(vault_id, 30, issuer, gas[0]).await;
    let freeze = env.freeze_and_issue_tx(vault, issuer, gas[1]).await;
    let results = env
        .env
        .cluster
        .sign_and_execute_txns_in_soft_bundle(&[withdraw, freeze])
        .await
        .unwrap();
    let [(withdraw, withdraw_fx), (freeze, freeze_fx)] = results.as_slice() else {
        panic!("expected two results, got {results:?}");
    };
    assert!(withdraw_fx.status().is_ok(), "{:?}", withdraw_fx.status());
    assert!(freeze_fx.status().is_ok(), "{:?}", freeze_fx.status());
    assert_in_one_commit(
        &env.env.cluster.fullnode_handle.sui_node.state(),
        &[*withdraw, *freeze],
    );
    let seize_auth = freeze_fx
        .created()
        .into_iter()
        .find(|(_, owner)| *owner == Owner::AddressOwner(issuer))
        .unwrap()
        .0
        .0;

    let left = COIN_VALUE - 30;
    env.env.update_all_gas().await;
    let tx = env
        .seize_balance_tx(vault, left, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: format!(
                "Seize auth {seize_auth} is for a freeze in epoch {}, so it cannot be used before \
                 a later epoch",
                freeze_fx.executed_epoch()
            ),
        }
    );

    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;

    let tx = env
        .seize_balance_tx(vault, COIN_VALUE, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    let UserInputError::InvalidWithdrawReservation { error } = user_input_error(err) else {
        panic!("expected an invalid withdraw reservation");
    };
    assert!(
        error.contains(&format!(
            "requires {COIN_VALUE} but only {left} is available"
        )),
        "{error}"
    );

    let tx = env
        .seize_balance_tx(vault, left, env.coin_type.clone(), seize_auth)
        .await;
    let (seize, seize_fx) = env.execute_ok(tx).await;
    // Only the seize: the other two were checkpointed in the previous epoch, and the wait reads
    // the current epoch's store.
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[seize])
        .await;
    assert_effects_match_on_all_nodes(&env.env, &[withdraw_fx, freeze_fx, &seize_fx]);
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(vault, 0), (issuer, COIN_VALUE)],
    );
}

/// Two seizes that together exceed a frozen address's balance land in one commit. The scheduler
/// admits the first and fails the second, and every node settles the remainder.
#[sim_test]
async fn test_two_seizes_in_one_commit_exceed_address_balance() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let frozen = env.env.get_sender(1);
    two_seizes_exceed_balance(env, frozen).await;
}

/// As `test_two_seizes_in_one_commit_exceed_address_balance`, from an object account.
#[sim_test]
async fn test_two_seizes_in_one_commit_exceed_object_balance() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let vault = SuiAddress::from(env.new_vault().await);
    two_seizes_exceed_balance(env, vault).await;
}

async fn two_seizes_exceed_balance(mut env: RegulatedCoinEnv, frozen: SuiAddress) {
    let issuer = env.issuer;
    let amount = COIN_VALUE * 3 / 5;
    env.send_funds(env.coins[0], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let first_auth = env.issue_seize_auth(frozen, issuer).await;
    let second_auth = env.issue_seize_auth(frozen, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;

    let gas = env.env.get_gas_for_sender(issuer);
    let coin_type = env.coin_type.clone();
    let first = env
        .seize_balance_tx_with_gas(frozen, amount, coin_type.clone(), first_auth, gas[0])
        .await;
    let second = env
        .seize_balance_tx_with_gas(frozen, amount, coin_type, second_auth, gas[1])
        .await;
    let wallet = &env.env.cluster.wallet;
    let txs = [
        wallet.sign_transaction(&first).await,
        wallet.sign_transaction(&second).await,
    ];
    let digests = [*txs[0].digest(), *txs[1].digest()];

    let [first_outcomes, second_outcomes] =
        <[_; 2]>::try_from(soft_bundle_outcomes(&env.env.cluster, &txs).await).unwrap();
    let first_fx = agreed_effects(&digests[0], &first_outcomes).unwrap();
    let second_fx = agreed_effects(&digests[1], &second_outcomes).unwrap();
    assert!(first_fx.status().is_ok(), "{:?}", first_fx.status());
    assert_balance_writes(
        &first_fx,
        &env.coin_type,
        &[
            (frozen, AccumulatorOperation::Split, amount),
            (issuer, AccumulatorOperation::Merge, amount),
        ],
    );
    assert_eq!(
        execution_error(&second_fx),
        ExecutionErrorKind::InsufficientFundsForWithdraw
    );
    assert_balance_writes(&second_fx, &env.coin_type, &[]);

    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&digests)
        .await;
    assert_in_one_commit(&env.env.cluster.fullnode_handle.sui_node.state(), &digests);
    assert_effects_match_on_all_nodes(&env.env, &[&first_fx, &second_fx]);
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(frozen, COIN_VALUE - amount), (issuer, amount)],
    );
}

/// One soft bundle holds a seize of a vault's whole balance that also destroys its `SeizeAuth`
/// and unfreezes the vault, followed by a runtime withdrawal from the vault. The unfreeze aborts
/// in the epoch of the destroy, so neither spends the balance. In the next epoch the vault is
/// unfrozen and its owner withdraws what the seize left. A new fullnode executes every one of
/// these transactions as the validators did.
#[sim_test]
async fn test_seize_unfreeze_then_object_withdrawal_in_one_commit() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vault_id = env.new_vault().await;
    let vault = SuiAddress::from(vault_id);
    env.send_funds(env.coins[0], vault).await;
    env.regulate("freeze_address", Some(vault)).await;
    let seize_auth = env.issue_seize_auth(vault, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;

    let bundle_fx =
        seize_unfreeze_then_object_withdrawal(&mut env, vault_id, COIN_VALUE, seize_auth).await;
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(vault, COIN_VALUE), (issuer, 0)],
    );

    let seized = COIN_VALUE * 3 / 5;
    let gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env
        .seize_and_destroy_tx(vault, seized, seize_auth, false, gas)
        .await;
    let (_, seize_fx) = env.execute_ok(tx).await;
    let tx = env.regulation_tx("unfreeze_address", Some(vault)).await;
    let (_, effects) = env.execute(tx).await;
    assert_unfreeze_too_early(&effects);

    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;
    env.regulate("unfreeze_address", Some(vault)).await;
    let gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env
        .withdraw_to_tx(vault_id, COIN_VALUE - seized, issuer, gas)
        .await;
    let (withdraw, withdraw_fx) = env.execute_ok(tx).await;
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[withdraw])
        .await;
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(vault, 0), (issuer, COIN_VALUE)],
    );

    let expected = [&bundle_fx[0], &bundle_fx[1], &seize_fx, &withdraw_fx];
    let digests: Vec<_> = expected.iter().map(|fx| *fx.transaction_digest()).collect();
    let new_fullnode = env.env.cluster.spawn_new_fullnode().await.sui_node;
    let synced = new_fullnode
        .state()
        .get_transaction_cache_reader()
        .notify_read_executed_effects("", &digests)
        .await;
    for (synced, expected) in synced.iter().zip_debug_eq(expected) {
        assert_eq!(synced, expected);
    }
}

/// As `test_seize_unfreeze_then_object_withdrawal_in_one_commit`, with two `SeizeAuth`s destroyed
/// in different epochs. The unfreeze waits for the epoch after the second destroy.
#[sim_test]
async fn test_seize_unfreeze_waits_for_last_destroy() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vault_id = env.new_vault().await;
    let vault = SuiAddress::from(vault_id);
    env.send_funds(env.coins[0], vault).await;
    env.regulate("freeze_address", Some(vault)).await;
    let first_auth = env.issue_seize_auth(vault, issuer).await;
    let second_auth = env.issue_seize_auth(vault, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;

    let gas = env.env.get_gas_for_sender(issuer)[0];
    let tx = env
        .seize_and_destroy_tx(vault, 1, first_auth, false, gas)
        .await;
    env.execute_ok(tx).await;
    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;

    seize_unfreeze_then_object_withdrawal(&mut env, vault_id, COIN_VALUE - 1, second_auth).await;
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(vault, COIN_VALUE - 1), (issuer, 1)],
    );
}

/// Sends, in one commit, the issuer's seize of `amount` from `vault` that destroys `seize_auth`
/// and unfreezes the vault, then a runtime withdrawal of `amount`. Fails unless the unfreeze
/// aborts and the withdrawal is denied.
async fn seize_unfreeze_then_object_withdrawal(
    env: &mut RegulatedCoinEnv,
    vault_id: ObjectID,
    amount: u64,
    seize_auth: ObjectID,
) -> [TransactionEffects; 2] {
    let issuer = env.issuer;
    let vault = SuiAddress::from(vault_id);
    let gas = env.env.get_gas_for_sender(issuer);
    let seize = env
        .seize_and_destroy_tx(vault, amount, seize_auth, true, gas[0])
        .await;
    let withdraw = env.withdraw_to_tx(vault_id, amount, issuer, gas[1]).await;
    let effects = execute_in_one_commit(env, [seize, withdraw]).await;
    let [seize_fx, withdraw_fx] = &effects;
    assert_unfreeze_too_early(seize_fx);
    assert_eq!(
        execution_error(withdraw_fx),
        ExecutionErrorKind::AddressDeniedForCoin {
            address: vault,
            coin_type: env.coin_type_name(),
        }
    );
    env.env.update_all_gas().await;
    effects
}

/// A seize that also withdraws from the frozen vault at runtime uses the vault as an input. A
/// `SeizeAuth` lifts a freeze only on what the transaction seizes, so signing rejects it, whether
/// the vault is owned or shared.
#[sim_test]
async fn test_seize_with_frozen_vault_input_rejected() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vaults = [env.new_vault().await, env.new_shared_vault().await];
    let mut seize_auths = vec![];
    for (vault_id, coin) in vaults
        .into_iter()
        .zip_debug_eq([env.coins[0], env.coins[1]])
    {
        let vault = SuiAddress::from(vault_id);
        env.send_funds(coin, vault).await;
        env.regulate("freeze_address", Some(vault)).await;
        seize_auths.push(env.issue_seize_auth(vault, issuer).await);
    }
    env.env.cluster.trigger_reconfiguration().await;

    for (vault_id, seize_auth) in vaults.into_iter().zip_debug_eq(seize_auths) {
        let gas = env.env.get_gas_for_sender(issuer)[0];
        let tx = env
            .reserve_and_withdraw_tx(vault_id, 10, Some(10), seize_auth, gas)
            .await;
        let err = env.env.exec_tx_directly(tx).await.unwrap_err();
        assert_eq!(
            user_input_error(err),
            UserInputError::AddressDeniedForCoin {
                address: vault_id.into(),
                coin_type: env.coin_type_name(),
            }
        );
    }
}

/// A seize that no command redeems holds its whole reservation for the commit. A second seize in
/// the same commit fails, and settlement leaves the balance unchanged.
#[sim_test]
async fn test_unredeemed_seize_holds_its_reservation() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let vault_id = env.new_vault().await;
    let vault = SuiAddress::from(vault_id);
    env.send_funds(env.coins[0], vault).await;
    env.regulate("freeze_address", Some(vault)).await;
    let reserve_auth = env.issue_seize_auth(vault, issuer).await;
    let seize_auth = env.issue_seize_auth(vault, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;

    let gas = env.env.get_gas_for_sender(issuer);
    let txs = [
        env.reserve_and_withdraw_tx(vault_id, COIN_VALUE, None, reserve_auth, gas[0])
            .await,
        env.seize_balance_tx_with_gas(vault, 1, env.coin_type.clone(), seize_auth, gas[1])
            .await,
    ];
    let [reserve_fx, seize_fx] = execute_in_one_commit(&env, txs).await;
    assert!(reserve_fx.status().is_ok(), "{:?}", reserve_fx.status());
    assert_balance_writes(&reserve_fx, &env.coin_type, &[]);
    assert_eq!(
        execution_error(&seize_fx),
        ExecutionErrorKind::InsufficientFundsForWithdraw
    );
    assert_balance_writes(&seize_fx, &env.coin_type, &[]);
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(vault, COIN_VALUE), (issuer, 0)],
    );
}

/// Two seizes that together take a frozen address's whole balance land in one commit. Both
/// execute and every node settles the sum.
#[sim_test]
async fn test_two_seizes_in_one_commit_take_whole_balance() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let first = COIN_VALUE * 3 / 5;
    let second = COIN_VALUE - first;
    env.send_funds(env.coins[0], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let first_auth = env.issue_seize_auth(frozen, issuer).await;
    let second_auth = env.issue_seize_auth(frozen, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;

    let gas = env.env.get_gas_for_sender(issuer);
    let coin_type = env.coin_type.clone();
    let txs = [
        env.seize_balance_tx_with_gas(frozen, first, coin_type.clone(), first_auth, gas[0])
            .await,
        env.seize_balance_tx_with_gas(frozen, second, coin_type, second_auth, gas[1])
            .await,
    ];
    let effects = execute_in_one_commit(&env, txs).await;
    for (effects, amount) in effects.iter().zip_debug_eq([first, second]) {
        assert!(effects.status().is_ok(), "{:?}", effects.status());
        assert_balance_writes(
            effects,
            &env.coin_type,
            &[
                (frozen, AccumulatorOperation::Split, amount),
                (issuer, AccumulatorOperation::Merge, amount),
            ],
        );
    }
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(frozen, 0), (issuer, COIN_VALUE)],
    );
}

/// A deposit to a frozen address and a seize of its settled balance land in one commit. Both
/// execute and the address keeps the deposit. Signing rejects a seize of the deposit too, since
/// it checks the settled balance.
#[sim_test]
async fn test_deposit_and_seize_in_one_commit() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    env.send_funds(env.coins[0], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let deposit_auth = env.issue_seize_auth(frozen, issuer).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;

    let tx = env
        .seize_balance_tx(frozen, 2 * COIN_VALUE, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    let UserInputError::InvalidWithdrawReservation { error } = user_input_error(err) else {
        panic!("expected an invalid withdraw reservation");
    };
    assert!(
        error.contains(&format!(
            "requires {} but only {COIN_VALUE} is available",
            2 * COIN_VALUE
        )),
        "{error}"
    );

    let gas = env.env.get_gas_for_sender(issuer);
    let txs = [
        env.deposit_tx(env.coins[1], frozen, deposit_auth, gas[0])
            .await,
        env.seize_balance_tx_with_gas(
            frozen,
            COIN_VALUE,
            env.coin_type.clone(),
            seize_auth,
            gas[1],
        )
        .await,
    ];
    let effects = execute_in_one_commit(&env, txs).await;
    for effects in &effects {
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    }
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(frozen, COIN_VALUE), (issuer, COIN_VALUE)],
    );
}

/// An address that migration froze can be seized from the epoch after the migration.
#[sim_test]
async fn test_seize_address_frozen_by_migration() {
    let mut env = RegulatedCoinEnv::new().await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    env.send_funds(env.coins[0], frozen).await;
    env.legacy_deny(frozen).await;
    let migrate_fx = env.migrate(vec![frozen]).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;

    let tx = env
        .seize_balance_tx(frozen, COIN_VALUE, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error: format!(
                "Seize auth {seize_auth} is for a freeze in epoch {}, so it cannot be used before \
                 a later epoch",
                migrate_fx.executed_epoch()
            ),
        }
    );

    env.env.cluster.trigger_reconfiguration().await;
    let tx = env
        .seize_balance_tx(frozen, COIN_VALUE, env.coin_type.clone(), seize_auth)
        .await;
    let (seize, _) = env.execute_ok(tx).await;
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[seize])
        .await;
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(frozen, 0), (issuer, COIN_VALUE)],
    );
}

/// Two `SeizeAuth` holders use a frozen owner's party coin in one commit. The owner's own use is
/// rejected at signing, so it never shares a commit with a seize. A party coin has no owned-object
/// lock, so both seizes are sequenced. When both split, both execute and the coin keeps its owner.
/// When the first transfers the coin to itself, the coin leaves consensus and the second fails.
#[sim_test]
async fn test_seize_auth_holders_share_party_coin() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let other = env.env.get_sender(2);
    let coin = env.coins[0];
    env.party_transfer(coin, frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let issuer_auth = env.issue_seize_auth(frozen, issuer).await;
    let other_auth = env.issue_seize_auth(frozen, other).await;
    env.env.cluster.trigger_reconfiguration().await;

    let frozen_gas = env.env.get_gas_for_sender(frozen)[0];
    let tx = env.split_coin_tx(frozen, coin, 100, None, frozen_gas).await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::AddressDeniedForCoin {
            address: frozen,
            coin_type: env.coin_type_name(),
        }
    );

    let issuer_gas = env.env.get_gas_for_sender(issuer)[0];
    let other_gas = env.env.get_gas_for_sender(other)[0];
    let txs = [
        env.split_coin_tx(issuer, coin, 100, Some(issuer_auth), issuer_gas)
            .await,
        env.split_coin_tx(other, coin, 100, Some(other_auth), other_gas)
            .await,
    ];
    let effects = execute_in_one_commit(&env, txs).await;
    for effects in &effects {
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    }
    let object = env.object(coin).await;
    assert!(
        matches!(object.owner, Owner::ConsensusAddressOwner { owner, .. } if owner == frozen),
        "{:?}",
        object.owner
    );
    assert_eq!(
        object.data.try_as_move().unwrap().get_coin_value_unsafe(),
        COIN_VALUE - 200
    );
    env.env.update_all_gas().await;

    let other_gas = env.env.get_gas_for_sender(other)[0];
    let txs = [
        env.seize_transfer_tx(coin, issuer_auth, issuer).await,
        env.split_coin_tx(other, coin, 100, Some(other_auth), other_gas)
            .await,
    ];
    let [transfer_fx, split_fx] = execute_in_one_commit(&env, txs).await;
    assert!(transfer_fx.status().is_ok(), "{:?}", transfer_fx.status());
    assert_eq!(
        execution_error(&split_fx),
        ExecutionErrorKind::InputObjectDeleted
    );
    assert_coin(&env, coin, issuer, COIN_VALUE - 200).await;
}

/// A shared coin seized by its ID is merged away before later seizes of it in the same commit.
#[sim_test]
async fn test_shared_coin_seized_by_id_and_merged_away() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let coin = env.new_shared_coin(env.coins[0], COIN_VALUE / 2).await;
    seize_after_coin_merged_away(&mut env, coin, coin.into()).await;
}

/// A frozen owner's party coin is merged away before later seizes of it in the same commit.
#[sim_test]
async fn test_party_coin_seized_and_merged_away() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let frozen = env.env.get_sender(1);
    let coin = env.coins[0];
    env.party_transfer(coin, frozen).await;
    seize_after_coin_merged_away(&mut env, coin, frozen).await;
}

/// Holders of `SeizeAuth`s for `frozen` seize the consensus `coin` in one commit. The first merges
/// `coin` into a coin of its own, which deletes it. A later split of `coin`, and a later seize of
/// `coin` with `frozen`'s address balance, fail with `InputObjectDeleted` and take nothing.
async fn seize_after_coin_merged_away(
    env: &mut RegulatedCoinEnv,
    coin: ObjectID,
    frozen: SuiAddress,
) {
    let issuer = env.issuer;
    let other = env.env.get_sender(2);
    let coin_value = env
        .object(coin)
        .await
        .data
        .try_as_move()
        .unwrap()
        .get_coin_value_unsafe();
    env.send_funds(env.coins[2], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let merge_auth = env.issue_seize_auth(frozen, issuer).await;
    let split_auth = env.issue_seize_auth(frozen, other).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;
    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;

    let issuer_gas = env.env.get_gas_for_sender(issuer)[1];
    let other_gas = env.env.get_gas_for_sender(other)[0];
    let txs = [
        env.seize_merge_tx(env.coins[1], coin, merge_auth).await,
        env.split_coin_tx(other, coin, 100, Some(split_auth), other_gas)
            .await,
        env.seize_balance_and_split_tx(frozen, 100, coin, seize_auth, issuer_gas)
            .await,
    ];
    let [merge_fx, split_fx, seize_fx] = execute_in_one_commit(env, txs).await;
    assert!(merge_fx.status().is_ok(), "{:?}", merge_fx.status());
    for effects in [&split_fx, &seize_fx] {
        assert_eq!(
            execution_error(effects),
            ExecutionErrorKind::InputObjectDeleted
        );
    }
    assert_coin(env, env.coins[1], issuer, COIN_VALUE + coin_value).await;
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(frozen, COIN_VALUE), (issuer, 0)],
    );
}

/// A seize that pays gas from the issuer's address balance sends two reservations through the
/// scheduler: the issuer's SUI and the frozen address's coin. In one commit, an earlier seize that
/// takes the coin fails it, and so does an earlier spend of the issuer's SUI. Either way the
/// frozen address keeps what the failed seize asked for.
#[sim_test]
async fn test_seize_with_address_balance_gas_short_of_either_reservation() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let other = env.env.get_sender(2);
    let amount = COIN_VALUE * 3 / 5;
    env.send_funds(env.coins[0], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let mut auths = vec![];
    for _ in 0..3 {
        auths.push(env.issue_seize_auth(frozen, issuer).await);
    }
    env.env
        .fund_one_address_balance(issuer, 100 * ADDRESS_BALANCE_GAS_BUDGET)
        .await;
    env.env.cluster.trigger_reconfiguration().await;

    let gas = env.env.get_gas_for_sender(issuer)[0];
    let txs = [
        env.seize_balance_tx_with_gas(frozen, amount, env.coin_type.clone(), auths[0], gas)
            .await,
        env.seize_balance_tx_with_address_balance_gas(frozen, amount, auths[1], 0)
            .await,
    ];
    let [first_fx, short_coin_fx] = execute_in_one_commit(&env, txs).await;
    assert!(first_fx.status().is_ok(), "{:?}", first_fx.status());
    assert_eq!(
        execution_error(&short_coin_fx),
        ExecutionErrorKind::InsufficientFundsForWithdraw
    );
    let expected = [(frozen, COIN_VALUE - amount), (issuer, amount)];
    assert_balances_on_all_nodes(&env.env, &env.coin_type, &expected);
    env.env.update_all_gas().await;

    let sui = {
        let state = env.env.cluster.fullnode_handle.sui_node.state();
        get_balance(
            state.get_runtime_object_resolver().as_ref(),
            issuer,
            GAS::type_tag(),
        )
    };
    let gas = env.env.get_gas_for_sender(issuer)[0];
    let txs = [
        env.send_balance_tx(GAS::type_tag(), issuer, sui - 1_000, other, gas),
        env.seize_balance_tx_with_address_balance_gas(frozen, 1, auths[2], 1)
            .await,
    ];
    let [spend_fx, short_sui_fx] = execute_in_one_commit(&env, txs).await;
    assert!(spend_fx.status().is_ok(), "{:?}", spend_fx.status());
    assert_eq!(
        execution_error(&short_sui_fx),
        ExecutionErrorKind::InsufficientFundsForWithdraw
    );
    assert_balances_on_all_nodes(&env.env, &env.coin_type, &expected);
}

/// Signing rejects a seize that declares a coin reservation as a PTB input. A seize may pay gas
/// with a coin reservation on the issuer's SUI, and its PTB can send SUI from that reservation
/// beyond gas. The frozen address loses only what the seize declared.
#[sim_test]
async fn test_seize_with_coin_reservation() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    let recipient = env.env.get_sender(2);
    let seized = COIN_VALUE * 3 / 5;
    let sent = 1_000;
    env.send_funds(env.coins[0], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let seize_auth = env.issue_seize_auth(frozen, issuer).await;
    env.env
        .fund_one_address_balance(issuer, 2 * ADDRESS_BALANCE_GAS_BUDGET)
        .await;
    env.env.cluster.trigger_reconfiguration().await;

    let input = env.env.encode_coin_reservation(issuer, env.epoch(), 1);
    let mut builder = env.env.tx_builder(issuer);
    builder
        .ptb_builder_mut()
        .obj(ObjectArg::ImmOrOwnedObject(input))
        .unwrap();
    let tx = env
        .seize_balance_tx_with_builder(builder, frozen, seized, env.coin_type.clone(), seize_auth)
        .await;
    let err = env.env.exec_tx_directly(tx).await.unwrap_err();
    assert_eq!(
        user_input_error(err),
        UserInputError::InvalidWithdrawReservation {
            error:
                "A transaction with a FrozenAddress withdrawal may not declare other withdrawals"
                    .to_owned(),
        }
    );

    let sui_before = {
        let state = env.env.cluster.fullnode_handle.sui_node.state();
        get_balance(
            state.get_runtime_object_resolver().as_ref(),
            issuer,
            GAS::type_tag(),
        )
    };
    let gas =
        env.env
            .encode_coin_reservation(issuer, env.epoch(), ADDRESS_BALANCE_GAS_BUDGET + sent);
    let mut builder = env
        .env
        .tx_builder_with_gas(issuer, gas)
        .with_gas_budget(ADDRESS_BALANCE_GAS_BUDGET);
    let ptb = builder.ptb_builder_mut();
    let amount = ptb.pure(sent).unwrap();
    let coin = ptb.command(Command::SplitCoins(Argument::GasCoin, vec![amount]));
    ptb.transfer_arg(recipient, coin);
    let tx = env
        .seize_balance_tx_with_builder(builder, frozen, seized, env.coin_type.clone(), seize_auth)
        .await;
    let (digest, effects) = env.execute_ok(tx).await;
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&[digest])
        .await;
    assert_effects_match_on_all_nodes(&env.env, &[&effects]);
    assert_balances_on_all_nodes(
        &env.env,
        &env.coin_type,
        &[(frozen, COIN_VALUE - seized), (issuer, seized)],
    );
    let gas_charged = u64::try_from(effects.gas_cost_summary().net_gas_usage()).unwrap();
    assert_balances_on_all_nodes(
        &env.env,
        &GAS::type_tag(),
        &[(issuer, sui_before - gas_charged - sent)],
    );
    let (coin, _) = effects
        .created()
        .into_iter()
        .find(|(_, owner)| *owner == Owner::AddressOwner(recipient))
        .unwrap();
    assert_eq!(env.env.get_coin_balance(coin.0).await, sent);
}

/// A party `SeizeAuth` destroyed earlier in the same commit is unavailable to a later seize. A
/// balance seize and a coin seize that name it fail with `InputObjectDeleted` and take nothing.
///
/// Ignored because only an address-owned `SeizeAuth` is usable. Party support needs the certificate
/// checks to skip seize authorization when a consensus input is unavailable, or every validator
/// panics.
#[sim_test]
#[ignore]
async fn test_seize_after_party_seize_auth_destroyed_in_same_commit() {
    let mut env = RegulatedCoinEnv::new().await;
    env.migrate(vec![]).await;
    let issuer = env.issuer;
    let frozen = env.env.get_sender(1);
    env.send_funds(env.coins[0], frozen).await;
    env.transfer_coin(issuer, env.coins[1], frozen).await;
    env.regulate("freeze_address", Some(frozen)).await;
    let balance_auth = env.issue_seize_auth(frozen, issuer).await;
    env.party_transfer_seize_auth(balance_auth).await;
    let coin_auth = env.issue_seize_auth(frozen, issuer).await;
    env.party_transfer_seize_auth(coin_auth).await;
    env.env.cluster.trigger_reconfiguration().await;
    env.env.update_all_gas().await;

    let gas = env.env.get_gas_for_sender(issuer);
    let txs = [
        env.seize_and_destroy_tx(frozen, 100, balance_auth, false, gas[0])
            .await,
        env.seize_and_destroy_tx(frozen, 200, balance_auth, false, gas[1])
            .await,
    ];
    let [destroy_fx, seize_fx] = execute_in_one_commit(&env, txs).await;
    assert!(destroy_fx.status().is_ok(), "{:?}", destroy_fx.status());
    assert_eq!(
        execution_error(&seize_fx),
        ExecutionErrorKind::InputObjectDeleted
    );
    env.env.update_all_gas().await;

    let gas = env.env.get_gas_for_sender(issuer);
    let txs = [
        env.seize_and_destroy_tx(frozen, 100, coin_auth, false, gas[1])
            .await,
        env.seize_transfer_tx(env.coins[1], coin_auth, issuer).await,
    ];
    let [destroy_fx, seize_fx] = execute_in_one_commit(&env, txs).await;
    assert!(destroy_fx.status().is_ok(), "{:?}", destroy_fx.status());
    assert_eq!(
        execution_error(&seize_fx),
        ExecutionErrorKind::InputObjectDeleted
    );
    assert_coin(&env, env.coins[1], frozen, COIN_VALUE).await;
    assert_balances_on_all_nodes(&env.env, &env.coin_type, &[(frozen, 800), (issuer, 200)]);
}

/// The value of each coin minted by the test package.
const COIN_VALUE: u64 = 1_000;

/// The gas budget of a transaction that pays gas from an address balance.
const ADDRESS_BALANCE_GAS_BUDGET: u64 = 10_000_000;

struct RegulatedCoinEnv {
    env: TestEnv,
    issuer: SuiAddress,
    package: ObjectID,
    coin_type: TypeTag,
    /// The `DenyCapV2`, and after migration the `ComplianceCap` with the same ID.
    cap: ObjectID,
    metadata: ObjectID,
    coins: Vec<ObjectID>,
}

impl RegulatedCoinEnv {
    /// Publishes a regulated coin whose `DenyCapV2` and coins belong to the first sender.
    async fn new() -> Self {
        let builder = TestEnvBuilder::new()
            .with_num_validators(4)
            .with_test_cluster_builder_cb(Box::new(|builder| builder.disable_fullnode_pruning()));
        Self::build(builder).await
    }

    async fn build(builder: TestEnvBuilder) -> Self {
        let mut env = builder.build().await;
        let issuer = env.get_sender(0);
        let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        path.push("tests/coin_regulation_test_code");
        let tx = env.tx_builder(issuer).publish_async(path).await.build();
        let (_, effects) = env.exec_tx_directly(tx).await.unwrap();
        assert!(effects.status().is_ok(), "{:?}", effects.status());

        let mut package = None;
        let mut coin_type = None;
        let mut cap = None;
        let mut metadata = None;
        let mut coins = vec![];
        for (oref, _) in effects.created() {
            let object = env
                .cluster
                .get_object_from_fullnode_store(&oref.0)
                .await
                .unwrap();
            if object.is_package() {
                package = Some(object.id());
            } else if object.type_().unwrap().is_coin_deny_cap_v2() {
                cap = Some(object.id());
            } else if object.type_().unwrap().is_coin_metadata() {
                metadata = Some(object.id());
            } else if object.is_coin() {
                coin_type = object.coin_type_maybe();
                coins.push(object.id());
            }
        }
        Self {
            env,
            issuer,
            package: package.unwrap(),
            coin_type: coin_type.unwrap(),
            cap: cap.unwrap(),
            metadata: metadata.unwrap(),
            coins,
        }
    }

    fn coin_type_name(&self) -> String {
        coin_type_name(&self.coin_type)
    }

    fn epoch(&self) -> u64 {
        self.env
            .cluster
            .fullnode_handle
            .sui_node
            .with(|node| node.state().epoch_store_for_testing().epoch())
    }

    async fn object(&self, id: ObjectID) -> sui_types::object::Object {
        self.env
            .cluster
            .get_object_from_fullnode_store(&id)
            .await
            .unwrap()
    }

    async fn object_ref(&self, id: ObjectID) -> ObjectRef {
        self.env.cluster.get_latest_object_ref(&id).await
    }

    async fn shared_mut_arg(&self, id: ObjectID) -> ObjectArg {
        let Owner::Shared {
            initial_shared_version,
        } = self.object(id).await.owner
        else {
            panic!("{id} is not shared");
        };
        ObjectArg::SharedObject {
            id,
            initial_shared_version,
            mutability: SharedObjectMutability::Mutable,
        }
    }

    /// A mutable argument for the object `id`, which may be owned, shared, or party-owned.
    async fn object_arg(&self, id: ObjectID) -> ObjectArg {
        let initial_shared_version = match self.object(id).await.owner {
            Owner::Shared {
                initial_shared_version,
            } => initial_shared_version,
            Owner::ConsensusAddressOwner { start_version, .. }
            | Owner::Party { start_version, .. } => start_version,
            Owner::AddressOwner(_) | Owner::ObjectOwner(_) | Owner::Immutable => {
                return ObjectArg::ImmOrOwnedObject(self.object_ref(id).await);
            }
        };
        ObjectArg::SharedObject {
            id,
            initial_shared_version,
            mutability: SharedObjectMutability::Mutable,
        }
    }

    async fn execute(&mut self, tx: TransactionData) -> (TransactionDigest, TransactionEffects) {
        self.env.exec_tx_directly(tx).await.unwrap()
    }

    async fn execute_ok(&mut self, tx: TransactionData) -> (TransactionDigest, TransactionEffects) {
        let (digest, effects) = self.execute(tx).await;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
        (digest, effects)
    }

    async fn transfer_coin_tx_with_gas(
        &self,
        sender: SuiAddress,
        coin: ObjectID,
        recipient: SuiAddress,
        gas: ObjectRef,
    ) -> TransactionData {
        let coin = self.object_ref(coin).await;
        self.env
            .tx_builder_with_gas(sender, gas)
            .transfer(FullObjectRef::from_fastpath_ref(coin), recipient)
            .build()
    }

    async fn transfer_coin_tx(
        &self,
        sender: SuiAddress,
        coin: ObjectID,
        recipient: SuiAddress,
    ) -> TransactionData {
        let gas = self.env.get_gas_for_sender(sender)[0];
        self.transfer_coin_tx_with_gas(sender, coin, recipient, gas)
            .await
    }

    async fn transfer_coin(&mut self, sender: SuiAddress, coin: ObjectID, recipient: SuiAddress) {
        let tx = self.transfer_coin_tx(sender, coin, recipient).await;
        self.execute_ok(tx).await;
    }

    /// Builds the issuer's call to `coin_regulation::<function><T>(freeze_list, cap[, addr])`.
    async fn regulation_tx(
        &self,
        function: &'static str,
        addr: Option<SuiAddress>,
    ) -> TransactionData {
        let mut args = vec![
            CallArg::Object(self.shared_mut_arg(SUI_FREEZE_LIST_OBJECT_ID).await),
            CallArg::Object(ObjectArg::ImmOrOwnedObject(self.object_ref(self.cap).await)),
        ];
        args.extend(addr.map(|addr| CallArg::Pure(bcs::to_bytes(&addr).unwrap())));
        self.env
            .tx_builder(self.issuer)
            .move_call_with_type_args(
                SUI_FRAMEWORK_PACKAGE_ID,
                "coin_regulation",
                function,
                vec![self.coin_type.clone()],
                args,
            )
            .build()
    }

    async fn regulate(
        &mut self,
        function: &'static str,
        addr: Option<SuiAddress>,
    ) -> (TransactionDigest, TransactionEffects) {
        let tx = self.regulation_tx(function, addr).await;
        self.execute_ok(tx).await
    }

    async fn legacy_deny(&mut self, addr: SuiAddress) -> (TransactionDigest, TransactionEffects) {
        let tx = self
            .env
            .tx_builder(self.issuer)
            .move_call_with_type_args(
                SUI_FRAMEWORK_PACKAGE_ID,
                "coin",
                "deny_list_v2_add",
                vec![self.coin_type.clone()],
                vec![
                    CallArg::Object(self.shared_mut_arg(SUI_DENY_LIST_OBJECT_ID).await),
                    CallArg::Object(ObjectArg::ImmOrOwnedObject(self.object_ref(self.cap).await)),
                    CallArg::Pure(bcs::to_bytes(&addr).unwrap()),
                ],
            )
            .build();
        self.execute_ok(tx).await
    }

    /// Registers the legacy coin's `Currency`, then converts the `DenyCapV2` into a
    /// `ComplianceCap` kept by the issuer through it.
    async fn migrate(&mut self, addresses: Vec<SuiAddress>) -> TransactionEffects {
        let metadata = self.object_ref(self.metadata).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        let args = vec![
            ptb.obj(self.shared_mut_arg(SUI_COIN_REGISTRY_OBJECT_ID).await)
                .unwrap(),
            ptb.obj(ObjectArg::ImmOrOwnedObject(metadata)).unwrap(),
        ];
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_registry").to_owned(),
            ident_str!("migrate_legacy_metadata").to_owned(),
            vec![self.coin_type.clone()],
            args,
        );
        let tx = builder.build();
        let (_, effects) = self.execute_ok(tx).await;
        let (currency, _) = effects
            .created()
            .into_iter()
            .find(|(_, owner)| owner.is_shared())
            .unwrap();

        let currency = self.shared_mut_arg(currency.0).await;
        let freeze_list = self.shared_mut_arg(SUI_FREEZE_LIST_OBJECT_ID).await;
        let deny_list = self.shared_mut_arg(SUI_DENY_LIST_OBJECT_ID).await;
        let cap = self.object_ref(self.cap).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        let args = vec![
            ptb.obj(currency).unwrap(),
            ptb.obj(freeze_list).unwrap(),
            ptb.obj(deny_list).unwrap(),
            ptb.obj(ObjectArg::ImmOrOwnedObject(cap)).unwrap(),
            ptb.pure(addresses).unwrap(),
        ];
        let compliance_cap = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_registry").to_owned(),
            ident_str!("migrate_to_compliance_cap").to_owned(),
            vec![self.coin_type.clone()],
            args,
        );
        ptb.transfer_arg(self.issuer, compliance_cap);
        let tx = builder.build();
        self.execute_ok(tx).await.1
    }

    /// Issues a `SeizeAuth` for `frozen` and transfers it to `holder`.
    async fn issue_seize_auth(&mut self, frozen: SuiAddress, holder: SuiAddress) -> ObjectID {
        let freeze_list = self.shared_mut_arg(SUI_FREEZE_LIST_OBJECT_ID).await;
        let cap = self.object_ref(self.cap).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        let args = vec![
            ptb.obj(freeze_list).unwrap(),
            ptb.obj(ObjectArg::ImmOrOwnedObject(cap)).unwrap(),
            ptb.pure(frozen).unwrap(),
        ];
        let seize_auth = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("issue_seize_auth").to_owned(),
            vec![self.coin_type.clone()],
            args,
        );
        let holder = ptb.pure(holder).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("transfer_seize_auth").to_owned(),
            vec![self.coin_type.clone()],
            vec![seize_auth, holder],
        );
        let tx = builder.build();
        let (_, effects) = self.execute_ok(tx).await;
        let [((id, _, _), _)] = effects.created()[..] else {
            panic!("expected one SeizeAuth: {effects:?}");
        };
        id
    }

    /// Builds the issuer's seizure of `amount` of `coin_type` from `frozen`'s address balance
    /// into the issuer's address balance.
    async fn seize_balance_tx(
        &self,
        frozen: SuiAddress,
        amount: u64,
        coin_type: TypeTag,
        seize_auth: ObjectID,
    ) -> TransactionData {
        let gas = self.env.get_gas_for_sender(self.issuer)[0];
        self.seize_balance_tx_with_gas(frozen, amount, coin_type, seize_auth, gas)
            .await
    }

    async fn seize_balance_tx_with_gas(
        &self,
        frozen: SuiAddress,
        amount: u64,
        coin_type: TypeTag,
        seize_auth: ObjectID,
        gas: ObjectRef,
    ) -> TransactionData {
        let builder = self.env.tx_builder_with_gas(self.issuer, gas);
        self.seize_balance_tx_with_builder(builder, frozen, amount, coin_type, seize_auth)
            .await
    }

    /// As `seize_balance_tx`, paying gas from the issuer's SUI address balance. Each `nonce` gives
    /// a distinct transaction.
    async fn seize_balance_tx_with_address_balance_gas(
        &self,
        frozen: SuiAddress,
        amount: u64,
        seize_auth: ObjectID,
        nonce: u32,
    ) -> TransactionData {
        let builder = self
            .env
            .tx_builder_with_gas_objects(self.issuer, vec![])
            .with_address_balance_gas(self.env.chain_id, self.epoch(), nonce)
            .with_gas_budget(ADDRESS_BALANCE_GAS_BUDGET);
        self.seize_balance_tx_with_builder(
            builder,
            frozen,
            amount,
            self.coin_type.clone(),
            seize_auth,
        )
        .await
    }

    async fn seize_balance_tx_with_builder(
        &self,
        mut builder: TestTransactionBuilder,
        frozen: SuiAddress,
        amount: u64,
        coin_type: TypeTag,
        seize_auth: ObjectID,
    ) -> TransactionData {
        let seize_auth_arg = self.object_arg(seize_auth).await;
        let ptb = builder.ptb_builder_mut();
        ptb.obj(seize_auth_arg).unwrap();
        let withdrawal = ptb
            .funds_withdrawal(FundsWithdrawalArg::balance_from_frozen_address(
                amount,
                coin_type.clone(),
                frozen,
                seize_auth,
            ))
            .unwrap();
        let balance = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("balance").to_owned(),
            ident_str!("redeem_funds").to_owned(),
            vec![coin_type.clone()],
            vec![withdrawal],
        );
        let issuer = ptb.pure(self.issuer).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("balance").to_owned(),
            ident_str!("send_funds").to_owned(),
            vec![coin_type],
            vec![balance, issuer],
        );
        builder.build()
    }

    /// Builds the issuer's seize of `amount` from `frozen`'s address balance and of a split of
    /// `amount` from `coin`, both with `seize_auth`.
    async fn seize_balance_and_split_tx(
        &self,
        frozen: SuiAddress,
        amount: u64,
        coin: ObjectID,
        seize_auth: ObjectID,
        gas: ObjectRef,
    ) -> TransactionData {
        let coin = self.object_arg(coin).await;
        let mut builder = self.env.tx_builder_with_gas(self.issuer, gas);
        let ptb = builder.ptb_builder_mut();
        let coin = ptb.obj(coin).unwrap();
        let split_amount = ptb.pure(amount).unwrap();
        let split = ptb.command(Command::SplitCoins(coin, vec![split_amount]));
        ptb.transfer_arg(self.issuer, split);
        self.seize_balance_tx_with_builder(
            builder,
            frozen,
            amount,
            self.coin_type.clone(),
            seize_auth,
        )
        .await
    }

    /// Builds `sender`'s split of `amount` from `coin` into a new coin for `sender`.
    async fn split_coin_tx(
        &self,
        sender: SuiAddress,
        coin: ObjectID,
        amount: u64,
        seize_auth: Option<ObjectID>,
        gas: ObjectRef,
    ) -> TransactionData {
        let coin = self.object_arg(coin).await;
        let seize_auth = match seize_auth {
            Some(id) => Some(self.object_ref(id).await),
            None => None,
        };
        let mut builder = self.env.tx_builder_with_gas(sender, gas);
        let ptb = builder.ptb_builder_mut();
        if let Some(seize_auth) = seize_auth {
            ptb.obj(ObjectArg::ImmOrOwnedObject(seize_auth)).unwrap();
        }
        let coin = ptb.obj(coin).unwrap();
        let amount = ptb.pure(amount).unwrap();
        let split = ptb.command(Command::SplitCoins(coin, vec![amount]));
        ptb.transfer_arg(sender, split);
        builder.build()
    }

    /// Builds the issuer's transfer of a frozen owner's `coin` to `recipient`.
    async fn seize_transfer_tx(
        &self,
        coin: ObjectID,
        seize_auth: ObjectID,
        recipient: SuiAddress,
    ) -> TransactionData {
        let coin = self.object_arg(coin).await;
        let seize_auth = self.object_arg(seize_auth).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        ptb.obj(seize_auth).unwrap();
        let coin = ptb.obj(coin).unwrap();
        ptb.transfer_arg(recipient, coin);
        builder.build()
    }

    /// Builds the issuer's receipt of `coin` through `vault`, with `seize_auth`, if any, as an
    /// input.
    async fn receive_coin_tx(
        &self,
        vault: ObjectID,
        coin: ObjectRef,
        seize_auth: Option<ObjectID>,
        gas: ObjectRef,
    ) -> TransactionData {
        let vault = self.object_arg(vault).await;
        let seize_auth = match seize_auth {
            Some(id) => Some(self.object_ref(id).await),
            None => None,
        };
        let mut builder = self.env.tx_builder_with_gas(self.issuer, gas);
        let ptb = builder.ptb_builder_mut();
        if let Some(seize_auth) = seize_auth {
            ptb.obj(ObjectArg::ImmOrOwnedObject(seize_auth)).unwrap();
        }
        let args = vec![
            ptb.obj(vault).unwrap(),
            ptb.obj(ObjectArg::Receiving(coin)).unwrap(),
            ptb.pure(self.issuer).unwrap(),
        ];
        ptb.programmable_move_call(
            self.package,
            ident_str!("regulated_coin").to_owned(),
            ident_str!("receive_coin").to_owned(),
            vec![],
            args,
        );
        builder.build()
    }

    /// Builds the issuer's PTB that reserves `reserve` from `vault` with a seize that it never
    /// redeems, and that withdraws `withdraw`, if any, from `vault` at runtime.
    async fn reserve_and_withdraw_tx(
        &self,
        vault: ObjectID,
        reserve: u64,
        withdraw: Option<u64>,
        seize_auth: ObjectID,
        gas: ObjectRef,
    ) -> TransactionData {
        let vault_arg = self.object_arg(vault).await;
        let seize_auth_ref = self.object_ref(seize_auth).await;
        let mut builder = self.env.tx_builder_with_gas(self.issuer, gas);
        let ptb = builder.ptb_builder_mut();
        ptb.obj(ObjectArg::ImmOrOwnedObject(seize_auth_ref))
            .unwrap();
        ptb.funds_withdrawal(FundsWithdrawalArg::balance_from_frozen_address(
            reserve,
            self.coin_type.clone(),
            vault.into(),
            seize_auth,
        ))
        .unwrap();
        if let Some(amount) = withdraw {
            let args = vec![
                ptb.obj(vault_arg).unwrap(),
                ptb.pure(amount).unwrap(),
                ptb.pure(self.issuer).unwrap(),
            ];
            ptb.programmable_move_call(
                self.package,
                ident_str!("regulated_coin").to_owned(),
                ident_str!("withdraw_to").to_owned(),
                vec![],
                args,
            );
        }
        builder.build()
    }

    /// Builds the issuer's deposit of its `coin` into `recipient`'s address balance, with
    /// `seize_auth` as an input.
    async fn deposit_tx(
        &self,
        coin: ObjectID,
        recipient: SuiAddress,
        seize_auth: ObjectID,
        gas: ObjectRef,
    ) -> TransactionData {
        let coin = self.object_ref(coin).await;
        let seize_auth = self.object_ref(seize_auth).await;
        let mut builder = self.env.tx_builder_with_gas(self.issuer, gas);
        let ptb = builder.ptb_builder_mut();
        ptb.obj(ObjectArg::ImmOrOwnedObject(seize_auth)).unwrap();
        let args = vec![
            ptb.obj(ObjectArg::ImmOrOwnedObject(coin)).unwrap(),
            ptb.pure(recipient).unwrap(),
        ];
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin").to_owned(),
            ident_str!("send_funds").to_owned(),
            vec![self.coin_type.clone()],
            args,
        );
        builder.build()
    }

    /// Makes the issuer's `coin` a party object of `owner` alone.
    async fn party_transfer(&mut self, coin: ObjectID, owner: SuiAddress) {
        let coin = self.object_ref(coin).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        let coin = ptb.obj(ObjectArg::ImmOrOwnedObject(coin)).unwrap();
        let owner = ptb.pure(owner).unwrap();
        let party = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("party").to_owned(),
            ident_str!("single_owner").to_owned(),
            vec![],
            vec![owner],
        );
        let coin_type = TypeTag::Struct(Box::new(Coin::type_(self.coin_type.clone())));
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("transfer").to_owned(),
            ident_str!("public_party_transfer").to_owned(),
            vec![coin_type],
            vec![coin, party],
        );
        let tx = builder.build();
        self.execute_ok(tx).await;
    }

    /// Party-transfers the issuer's `seize_auth` to the issuer.
    async fn party_transfer_seize_auth(&mut self, seize_auth: ObjectID) {
        let seize_auth = self.object_ref(seize_auth).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        let seize_auth = ptb.obj(ObjectArg::ImmOrOwnedObject(seize_auth)).unwrap();
        let owner = ptb.pure(self.issuer).unwrap();
        let party = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("party").to_owned(),
            ident_str!("single_owner").to_owned(),
            vec![],
            vec![owner],
        );
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("party_transfer_seize_auth").to_owned(),
            vec![self.coin_type.clone()],
            vec![seize_auth, party],
        );
        let tx = builder.build();
        self.execute_ok(tx).await;
    }

    /// Splits `amount` from the issuer's `coin` into a new shared coin.
    async fn new_shared_coin(&mut self, coin: ObjectID, amount: u64) -> ObjectID {
        let coin = self.object_ref(coin).await;
        let coin_type = TypeTag::Struct(Box::new(Coin::type_(self.coin_type.clone())));
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        let coin = ptb.obj(ObjectArg::ImmOrOwnedObject(coin)).unwrap();
        let amount = ptb.pure(amount).unwrap();
        let split = ptb.command(Command::SplitCoins(coin, vec![amount]));
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("transfer").to_owned(),
            ident_str!("public_share_object").to_owned(),
            vec![coin_type],
            vec![split],
        );
        let tx = builder.build();
        let (_, effects) = self.execute_ok(tx).await;
        let [((id, _, _), _)] = effects.created()[..] else {
            panic!("expected one shared coin: {effects:?}");
        };
        id
    }

    /// Builds the issuer's merge of `coin`, which `seize_auth` authorizes, into its own `target`.
    async fn seize_merge_tx(
        &self,
        target: ObjectID,
        coin: ObjectID,
        seize_auth: ObjectID,
    ) -> TransactionData {
        let target = self.object_ref(target).await;
        let coin = self.object_arg(coin).await;
        let seize_auth = self.object_ref(seize_auth).await;
        let mut builder = self.env.tx_builder(self.issuer);
        let ptb = builder.ptb_builder_mut();
        ptb.obj(ObjectArg::ImmOrOwnedObject(seize_auth)).unwrap();
        let target = ptb.obj(ObjectArg::ImmOrOwnedObject(target)).unwrap();
        let coin = ptb.obj(coin).unwrap();
        ptb.command(Command::MergeCoins(target, vec![coin]));
        builder.build()
    }

    fn simulate(&self, tx: TransactionData, checks: TransactionChecks) -> TransactionEffects {
        self.try_simulate(tx, checks).unwrap()
    }

    fn try_simulate(
        &self,
        tx: TransactionData,
        checks: TransactionChecks,
    ) -> Result<TransactionEffects, SuiError> {
        self.env
            .cluster
            .fullnode_handle
            .sui_node
            .state()
            .simulate_transaction(tx, checks, false)
            .map(|result| result.effects)
    }

    /// Moves the issuer's `coin` into `recipient`'s address balance, settled on every node.
    async fn send_funds(
        &mut self,
        coin: ObjectID,
        recipient: SuiAddress,
    ) -> (TransactionDigest, TransactionEffects) {
        let coin = self.object_ref(coin).await;
        let tx = self
            .env
            .tx_builder(self.issuer)
            .move_call_with_type_args(
                SUI_FRAMEWORK_PACKAGE_ID,
                "coin",
                "send_funds",
                vec![self.coin_type.clone()],
                vec![
                    CallArg::Object(ObjectArg::ImmOrOwnedObject(coin)),
                    CallArg::Pure(bcs::to_bytes(&recipient).unwrap()),
                ],
            )
            .build();
        let (digest, effects) = self.execute_ok(tx).await;
        self.env
            .cluster
            .wait_for_tx_settlement_all_nodes(&[digest])
            .await;
        (digest, effects)
    }

    /// Builds `sender`'s transfer of `amount` of `coin_type` from its address balance to
    /// `recipient`'s.
    fn send_balance_tx(
        &self,
        coin_type: TypeTag,
        sender: SuiAddress,
        amount: u64,
        recipient: SuiAddress,
        gas: ObjectRef,
    ) -> TransactionData {
        let mut builder = self.env.tx_builder_with_gas(sender, gas);
        let ptb = builder.ptb_builder_mut();
        let withdrawal = ptb
            .funds_withdrawal(FundsWithdrawalArg::balance_from_sender(
                amount,
                coin_type.clone(),
            ))
            .unwrap();
        redeem_and_send(ptb, coin_type, withdrawal, recipient);
        builder.build()
    }

    /// Builds one PTB of the issuer that freezes `addr`, issues a `SeizeAuth` for it, and
    /// transfers the `SeizeAuth` to `holder`.
    async fn freeze_and_issue_tx(
        &self,
        addr: SuiAddress,
        holder: SuiAddress,
        gas: ObjectRef,
    ) -> TransactionData {
        let freeze_list = self.shared_mut_arg(SUI_FREEZE_LIST_OBJECT_ID).await;
        let cap = self.object_ref(self.cap).await;
        let mut builder = self.env.tx_builder_with_gas(self.issuer, gas);
        let ptb = builder.ptb_builder_mut();
        let freeze_list = ptb.obj(freeze_list).unwrap();
        let cap = ptb.obj(ObjectArg::ImmOrOwnedObject(cap)).unwrap();
        let addr = ptb.pure(addr).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("freeze_address").to_owned(),
            vec![self.coin_type.clone()],
            vec![freeze_list, cap, addr],
        );
        let seize_auth = ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("issue_seize_auth").to_owned(),
            vec![self.coin_type.clone()],
            vec![freeze_list, cap, addr],
        );
        let holder = ptb.pure(holder).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("transfer_seize_auth").to_owned(),
            vec![self.coin_type.clone()],
            vec![seize_auth, holder],
        );
        builder.build()
    }

    /// As `seize_balance_tx_with_gas`, and the same PTB then destroys the `SeizeAuth` and, if
    /// `unfreeze`, unfreezes `frozen`.
    async fn seize_and_destroy_tx(
        &self,
        frozen: SuiAddress,
        amount: u64,
        seize_auth: ObjectID,
        unfreeze: bool,
        gas: ObjectRef,
    ) -> TransactionData {
        let seize_auth_arg = self.object_arg(seize_auth).await;
        let freeze_list = self.shared_mut_arg(SUI_FREEZE_LIST_OBJECT_ID).await;
        let cap = self.object_ref(self.cap).await;
        let mut builder = self.env.tx_builder_with_gas(self.issuer, gas);
        let ptb = builder.ptb_builder_mut();
        let withdrawal = ptb
            .funds_withdrawal(FundsWithdrawalArg::balance_from_frozen_address(
                amount,
                self.coin_type.clone(),
                frozen,
                seize_auth,
            ))
            .unwrap();
        redeem_and_send(ptb, self.coin_type.clone(), withdrawal, self.issuer);
        let freeze_list = ptb.obj(freeze_list).unwrap();
        let seize_auth = ptb.obj(seize_auth_arg).unwrap();
        ptb.programmable_move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("coin_regulation").to_owned(),
            ident_str!("destroy_seize_auth").to_owned(),
            vec![self.coin_type.clone()],
            vec![freeze_list, seize_auth],
        );
        if unfreeze {
            let cap = ptb.obj(ObjectArg::ImmOrOwnedObject(cap)).unwrap();
            let frozen = ptb.pure(frozen).unwrap();
            ptb.programmable_move_call(
                SUI_FRAMEWORK_PACKAGE_ID,
                ident_str!("coin_regulation").to_owned(),
                ident_str!("unfreeze_address").to_owned(),
                vec![self.coin_type.clone()],
                vec![freeze_list, cap, frozen],
            );
        }
        builder.build()
    }

    /// Creates a `Vault` owned by the issuer.
    async fn new_vault(&mut self) -> ObjectID {
        self.create_vault("new_vault").await
    }

    async fn new_shared_vault(&mut self) -> ObjectID {
        self.create_vault("new_shared_vault").await
    }

    async fn create_vault(&mut self, function: &'static str) -> ObjectID {
        let tx = self
            .env
            .tx_builder(self.issuer)
            .move_call(self.package, "regulated_coin", function, vec![])
            .build();
        let (_, effects) = self.execute_ok(tx).await;
        let [((id, _, _), _)] = effects.created()[..] else {
            panic!("expected one Vault: {effects:?}");
        };
        id
    }

    /// Builds the issuer's runtime withdrawal of `amount` from `vault`'s balance into
    /// `recipient`'s address balance.
    async fn withdraw_to_tx(
        &self,
        vault: ObjectID,
        amount: u64,
        recipient: SuiAddress,
        gas: ObjectRef,
    ) -> TransactionData {
        let vault = self.object_arg(vault).await;
        self.env
            .tx_builder_with_gas(self.issuer, gas)
            .move_call(
                self.package,
                "regulated_coin",
                "withdraw_to",
                vec![
                    CallArg::Object(vault),
                    CallArg::Pure(bcs::to_bytes(&amount).unwrap()),
                    CallArg::Pure(bcs::to_bytes(&recipient).unwrap()),
                ],
            )
            .build()
    }
}

fn redeem_and_send(
    ptb: &mut ProgrammableTransactionBuilder,
    coin_type: TypeTag,
    withdrawal: Argument,
    recipient: SuiAddress,
) {
    let balance = ptb.programmable_move_call(
        SUI_FRAMEWORK_PACKAGE_ID,
        ident_str!("balance").to_owned(),
        ident_str!("redeem_funds").to_owned(),
        vec![coin_type.clone()],
        vec![withdrawal],
    );
    let recipient = ptb.pure(recipient).unwrap();
    ptb.programmable_move_call(
        SUI_FRAMEWORK_PACKAGE_ID,
        ident_str!("balance").to_owned(),
        ident_str!("send_funds").to_owned(),
        vec![coin_type],
        vec![balance, recipient],
    );
}

fn assert_unfreeze_too_early(effects: &TransactionEffects) {
    let ExecutionErrorKind::MoveAbort(location, _) = execution_error(effects) else {
        panic!("{:?}", effects.status());
    };
    assert_eq!(location.function_name.as_deref(), Some("unfreeze_address"));
}

fn user_input_error(err: SuiError) -> UserInputError {
    match err.into_inner() {
        SuiErrorKind::UserInputError { error } => error,
        other => panic!("expected a user input error, got {other:?}"),
    }
}

fn execution_error(effects: &TransactionEffects) -> ExecutionErrorKind {
    match effects.status() {
        ExecutionStatus::Failure(failure) => failure.error.clone(),
        ExecutionStatus::Success => panic!("{} succeeded", effects.transaction_digest()),
    }
}

fn freeze_list_access(effects: &TransactionEffects) -> Option<InputConsensusObject> {
    effects
        .accessed_consensus_objects()
        .into_iter()
        .find(|o| o.id_and_version().0 == SUI_FREEZE_LIST_OBJECT_ID)
}

fn lists_freeze_list(effects: &TransactionEffects) -> bool {
    freeze_list_access(effects).is_some()
        || effects
            .unchanged_consensus_objects()
            .iter()
            .any(|(id, _)| *id == SUI_FREEZE_LIST_OBJECT_ID)
        || effects
            .object_changes()
            .iter()
            .any(|change| change.id == SUI_FREEZE_LIST_OBJECT_ID)
}

/// Asserts that the `Balance<coin_type>` accumulator writes of `effects` are `expected`, in any
/// order, and that `effects` has no other accumulator write.
fn assert_balance_writes(
    effects: &TransactionEffects,
    coin_type: &TypeTag,
    expected: &[(SuiAddress, AccumulatorOperation, u64)],
) {
    let balance_type = Balance::type_tag(coin_type.clone());
    let writes: Vec<_> = effects
        .accumulator_events()
        .into_iter()
        .map(|event| {
            assert_eq!(event.write.address.ty, balance_type);
            (
                event.write.address.address,
                event.write.operation,
                event.write.value,
            )
        })
        .collect();
    assert_eq!(writes.len(), expected.len(), "{writes:?}");
    for (address, operation, amount) in expected {
        let write = (
            *address,
            operation.clone(),
            AccumulatorValue::Integer(*amount),
        );
        assert!(writes.contains(&write), "{writes:?}");
    }
}

/// Asserts every node's epoch and protocol version, and whether the FreezeList exists there.
/// The coin regulation flags are on from version 146.
fn assert_epoch_state(env: &TestEnv, epoch: u64, protocol_version: u64, freeze_list: bool) {
    for handle in env.cluster.all_node_handles() {
        handle.with(|node| {
            let state = node.state();
            let epoch_store = state.epoch_store_for_testing();
            assert_eq!(epoch_store.epoch(), epoch);
            let config = epoch_store.protocol_config();
            assert_eq!(config.version.as_u64(), protocol_version);
            let enabled = protocol_version >= 146;
            assert_eq!(config.create_freeze_list(), enabled);
            assert_eq!(config.enable_coin_regulation(), enabled);
            assert_eq!(epoch_store.freeze_list_exists(), freeze_list);
            assert_eq!(
                state
                    .get_object_cache_reader()
                    .get_latest_object_ref_or_tombstone(SUI_FREEZE_LIST_OBJECT_ID)
                    .is_some(),
                freeze_list
            );
        });
    }
}

/// Asserts that `digests` sit in one checkpoint with no consensus commit prologue between them.
fn assert_in_one_commit(state: &AuthorityState, digests: &[TransactionDigest]) {
    let epoch_store = state.epoch_store_for_testing();
    let checkpoint = state
        .get_transaction_checkpoint_for_tests(&digests[0], &epoch_store)
        .unwrap()
        .unwrap();
    let contents = state
        .get_checkpoint_store()
        .get_checkpoint_contents(&checkpoint.content_digest)
        .unwrap()
        .unwrap();
    let order: Vec<TransactionDigest> = contents.iter().map(|d| d.transaction).collect();
    let positions: Vec<usize> = digests
        .iter()
        .map(|digest| {
            order
                .iter()
                .position(|d| d == digest)
                .unwrap_or_else(|| panic!("{digest} is not in checkpoint {checkpoint:?}"))
        })
        .collect();
    assert!(positions.is_sorted(), "{positions:?}");
    let cache = state.get_transaction_cache_reader();
    for digest in &order[positions[0]..=positions[positions.len() - 1]] {
        let tx = cache.get_transaction_block(digest).unwrap();
        assert!(
            !tx.transaction_data().is_consensus_commit_prologue(),
            "{digest} starts a new commit"
        );
    }
}

fn assert_effects_match_on_all_nodes(env: &TestEnv, expected: &[&TransactionEffects]) {
    for handle in env.cluster.all_node_handles() {
        handle.with(|node| {
            let cache = node.state().get_transaction_cache_reader().clone();
            for effects in expected {
                let digest = effects.transaction_digest();
                assert_eq!(
                    &&cache.get_executed_effects(digest).unwrap(),
                    effects,
                    "{digest}"
                );
            }
        });
    }
}

fn assert_balances_on_all_nodes(
    env: &TestEnv,
    coin_type: &TypeTag,
    expected: &[(SuiAddress, u64)],
) {
    for handle in env.cluster.all_node_handles() {
        handle.with(|node| {
            let state = node.state();
            let resolver = state.get_runtime_object_resolver();
            for (owner, balance) in expected {
                assert_eq!(
                    get_balance(resolver.as_ref(), *owner, coin_type.clone()),
                    *balance,
                    "{owner}"
                );
            }
        });
    }
}

async fn assert_coin(env: &RegulatedCoinEnv, coin: ObjectID, owner: SuiAddress, value: u64) {
    let object = env.object(coin).await;
    assert_eq!(object.owner, Owner::AddressOwner(owner));
    assert_eq!(
        object.data.try_as_move().unwrap().get_coin_value_unsafe(),
        value
    );
}

/// Submits `txs` in one soft bundle and returns the effects that every validator agreed on. Fails
/// unless every transaction executed, in one commit, with the same effects on every node.
async fn execute_in_one_commit<const N: usize>(
    env: &RegulatedCoinEnv,
    txs: [TransactionData; N],
) -> [TransactionEffects; N] {
    let mut signed = vec![];
    for tx in &txs {
        signed.push(env.env.cluster.wallet.sign_transaction(tx).await);
    }
    let digests: Vec<_> = signed.iter().map(|tx| *tx.digest()).collect();
    let outcomes = soft_bundle_outcomes(&env.env.cluster, &signed).await;
    let effects: Vec<_> = digests
        .iter()
        .zip_debug_eq(&outcomes)
        .map(|(digest, outcomes)| agreed_effects(digest, outcomes).unwrap())
        .collect();
    env.env
        .cluster
        .wait_for_tx_settlement_all_nodes(&digests)
        .await;
    assert_in_one_commit(&env.env.cluster.fullnode_handle.sui_node.state(), &digests);
    assert_effects_match_on_all_nodes(&env.env, &effects.iter().collect::<Vec<_>>());
    effects.try_into().unwrap()
}

/// Returns the effects that every validator reported for `digest`, or `None` if every validator
/// rejected it.
fn agreed_effects(
    digest: &TransactionDigest,
    outcomes: &[WaitForEffectsResponse],
) -> Option<TransactionEffects> {
    let mut effects = outcomes.iter().map(|outcome| match outcome {
        WaitForEffectsResponse::Executed {
            details: Some(details),
            ..
        } => Some(details.effects.clone()),
        WaitForEffectsResponse::Rejected { .. } => None,
        other => panic!("{digest}: unexpected outcome {other:?}"),
    });
    let first = effects.next().unwrap();
    assert!(
        effects.all(|other| other == first),
        "{digest}: the validators disagree"
    );
    first
}

/// Submits `txs` as one soft bundle through a single validator and returns, per transaction, the
/// outcome reported by every validator.
async fn soft_bundle_outcomes(
    cluster: &TestCluster,
    txs: &[Transaction],
) -> Vec<Vec<WaitForEffectsResponse>> {
    let request = RawSubmitTxRequest {
        transactions: txs
            .iter()
            .map(|tx| bcs::to_bytes(tx).unwrap().into())
            .collect(),
        submit_type: SubmitTxType::SoftBundle.into(),
    };
    let aggregator = cluster.authority_aggregator();
    let clients: Vec<_> = aggregator.authority_clients.values().collect();
    let results = clients[0]
        .authority_client()
        .get_client_for_testing()
        .unwrap()
        .submit_transaction(request.into_request())
        .await
        .unwrap()
        .into_inner()
        .results;
    let mut outcomes = vec![];
    for (tx, result) in txs.iter().zip_debug_eq(results) {
        let SubmitTxResult::Submitted { consensus_position } = result.try_into().unwrap() else {
            panic!("{} was not submitted to consensus", tx.digest());
        };
        let waits = clients.iter().map(|client| {
            client.wait_for_effects(
                WaitForEffectsRequest {
                    transaction_digest: Some(*tx.digest()),
                    consensus_position: Some(consensus_position),
                    include_details: true,
                    ping_type: None,
                },
                None,
            )
        });
        outcomes.push(
            join_all(waits)
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect(),
        );
    }
    outcomes
}

/// Re-executes an already executed transaction against `state`'s current store, at the input
/// and system object versions its effects recorded.
fn reexecute(state: &AuthorityState, digest: &TransactionDigest) -> TransactionEffects {
    let epoch_store = state.epoch_store_for_testing();
    let cache = state.get_transaction_cache_reader();
    let tx = cache.get_transaction_block(digest).unwrap();
    let effects = cache.get_executed_effects(digest).unwrap();
    let store = state.get_object_store();
    let tx_data = tx.transaction_data();
    let consensus_versions = effects.accessed_consensus_objects();
    let input_objects = tx_data
        .input_objects()
        .unwrap()
        .into_iter()
        .map(|kind| {
            let object = match &kind {
                InputObjectKind::MovePackage(id) => store.get_object(id),
                InputObjectKind::ImmOrOwnedMoveObject((id, version, _)) => {
                    store.get_object_by_key(id, *version)
                }
                InputObjectKind::SharedMoveObject { id, .. } => {
                    let (_, version) = consensus_versions
                        .iter()
                        .map(|o| o.id_and_version())
                        .find(|(object_id, _)| object_id == id)
                        .unwrap();
                    store.get_object_by_key(id, version)
                }
            };
            ObjectReadResult::new(kind, ObjectReadResultKind::Object(object.unwrap()))
        })
        .collect();
    let system_object_versions = SystemObjectVersions::from_effects(&effects, store.as_ref());
    let (kind, signer, gas_data) = tx_data.execution_parts();
    let (_, _, reexecuted, _, _) = epoch_store.executor().execute_transaction_to_effects(
        state.get_backing_store().as_ref(),
        epoch_store.protocol_config(),
        Arc::new(ExecutionMetrics::new(&Registry::new())),
        false,
        ExecutionOrEarlyError::ok(None),
        &epoch_store.epoch(),
        epoch_store
            .epoch_start_config()
            .epoch_data()
            .epoch_start_timestamp(),
        CheckedInputObjects::new_for_replay(InputObjects::new(input_objects)),
        system_object_versions,
        &EmptyUnsettledObjectFunds,
        gas_data,
        epoch_store.reference_gas_price(),
        kind,
        None,
        signer,
        *digest,
        &mut None,
    );
    reexecuted
}
