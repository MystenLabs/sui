// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
use sui_types::supported_protocol_versions::SupportedProtocolVersions;
use test_cluster::TestClusterBuilder;

#[tokio::test]
#[should_panic]
async fn test_validator_panics_on_unsupported_protocol_version() {
    let latest_version = ProtocolVersion::MAX;
    let _test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .with_protocol_version(ProtocolVersion::new(latest_version.as_u64() + 1))
        .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
            latest_version.as_u64(),
            latest_version.as_u64(),
        ))
        .build()
        .await;
}

#[test]
fn test_protocol_overrides() {
    telemetry_subscribers::init_for_testing();

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_max_function_definitions_for_testing(42);
        config
    });

    assert_eq!(
        ProtocolConfig::get_for_max_version_UNSAFE().max_function_definitions(),
        42
    );
}

// Same as the previous test, to ensure we have test isolation with all the caching that
// happens in get_for_min_version/get_for_max_version_UNSAFE.
#[test]
fn test_protocol_overrides_2() {
    telemetry_subscribers::init_for_testing();

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_max_function_definitions_for_testing(43);
        config
    });

    assert_eq!(
        ProtocolConfig::get_for_max_version_UNSAFE().max_function_definitions(),
        43
    );
}

#[cfg(msim)]
mod sim_only_tests {

    use super::*;
    use move_binary_format::CompiledModule;
    use move_core_types::ident_str;
    use mysten_common::register_debug_fatal_handler;
    use std::path::PathBuf;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::{fs, io, path::Path};
    use sui_core::authority::authority_test_utils::dev_inspect_for_testing;
    use sui_core::authority::framework_injection;
    use sui_framework::BuiltInFramework;
    use sui_macros::*;
    use sui_move_build::{BuildConfig, CompiledPackage};
    use sui_protocol_config::Chain;
    use sui_rpc::field::{FieldMask, FieldMaskUtil};
    use sui_rpc::proto::sui::rpc::v2::{
        GetCheckpointRequest, GetPackageRequest, GetTransactionRequest, ListSystemPackagesRequest,
        PackageVersion, get_package_request::Selector,
        move_package_service_client::MovePackageServiceClient,
    };
    use sui_types::base_types::ConciseableName;
    use sui_types::base_types::{FullObjectID, FullObjectRef, ObjectID, ObjectRef};
    use sui_types::effects::{TransactionEffects, TransactionEffectsAPI};
    use sui_types::id::ID;
    use sui_types::object::Owner;
    use sui_types::sui_system_state::{
        SUI_SYSTEM_STATE_SIM_TEST_DEEP_V2, SUI_SYSTEM_STATE_SIM_TEST_SHALLOW_V2,
        SUI_SYSTEM_STATE_SIM_TEST_V1, SuiSystemState, SuiSystemStateTrait,
        epoch_start_sui_system_state::EpochStartSystemStateTrait, get_validator_from_table,
    };
    use sui_types::supported_protocol_versions::SupportedProtocolVersions;
    use sui_types::transaction::{
        CallArg, Command, ObjectArg, ProgrammableMoveCall, ProgrammableTransaction,
        TEST_ONLY_GAS_UNIT_FOR_GENERIC, TransactionData,
    };
    use sui_types::transaction_executor::TransactionChecks;
    use sui_types::{
        MOVE_STDLIB_PACKAGE_ID, SUI_BRIDGE_OBJECT_ID, SUI_FRAMEWORK_PACKAGE_ID,
        SUI_SYSTEM_PACKAGE_ID,
        base_types::{SequenceNumber, SuiAddress},
        digests::TransactionDigest,
        object::Object,
        programmable_transaction_builder::ProgrammableTransactionBuilder,
        transaction::TransactionKind,
    };
    use sui_types::{
        SUI_ACCUMULATOR_ROOT_OBJECT_ID, SUI_AUTHENTICATOR_STATE_OBJECT_ID, SUI_CLOCK_OBJECT_ID,
        SUI_RANDOMNESS_STATE_OBJECT_ID, SUI_SYSTEM_STATE_OBJECT_ID,
    };
    use tempfile::TempDir;
    use test_cluster::TestCluster;
    use tokio::time::{Duration, sleep};
    use tracing::info;

    // Upgrade tests need several validators so that version votes can reach or miss quorum.
    fn upgrade_test_cluster_builder() -> TestClusterBuilder {
        TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(20000)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BuildKind {
        /// Extend the SuiSystem package with a module. This is for tests that live in
        /// `/framework_upgrades/extend` folder.
        ExtendSuiSystem,
        /// In place builds happen when we want to build the sui framework directly
        /// in its root folder.
        InPlace,
        /// Temp dir builds happen when we want to build the package in a temp dir.
        TempDir,
    }

    impl From<&str> for BuildKind {
        fn from(value: &str) -> Self {
            // If we are dealing with `extends` folder,
            // we want to extend the sui system module with extra code
            if value.starts_with("extend/") {
                return Self::ExtendSuiSystem;
            }

            // If we are dealing with in-place framework, we need to build in place.
            if value.starts_with("../../../sui-framework/") {
                return Self::InPlace;
            }

            // By default, we copy over to the temp dir and build there
            // (which does not work well for dependencies as they would need to be copied over.)
            return Self::TempDir;
        }
    }

    const START: u64 = ProtocolVersion::MAX.as_u64();
    const FINISH: u64 = ProtocolVersion::MAX_ALLOWED.as_u64();

    #[sim_test]
    async fn test_protocol_version_upgrade() {
        ProtocolConfig::poison_get_for_min_version();

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .build()
            .await;

        expect_upgrade_succeeded(&test_cluster).await;
    }

    #[sim_test]
    async fn test_protocol_version_upgrade_with_shutdown_validator() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_buffer_stake_for_protocol_upgrade_bps_for_testing(0);
            config
        });

        ProtocolConfig::poison_get_for_min_version();

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .build()
            .await;

        let validator = test_cluster.get_validator_pubkeys()[0].clone();
        test_cluster.stop_node(&validator);

        assert_eq!(
            test_cluster
                .wait_for_epoch(Some(1))
                .await
                .protocol_version(),
            FINISH
        );
        test_cluster.start_node(&validator).await;

        test_cluster.wait_for_epoch(Some(2)).await;
        let validator_handle = test_cluster
            .swarm
            .node(&validator)
            .unwrap()
            .get_node_handle()
            .unwrap();
        validator_handle
            .with_async(|node| async {
                // give time for restarted node to catch up, reconfig
                // to new protocol, and reconfig again
                sleep(Duration::from_secs(15)).await;

                let epoch_store = node.state().epoch_store_for_testing();
                assert_eq!(epoch_store.epoch(), 2);
                assert!(node.state().is_validator(&epoch_store));
            })
            .await;
    }

    #[sim_test]
    async fn test_protocol_version_upgrade_one_laggard() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_buffer_stake_for_protocol_upgrade_bps_for_testing(0);
            config
        });

        ProtocolConfig::poison_get_for_min_version();

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_version_callback(Arc::new(|idx, name| {
                if name.is_some() && idx == 0 {
                    // first validator only does not support version FINISH.
                    info!("node {name:?} supports protocol versions up to {START}");
                    SupportedProtocolVersions::new_for_testing(START, START)
                } else {
                    info!("node {name:?} supports protocol versions up to {FINISH}");
                    SupportedProtocolVersions::new_for_testing(START, FINISH)
                }
            }))
            .build()
            .await;

        expect_upgrade_succeeded(&test_cluster).await;

        // verify that the node that didn't support the new version shut itself down.
        for v in test_cluster.swarm.validator_nodes() {
            if !v
                .config()
                .supported_protocol_versions
                .unwrap()
                .is_version_supported(ProtocolVersion::new(FINISH))
            {
                assert!(!v.is_running(), "{:?}", v.name().concise());
            } else {
                assert!(v.is_running(), "{:?}", v.name().concise());
            }
        }
    }

    #[sim_test]
    async fn test_protocol_version_upgrade_forced() {
        ProtocolConfig::poison_get_for_min_version();

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_version_callback(Arc::new(|idx, name| {
                if name.is_some() && idx == 0 {
                    // first validator only does not support version 2.
                    SupportedProtocolVersions::new_for_testing(START, START)
                } else {
                    SupportedProtocolVersions::new_for_testing(START, FINISH)
                }
            }))
            .build()
            .await;

        test_cluster.swarm.validator_nodes().for_each(|v| {
            let node_handle = v.get_node_handle().expect("node should be running");
            node_handle.with(|node| {
                node.set_override_protocol_upgrade_buffer_stake(0, 0)
                    .unwrap()
            });
        });

        // upgrade happens with only 3 votes
        monitor_version_change(&test_cluster, FINISH /* expected proto version */).await;
    }

    #[sim_test]
    async fn test_protocol_version_upgrade_no_override_cleared() {
        ProtocolConfig::poison_get_for_min_version();
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_buffer_stake_for_protocol_upgrade_bps_for_testing(7500);
            config
        });

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_version_callback(Arc::new(|idx, name| {
                if name.is_some() && idx == 0 {
                    // first validator only does not support version FINISH.
                    SupportedProtocolVersions::new_for_testing(START, START)
                } else {
                    SupportedProtocolVersions::new_for_testing(START, FINISH)
                }
            }))
            .build()
            .await;

        test_cluster.swarm.validator_nodes().for_each(|v| {
            let node_handle = v.get_node_handle().expect("node should be running");
            node_handle.with(|node| {
                node.set_override_protocol_upgrade_buffer_stake(0, 0)
                    .unwrap()
            });
        });

        // Verify that clearing the override is respected.
        test_cluster.swarm.validator_nodes().for_each(|v| {
            let node_handle = v.get_node_handle().expect("node should be running");
            node_handle.with(|node| {
                node.clear_override_protocol_upgrade_buffer_stake(0)
                    .unwrap()
            });
        });

        // default buffer stake is in effect, we do not advance to version FINISH.
        monitor_version_change(&test_cluster, START /* expected proto version */).await;
    }

    #[sim_test]
    async fn test_protocol_version_upgrade_no_quorum() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_buffer_stake_for_protocol_upgrade_bps_for_testing(0);
            config
        });

        ProtocolConfig::poison_get_for_min_version();

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_version_callback(Arc::new(|idx, name| {
                if name.is_some() && idx <= 1 {
                    // two validators don't support version FINISH, so we never advance to FINISH.
                    SupportedProtocolVersions::new_for_testing(START, START)
                } else {
                    SupportedProtocolVersions::new_for_testing(START, FINISH)
                }
            }))
            .build()
            .await;

        expect_upgrade_failed(&test_cluster).await;
    }

    #[sim_test]
    async fn test_framework_compatible_upgrade() {
        // Make a number of compatible changes, and expect the upgrade to go through:
        // - Add a new module, struct, and function
        // - Remove an ability from an existing type constraint
        // - Change the implementation of an existing function
        // - Change the signature and implementation of a private function
        // - Remove a private function.
        // - Promote a non-public function to public.
        // - Promote a non-entry function to entry.
        let cluster = run_framework_upgrade("extend/base", "extend/compatible").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_succeeded(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 43);

        let (modified_at, mutated_to) = get_framework_upgrade_versions(&cluster).await;
        assert_eq!(Some(SequenceNumber::from(1)), modified_at);
        assert_eq!(Some(SequenceNumber::from(2)), mutated_to);
    }

    /// `ListSystemPackages` answers with the sui-system package's version as of the requested
    /// checkpoint across its in-place upgrade, which lands in the last checkpoint of epoch 0.
    /// Without a checkpoint it answers at the highest indexed checkpoint, so once the indexes have
    /// recorded the upgrade, as at the upgrade checkpoint: nothing upgrades afterwards.
    #[sim_test]
    async fn test_list_system_packages_across_framework_upgrade() {
        let cluster = framework_upgrade_cluster("extend/base", "extend/compatible")
            .await
            // Keep epoch 0's object history, which the reads below need after it has ended.
            .disable_fullnode_pruning()
            .build()
            .await;
        expect_upgrade_succeeded(&cluster).await;
        cluster.wait_for_rpc_index_ready().await;

        let upgrade_checkpoint = framework_upgrade_checkpoint(&cluster);

        let before = list_system_packages_at(&cluster, Some(upgrade_checkpoint - 1)).await;
        let after = list_system_packages_at(&cluster, Some(upgrade_checkpoint)).await;
        assert_eq!(list_system_packages_at(&cluster, None).await, after);

        // Genesis publishes version 1 at checkpoint 0, and the upgrade publishes version 2 in
        // the last checkpoint of epoch 0. No other system package is upgraded.
        let sui_system_id = SUI_SYSTEM_PACKAGE_ID.to_canonical_string(true);
        let sui_system_at = |version, checkpoint| {
            PackageVersion::new(&SUI_SYSTEM_PACKAGE_ID.into(), version)
                .with_checkpoint(checkpoint)
                .with_original_id(sui_system_id.clone())
        };
        let split_sui_system = |packages: Vec<PackageVersion>| -> (Vec<_>, Vec<_>) {
            packages
                .into_iter()
                .partition(|p| p.original_id.as_ref() == Some(&sui_system_id))
        };
        let (sui_system_before, others_before) = split_sui_system(before);
        let (sui_system_after, others_after) = split_sui_system(after);
        assert_eq!(sui_system_before, vec![sui_system_at(1, 0)]);
        assert_eq!(sui_system_after, vec![sui_system_at(2, upgrade_checkpoint)]);
        assert_eq!(others_before, others_after);
        // The other system packages are listed too, each at the version genesis published.
        assert!(
            others_before
                .iter()
                .all(|p| p.version == Some(1) && p.checkpoint == Some(0)),
            "{others_before:?}"
        );
        for package_id in [MOVE_STDLIB_PACKAGE_ID, SUI_FRAMEWORK_PACKAGE_ID] {
            let original_id = package_id.to_canonical_string(true);
            assert!(
                others_before
                    .iter()
                    .any(|p| p.original_id.as_ref() == Some(&original_id)),
                "{package_id} missing from {others_before:?}"
            );
        }
    }

    /// The checkpoint a framework upgrade at the end of epoch 0 lands in: the epoch's last.
    fn framework_upgrade_checkpoint(cluster: &TestCluster) -> u64 {
        cluster.fullnode_handle.sui_node.with(|node| {
            node.state()
                .get_checkpoint_store()
                .get_epoch_last_checkpoint_seq_number(0)
                .unwrap()
                .unwrap()
        })
    }

    async fn list_system_packages_at(
        cluster: &TestCluster,
        at_checkpoint: Option<u64>,
    ) -> Vec<PackageVersion> {
        let request = at_checkpoint.map_or_else(
            ListSystemPackagesRequest::default,
            ListSystemPackagesRequest::new,
        );
        MovePackageServiceClient::connect(cluster.rpc_url().to_owned())
            .await
            .unwrap()
            .list_system_packages(request)
            .await
            .unwrap()
            .into_inner()
            .system_packages
    }

    #[sim_test]
    async fn test_get_package_serves_system_package_versions_replaced_in_place() {
        // The fullnode keeps every object version, so the package the upgrade replaced can
        // still be served.
        let cluster = framework_upgrade_cluster("extend/base", "extend/compatible")
            .await
            .disable_fullnode_pruning()
            .build()
            .await;
        expect_upgrade_succeeded(&cluster).await;
        // The fullnode has executed the upgrade, so once its indexes reach its highest executed
        // checkpoint, every read below is served.
        cluster.wait_for_rpc_index_ready().await;
        let upgrade_checkpoint = framework_upgrade_checkpoint(&cluster);

        let mut packages = MovePackageServiceClient::connect(cluster.rpc_url().to_owned())
            .await
            .unwrap();
        for (selector, version) in [
            (Some(Selector::AtCheckpoint(upgrade_checkpoint)), 2),
            (Some(Selector::AtCheckpoint(upgrade_checkpoint - 1)), 1),
            (Some(Selector::Version(1)), 1),
            (Some(Selector::Version(2)), 2),
            (None, 2),
        ] {
            let mut request = GetPackageRequest::default();
            request.package_id = Some(SUI_SYSTEM_PACKAGE_ID.to_string());
            request.selector = selector;
            let package = packages
                .get_package(request.clone())
                .await
                .unwrap_or_else(|status| panic!("{request:?}: {status}"))
                .into_inner()
                .package
                .unwrap();
            assert_eq!(package.version, Some(version), "{request:?}");
            // Only the upgraded package has `msim_extra_2`.
            let has_new_module = package
                .modules
                .iter()
                .any(|module| module.name() == "msim_extra_2");
            assert_eq!(has_new_module, version == 2, "{request:?}");
        }
    }

    /// A Move abort in a system package renders its clever error against the version the
    /// transaction ran against, also after an in-place upgrade at the end of epoch 0 has replaced
    /// that version. An abort in an ordinary package renders against the package at its ID.
    #[sim_test]
    async fn test_clever_error_renders_against_system_package_version_run_against() {
        let cluster =
            framework_upgrade_cluster("extend/clever_error_base", "extend/clever_error_upgrade")
                .await
                // Keep epoch 0's object history, which holds the replaced version.
                .disable_fullnode_pruning()
                .build()
                .await;

        let mut ordinary_package_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        ordinary_package_path.extend(["tests", "data", "clever_error"]);
        let ordinary_package =
            sui_test_transaction_builder::publish_package(&cluster.wallet, ordinary_package_path)
                .await
                .0;

        let before_upgrade =
            execute_clever_abort(&cluster, SUI_SYSTEM_PACKAGE_ID, "msim_extra_1").await;
        let ordinary = execute_clever_abort(&cluster, ordinary_package, "clever_error").await;
        for abort in [&before_upgrade, &ordinary] {
            assert_eq!(abort.epoch, 0, "{abort:?}");
        }
        assert_eq!(before_upgrade.rendered_at_execution, "EBeforeUpgrade");
        assert_eq!(ordinary.rendered_at_execution, "EOrdinaryPackage");

        expect_upgrade_succeeded(&cluster).await;
        cluster.wait_for_rpc_index_ready().await;
        let after_upgrade =
            execute_clever_abort(&cluster, SUI_SYSTEM_PACKAGE_ID, "msim_extra_1").await;
        assert_eq!(after_upgrade.rendered_at_execution, "EAfterUpgrade");

        let mut client = sui_rpc::Client::new(cluster.rpc_url()).unwrap();
        for (abort, constant) in [
            (&before_upgrade, "EBeforeUpgrade"),
            (&ordinary, "EOrdinaryPackage"),
            (&after_upgrade, "EAfterUpgrade"),
        ] {
            let transaction = client
                .ledger_client()
                .get_transaction(
                    GetTransactionRequest::new(&abort.digest.into())
                        .with_read_mask(FieldMask::from_paths(["checkpoint", "effects.status"])),
                )
                .await
                .unwrap()
                .into_inner()
                .transaction
                .unwrap();
            assert_eq!(
                clever_error_constant(transaction.effects()).as_deref(),
                Some(constant),
                "GetTransaction {abort:?}",
            );

            let checkpoint = client
                .ledger_client()
                .get_checkpoint(
                    GetCheckpointRequest::by_sequence_number(transaction.checkpoint())
                        .with_read_mask(FieldMask::from_paths([
                            "transactions.digest",
                            "transactions.effects.status",
                        ])),
                )
                .await
                .unwrap()
                .into_inner()
                .checkpoint
                .unwrap();
            let in_checkpoint = checkpoint
                .transactions()
                .iter()
                .find(|t| t.digest() == abort.digest.to_string())
                .unwrap();
            assert_eq!(
                clever_error_constant(in_checkpoint.effects()).as_deref(),
                Some(constant),
                "GetCheckpoint {abort:?}",
            );
        }
    }

    /// A transaction that called a `clever_abort` function, which aborts with a clever error.
    #[derive(Debug)]
    struct CleverAbort {
        digest: TransactionDigest,
        epoch: u64,
        /// The constant name of the clever error in the execution response.
        rendered_at_execution: String,
    }

    /// Execute a call to `package::module::clever_abort`.
    async fn execute_clever_abort(
        cluster: &TestCluster,
        package: ObjectID,
        module: &str,
    ) -> CleverAbort {
        let context = &cluster.wallet;
        let (sender, gas_object) = context.get_one_gas_object().await.unwrap().unwrap();
        let rgp = context.get_reference_gas_price().await.unwrap();
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .move_call(
                package,
                move_core_types::identifier::Identifier::new(module).unwrap(),
                ident_str!("clever_abort").to_owned(),
                vec![],
                vec![],
            )
            .unwrap();
        let txn = context
            .sign_transaction(&TransactionData::new_programmable(
                sender,
                vec![gas_object],
                builder.finish(),
                rgp * TEST_ONLY_GAS_UNIT_FOR_GENERIC,
                rgp,
            ))
            .await;

        let executed = context.execute_transaction_may_fail(txn).await.unwrap();
        assert!(executed.effects.status().is_err(), "{executed:?}");
        CleverAbort {
            digest: *executed.effects.transaction_digest(),
            epoch: executed.effects.executed_epoch(),
            rendered_at_execution: executed
                .clever_error
                .as_ref()
                .map(|error| error.constant_name().to_owned())
                .unwrap_or_default(),
        }
    }

    /// The constant name of the clever error in `effects`, if it has one.
    fn clever_error_constant(
        effects: &sui_rpc::proto::sui::rpc::v2::TransactionEffects,
    ) -> Option<String> {
        effects
            .status()
            .error()
            .abort()
            .clever_error_opt()
            .map(|error| error.constant_name().to_owned())
    }

    #[sim_test]
    async fn test_framework_incompatible_struct_layout() {
        // Upgrade attempts to change an existing struct layout
        let cluster = run_framework_upgrade("extend/base", "extend/change_struct_layout").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_failed(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 42);
    }

    #[sim_test]
    async fn test_framework_add_struct_ability() {
        // Upgrade adds an ability to a struct (allowed, except for `key`).
        let cluster = run_framework_upgrade("extend/base", "extend/add_struct_ability").await;

        assert_eq!(call_canary(&cluster).await, 42);
        let to_wrap0 = create_obj(&cluster).await;
        let to_transfer0 = create_obj(&cluster).await;

        expect_upgrade_succeeded(&cluster).await;

        // The upgrade happened
        assert_eq!(call_canary(&cluster).await, 43);
        let to_wrap1 = create_obj(&cluster).await;
        let to_transfer1 = create_obj(&cluster).await;

        // Instances of the type that existed before will not have public transfer despite
        // now having store
        assert!(!has_public_transfer(&cluster, &to_wrap0.0).await);
        assert!(!has_public_transfer(&cluster, &to_transfer0.0).await);
        assert!(has_public_transfer(&cluster, &to_wrap1.0).await);
        assert!(has_public_transfer(&cluster, &to_transfer1.0).await);
        // Instances of the type that existed before and new instances are able to take advantage of
        // the newly introduced ability
        wrap_obj(&cluster, to_wrap0.as_object_ref()).await;
        transfer_obj(&cluster, SuiAddress::ZERO, to_transfer0).await;
        wrap_obj(&cluster, to_wrap1.as_object_ref()).await;
        transfer_obj(&cluster, SuiAddress::ZERO, to_transfer1).await;
    }

    #[sim_test]
    async fn test_framework_add_key_ability() {
        // Upgrade adds the key ability to a struct (not allowed)
        let cluster = run_framework_upgrade("extend/base", "extend/add_key_ability").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_failed(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 42);
    }

    #[sim_test]
    async fn test_framework_incompatible_struct_ability() {
        // Upgrade attempts to remove an ability from a struct
        let cluster = run_framework_upgrade("extend/base", "extend/change_struct_ability").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_failed(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 42);
    }

    #[sim_test]
    async fn test_framework_incompatible_type_constraint() {
        // Upgrade attempts to add a new type constraint to a generic type parameter
        let cluster = run_framework_upgrade("extend/base", "extend/change_type_constraint").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_failed(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 42);
    }

    #[sim_test]
    async fn test_framework_incompatible_public_function_signature() {
        // Upgrade attempts to change the signature of a public function
        let cluster =
            run_framework_upgrade("extend/base", "extend/change_public_function_signature").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_failed(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 42);
    }

    #[sim_test]
    async fn test_framework_incompatible_entry_function_signature() {
        // Upgrade attempts to change the signature of an entry function
        let cluster =
            run_framework_upgrade("extend/base", "extend/change_entry_function_signature").await;
        assert_eq!(call_canary(&cluster).await, 42);
        expect_upgrade_failed(&cluster).await;
        assert_eq!(call_canary(&cluster).await, 42);
    }

    #[sim_test]
    async fn test_new_framework_package() {
        ProtocolConfig::poison_get_for_min_version();

        let sui_extra = ObjectID::from_single_byte(0x42);
        framework_injection::set_override(sui_extra, fixture_modules("extra_package").await);

        let cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .build()
            .await;

        expect_upgrade_succeeded(&cluster).await;

        // Make sure the epoch change event includes the event from the new package's module
        // initializer
        let effects = get_framework_upgrade_effects(&cluster, &sui_extra).await;

        let shared_id = effects
            .created()
            .iter()
            .find_map(|(obj, owner)| {
                if let Owner::Shared { .. } = owner {
                    let is_framework_obj = [
                        SUI_SYSTEM_STATE_OBJECT_ID,
                        SUI_CLOCK_OBJECT_ID,
                        SUI_AUTHENTICATOR_STATE_OBJECT_ID,
                        SUI_RANDOMNESS_STATE_OBJECT_ID,
                        SUI_BRIDGE_OBJECT_ID,
                        SUI_ACCUMULATOR_ROOT_OBJECT_ID,
                    ]
                    .contains(&obj.0);
                    (!is_framework_obj).then_some(obj.0)
                } else {
                    None
                }
            })
            .unwrap();

        let shared = get_object(&cluster, &shared_id).await;
        let type_ = shared.type_().unwrap();
        assert_eq!(type_.module().as_str(), "msim_extra_1");
        assert_eq!(type_.name().as_str(), "S");

        // Call a function from the newly published system package
        assert_eq!(
            dev_inspect_call(
                &cluster,
                ProgrammableMoveCall {
                    package: sui_extra,
                    module: "msim_extra_1".to_owned(),
                    function: "canary".to_owned(),
                    type_arguments: vec![],
                    arguments: vec![],
                }
            )
            .await,
            43,
        );
    }

    async fn run_framework_upgrade(from: &str, to: &str) -> TestCluster {
        framework_upgrade_cluster(from, to).await.build().await
    }

    /// A cluster that starts with the sui-system package built from `from` and upgrades it in
    /// place to the one built from `to` at the end of epoch 0.
    async fn framework_upgrade_cluster(from: &str, to: &str) -> TestClusterBuilder {
        ProtocolConfig::poison_get_for_min_version();

        override_sui_system_modules(to).await;
        upgrade_test_cluster_builder()
            .with_objects([sui_system_package_object(from).await])
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
    }

    async fn call_canary(cluster: &TestCluster) -> u64 {
        dev_inspect_call(
            cluster,
            ProgrammableMoveCall {
                package: SUI_SYSTEM_PACKAGE_ID,
                module: "msim_extra_1".to_owned(),
                function: "canary".to_owned(),
                type_arguments: vec![],
                arguments: vec![],
            },
        )
        .await
    }

    async fn create_obj(cluster: &TestCluster) -> FullObjectRef {
        execute_creating(cluster, {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder
                .move_call(
                    SUI_SYSTEM_PACKAGE_ID,
                    ident_str!("msim_extra_1").to_owned(),
                    ident_str!("mint").to_owned(),
                    /* type_arguments */ vec![],
                    /* call_args */ vec![],
                )
                .unwrap();
            builder.finish()
        })
        .await
        .first()
        .unwrap()
        .clone()
    }

    async fn wrap_obj(cluster: &TestCluster, obj: ObjectRef) -> FullObjectRef {
        execute_creating(cluster, {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder
                .move_call(
                    SUI_SYSTEM_PACKAGE_ID,
                    ident_str!("msim_extra_1").to_owned(),
                    ident_str!("wrap").to_owned(),
                    /* type_arguments */ vec![],
                    vec![CallArg::Object(ObjectArg::ImmOrOwnedObject(obj))],
                )
                .unwrap();
            builder.finish()
        })
        .await
        .first()
        .unwrap()
        .clone()
    }

    async fn transfer_obj(
        cluster: &TestCluster,
        recipient: SuiAddress,
        obj: FullObjectRef,
    ) -> ObjectRef {
        execute(cluster, {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.transfer_object(recipient, obj).unwrap();
            builder.finish()
        })
        .await
        .mutated()
        .into_iter()
        .find(|oref| oref.0.0 == obj.0.id())
        .unwrap()
        .0
    }

    async fn dev_inspect_call(cluster: &TestCluster, call: ProgrammableMoveCall) -> u64 {
        let sender = cluster.get_address_0();

        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.command(Command::MoveCall(Box::new(call)));
            builder.finish()
        };
        let txn = TransactionKind::programmable(pt);

        let response = dev_inspect_for_testing(
            &cluster.fullnode_handle.sui_node.state(),
            sender,
            txn,
            None,
            None,
            None,
            None,
            TransactionChecks::Disabled,
        )
        .unwrap();

        let results = response.execution_result.unwrap();
        let (_, return_values) = results.first().unwrap();
        let (return_, _) = return_values.first().unwrap();

        bcs::from_bytes(return_).unwrap()
    }

    async fn execute_creating(
        cluster: &TestCluster,
        ptb: ProgrammableTransaction,
    ) -> Vec<FullObjectRef> {
        execute(cluster, ptb)
            .await
            .created()
            .iter()
            .map(|oref| FullObjectRef::from_object_ref_and_owner(oref.0, &oref.1))
            .collect()
    }

    async fn execute(cluster: &TestCluster, ptb: ProgrammableTransaction) -> TransactionEffects {
        let context = &cluster.wallet;
        let (sender, gas_object) = context.get_one_gas_object().await.unwrap().unwrap();

        let rgp = context.get_reference_gas_price().await.unwrap();
        let txn = context
            .sign_transaction(&TransactionData::new_programmable(
                sender,
                vec![gas_object],
                ptb,
                rgp * TEST_ONLY_GAS_UNIT_FOR_GENERIC,
                rgp,
            ))
            .await;

        context.execute_transaction_must_succeed(txn).await.effects
    }

    async fn expect_upgrade_failed(cluster: &TestCluster) {
        monitor_version_change(&cluster, START /* expected proto version */).await;
    }

    async fn expect_upgrade_succeeded(cluster: &TestCluster) {
        monitor_version_change(&cluster, FINISH /* expected proto version */).await;
    }

    async fn get_framework_upgrade_versions(
        cluster: &TestCluster,
    ) -> (Option<SequenceNumber>, Option<SequenceNumber>) {
        let effects = get_framework_upgrade_effects(cluster, &SUI_SYSTEM_PACKAGE_ID).await;

        let modified_at = effects
            .modified_at_versions()
            .iter()
            .find_map(|(id, v)| (id == &SUI_SYSTEM_PACKAGE_ID).then_some(*v));

        let mutated_to = effects
            .mutated()
            .iter()
            .find_map(|((id, v, _), _)| (id == &SUI_SYSTEM_PACKAGE_ID).then_some(*v));

        (modified_at, mutated_to)
    }

    async fn get_framework_upgrade_effects(
        cluster: &TestCluster,
        package: &ObjectID,
    ) -> TransactionEffects {
        let node_handle = &cluster.fullnode_handle.sui_node;

        node_handle
            .with_async(|node| async {
                let store = node.state().get_object_cache_reader().clone();
                let framework = store.get_object(package);
                let digest = framework.unwrap().previous_transaction;
                let tx_store = node.state().get_transaction_cache_reader().clone();
                let effects = tx_store.get_executed_effects(&digest);
                effects.unwrap()
            })
            .await
    }

    async fn get_object(cluster: &TestCluster, object_id: &ObjectID) -> Object {
        let node_handle = &cluster.fullnode_handle.sui_node;

        node_handle
            .with_async(|node| async {
                node.state()
                    .get_object_cache_reader()
                    .get_object(object_id)
                    .unwrap()
            })
            .await
    }

    async fn has_public_transfer(cluster: &TestCluster, object_id: &FullObjectID) -> bool {
        get_object(&cluster, &object_id.id())
            .await
            .data
            .try_as_move()
            .unwrap()
            .has_public_transfer()
    }

    #[sim_test]
    async fn test_framework_compatible_upgrade_no_protocol_version() {
        ProtocolConfig::poison_get_for_min_version();

        // Even though a new framework is available, the required new protocol version is not.
        override_sui_system_modules("extend/compatible").await;
        let test_cluster = upgrade_test_cluster_builder()
            .with_objects([sui_system_package_object("extend/base").await])
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, START,
            ))
            .build()
            .await;

        expect_upgrade_failed(&test_cluster).await;
    }

    #[sim_test]
    async fn test_framework_upgrade_conflicting_versions() {
        ProtocolConfig::poison_get_for_min_version();
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_buffer_stake_for_protocol_upgrade_bps_for_testing(0);
            config
        });

        let test_cluster = TestClusterBuilder::new()
            .with_num_validators(4)
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .with_epoch_duration_ms(40000)
            .build()
            .await;

        let framework_mismatch_counter = Arc::new(AtomicUsize::new(0));
        register_debug_fatal_handler!("Framework mismatch -- ", {
            let counter = framework_mismatch_counter.clone();
            move || {
                counter.fetch_add(1, Ordering::Relaxed);
            }
        });

        // We must stop the validators before overriding the system modules, otherwise the validators
        // may start running before the override and hence send capabilities indicating that they
        // only support the genesis system modules.
        test_cluster.stop_all_validators().await;
        let first = test_cluster.swarm.validator_nodes().next().unwrap();
        let first_name = first.name();

        // Gotta do both
        let base_modules = sui_system_modules("extend/base").await;
        let compatible_modules = sui_system_modules("extend/compatible").await;

        override_sui_system_modules_cb(Box::new(move |name| {
            if name == first_name {
                info!("node {:?} using compatible packages", name.concise());
                Some(base_modules.clone())
            } else {
                Some(compatible_modules.clone())
            }
        }));
        test_cluster.start_all_validators().await;

        expect_upgrade_succeeded(&test_cluster).await;

        // expect_upgrade_succeeded only waits for fullnode to reconfigure - validator can actually be
        // slower than fullnode if it wasn't one of the signers of the final checkpoint.
        sleep(Duration::from_secs(3)).await;

        let node_handle = first.get_node_handle().expect("node should be running");
        // The dissenting node receives the correct framework via state sync and completes the upgrade
        node_handle.with(|node| {
            let committee = node.state().epoch_store_for_testing().committee().clone();
            assert_eq!(
                node.state().epoch_store_for_testing().protocol_version(),
                ProtocolVersion::new(FINISH)
            );
            assert_eq!(committee.epoch, 2);
        });

        // The debug_fatal was hit
        assert_eq!(framework_mismatch_counter.load(Ordering::Relaxed), 1);
    }

    /// Test that protocol version upgrade does not complete when there is no quorum on the
    /// framework upgrades.
    #[sim_test]
    async fn test_framework_upgrade_conflicting_versions_no_quorum() {
        ProtocolConfig::poison_get_for_min_version();
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_buffer_stake_for_protocol_upgrade_bps_for_testing(0);
            config
        });

        let test_cluster = TestClusterBuilder::new()
            .with_num_validators(4)
            .with_epoch_duration_ms(40000)
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .build()
            .await;

        test_cluster.stop_all_validators().await;
        let mut validators = test_cluster.swarm.validator_nodes();
        let first = validators.next().unwrap().name();
        let second = validators.next().unwrap().name();

        let compatible_modules = sui_system_modules("extend/compatible").await;
        override_sui_system_modules_cb(Box::new(move |name| {
            if name == first || name == second {
                Some(compatible_modules.clone())
            } else {
                None
            }
        }));
        test_cluster.start_all_validators().await;

        expect_upgrade_failed(&test_cluster).await;
    }

    #[sim_test]
    async fn test_safe_mode_recovery() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_bridge_for_testing(false);
            // The mock sui system packages cannot store post-quantum keys.
            config.set_validator_pq_pubkeys_for_testing(false);
            config.set_consensus_pq_block_witnesses_for_testing(false);
            config
        });

        override_sui_system_modules("mock_sui_systems/base").await;
        let test_cluster = upgrade_test_cluster_builder()
            // Overrides with a sui system package that would abort during epoch change txn
            .with_objects([sui_system_package_object("mock_sui_systems/safe_mode").await])
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .build()
            .await;
        let genesis_epoch_start_time = test_cluster
            .swarm
            .validator_nodes()
            .next()
            .unwrap()
            .get_node_handle()
            .unwrap()
            .with(|node| {
                node.state()
                    .epoch_store_for_testing()
                    .epoch_start_state()
                    .epoch_start_timestamp_ms()
            });

        // We are going to enter safe mode so set the expectation right.
        test_cluster.set_safe_mode_expected(true);

        // Wait for epoch change to happen. This epoch we should also experience a framework
        // upgrade that upgrades the framework to the base one (which doesn't abort), and thus
        // a protocol version increment.
        let system_state = test_cluster.wait_for_epoch(Some(1)).await;
        assert_eq!(system_state.epoch(), 1);
        assert_eq!(system_state.protocol_version(), FINISH); // protocol version increments
        assert!(system_state.safe_mode()); // enters safe mode
        assert!(system_state.epoch_start_timestamp_ms() >= genesis_epoch_start_time + 20000);

        // wait_for_epoch only waits for the fullnode. Every validator must finish
        // entering safe mode before we clear its safe-mode expectation.
        test_cluster.wait_for_epoch_all_nodes(1).await;

        // We are getting out of safe mode soon.
        test_cluster.set_safe_mode_expected(false);

        // This epoch change should execute successfully without any upgrade and get us out of safe mode.
        let system_state = test_cluster.wait_for_epoch(Some(2)).await;
        assert_eq!(system_state.epoch(), 2);
        assert_eq!(system_state.protocol_version(), FINISH); // protocol version stays the same
        assert!(!system_state.safe_mode()); // out of safe mode
    }

    #[sim_test]
    async fn sui_system_mock_smoke_test() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_bridge_for_testing(false);
            // The mock sui system packages cannot store post-quantum keys.
            config.set_validator_pq_pubkeys_for_testing(false);
            config.set_consensus_pq_block_witnesses_for_testing(false);
            config
        });

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, START,
            ))
            .with_objects([sui_system_package_object("mock_sui_systems/base").await])
            .build()
            .await;
        // Make sure we can survive at least one epoch.
        test_cluster.wait_for_epoch(None).await;
    }

    #[sim_test]
    async fn sui_system_state_shallow_upgrade_test() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_bridge_for_testing(false);
            // The mock sui system packages cannot store post-quantum keys.
            config.set_validator_pq_pubkeys_for_testing(false);
            config.set_consensus_pq_block_witnesses_for_testing(false);
            config
        });

        override_sui_system_modules("mock_sui_systems/shallow_upgrade").await;

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .with_objects([sui_system_package_object("mock_sui_systems/base").await])
            .build()
            .await;
        // Wait for the upgrade to finish. After the upgrade, the new framework will be installed,
        // but the system state object hasn't been upgraded yet.
        let system_state = test_cluster.wait_for_epoch(Some(1)).await;
        assert_eq!(system_state.protocol_version(), FINISH);
        assert_eq!(
            system_state.system_state_version(),
            SUI_SYSTEM_STATE_SIM_TEST_V1
        );
        assert!(matches!(system_state, SuiSystemState::SimTestV1(_)));

        // The system state object will be upgraded next time we execute advance_epoch transaction
        // at epoch boundary.
        let system_state = test_cluster.wait_for_epoch(Some(2)).await;
        assert_eq!(
            system_state.system_state_version(),
            SUI_SYSTEM_STATE_SIM_TEST_SHALLOW_V2
        );
        assert!(matches!(system_state, SuiSystemState::SimTestShallowV2(_)));
    }

    #[sim_test]
    async fn sui_system_state_deep_upgrade_test() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_bridge_for_testing(false);
            // The mock sui system packages cannot store post-quantum keys.
            config.set_validator_pq_pubkeys_for_testing(false);
            config.set_consensus_pq_block_witnesses_for_testing(false);
            config
        });

        override_sui_system_modules("mock_sui_systems/deep_upgrade").await;

        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .with_objects([sui_system_package_object("mock_sui_systems/base").await])
            .build()
            .await;
        // Wait for the upgrade to finish. After the upgrade, the new framework will be installed,
        // but the system state object hasn't been upgraded yet.
        let system_state = test_cluster.wait_for_epoch(Some(1)).await;
        assert_eq!(system_state.protocol_version(), FINISH);
        assert_eq!(
            system_state.system_state_version(),
            SUI_SYSTEM_STATE_SIM_TEST_V1
        );
        if let SuiSystemState::SimTestV1(inner) = system_state {
            // Make sure we have 1 inactive validator for latter testing.
            assert_eq!(inner.validators.inactive_validators.size, 1);
            get_validator_from_table(
                test_cluster
                    .fullnode_handle
                    .sui_node
                    .state()
                    .get_object_store()
                    .as_ref(),
                inner.validators.inactive_validators.id,
                &ID::new(ObjectID::ZERO),
            )
            .unwrap();
        } else {
            panic!("Expecting SimTestV1 type");
        }

        // The system state object will be upgraded next time we execute advance_epoch transaction
        // at epoch boundary.
        let system_state = test_cluster.wait_for_epoch(Some(2)).await;
        assert_eq!(
            system_state.system_state_version(),
            SUI_SYSTEM_STATE_SIM_TEST_DEEP_V2
        );
        if let SuiSystemState::SimTestDeepV2(inner) = system_state {
            // Make sure we have 1 inactive validator for latter testing.
            assert_eq!(inner.validators.inactive_validators.size, 1);
            get_validator_from_table(
                test_cluster
                    .fullnode_handle
                    .sui_node
                    .state()
                    .get_object_store()
                    .as_ref(),
                inner.validators.inactive_validators.id,
                &ID::new(ObjectID::ZERO),
            )
            .unwrap();
        } else {
            panic!("Expecting SimTestDeepV2 type");
        }
    }

    #[sim_test]
    async fn sui_system_state_production_upgrade_test() {
        // Use this test to test a real sui system state upgrade. To make this test work,
        // put the new sui system in a new path and point to it in the override.
        // It's important to also handle the new protocol version in protocol-config/lib.rs.
        // The MAX_PROTOCOL_VERSION must not be changed yet when testing this.
        let test_cluster = upgrade_test_cluster_builder()
            .with_supported_protocol_versions(SupportedProtocolVersions::new_for_testing(
                START, FINISH,
            ))
            .build()
            .await;
        // TODO: Replace the path with the new framework path when we test it for real.
        override_sui_system_modules("../../../sui-framework/packages/sui-system").await;
        // Wait for the upgrade to finish. After the upgrade, the new framework will be installed,
        // but the system state object hasn't been upgraded yet.
        let system_state = test_cluster.wait_for_epoch(Some(1)).await;
        assert_eq!(system_state.protocol_version(), FINISH);

        // The system state object will be upgraded next time we execute advance_epoch transaction
        // at epoch boundary.
        let system_state = test_cluster.wait_for_epoch(Some(2)).await;
        if let SuiSystemState::V2(inner) = system_state {
            assert_eq!(inner.parameters.min_validator_count, 4);
        } else {
            unreachable!("Unexpected sui system state version");
        }
    }

    async fn monitor_version_change(test_cluster: &TestCluster, final_version: u64) {
        let system_state = test_cluster.wait_for_epoch(Some(1)).await;
        assert_eq!(system_state.protocol_version(), final_version);
        // End this at the end of epoch 2 since tests expect so.
        test_cluster.wait_for_epoch(Some(2)).await;
    }

    async fn override_sui_system_modules(path: &str) {
        framework_injection::set_override(SUI_SYSTEM_PACKAGE_ID, sui_system_modules(path).await);
    }

    fn override_sui_system_modules_cb(f: framework_injection::PackageUpgradeCallback) {
        framework_injection::set_override_cb(SUI_SYSTEM_PACKAGE_ID, f);
    }

    /// Get compiled modules for Sui System, built from fixture `fixture` in the
    /// `framework_upgrades` directory.
    async fn sui_system_modules(fixture: &str) -> Vec<CompiledModule> {
        fixture_package(fixture)
            .await
            .get_sui_system_modules()
            .cloned()
            .collect()
    }

    /// Like `sui_system_modules`, but package the modules in an `Object`.
    async fn sui_system_package_object(fixture: &str) -> Object {
        Object::new_package(
            &sui_system_modules(fixture).await,
            TransactionDigest::genesis_marker(),
            &ProtocolConfig::get_for_version(FINISH.into(), Chain::Unknown),
            &[
                BuiltInFramework::get_package_by_id(&MOVE_STDLIB_PACKAGE_ID).genesis_move_package(),
                BuiltInFramework::get_package_by_id(&SUI_FRAMEWORK_PACKAGE_ID)
                    .genesis_move_package(),
            ],
        )
        .unwrap()
    }

    /// Get root compiled modules, built from fixture `fixture` in the `framework_upgrades`
    /// directory.
    async fn fixture_modules(fixture: &str) -> Vec<CompiledModule> {
        fixture_package(fixture).await.into_modules()
    }

    async fn fixture_package(fixture: &str) -> CompiledPackage {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut package = root.clone();
        package.extend(["tests", "framework_upgrades", fixture]);

        // Determine how to build the fixture.
        let build_kind = BuildKind::from(fixture);
        let tempdir = TempDir::new().unwrap();

        let project_path = match build_kind {
            BuildKind::ExtendSuiSystem | BuildKind::TempDir => {
                let tempdir_path = tempdir.path();

                let sui_packages_path = root.join("../sui-framework/packages");

                // Copy the whole `sui-framework/packages` into the tempdir under `/system-packages/*`
                copy_dir_all(&sui_packages_path, &tempdir_path.join("system-packages")).unwrap();

                let project_path = tempdir_path.join("tmp-test");

                // Copy `sui_system` into the project (we copy that first, before we paste the actual project).
                // The project lives in `/${fixture}/`, so we copy sui-system move files into `/fixture/sources/`
                if build_kind == BuildKind::ExtendSuiSystem {
                    copy_dir_all(
                        &sui_packages_path.join("sui-system/sources"),
                        project_path.join("sources"),
                    )
                    .unwrap();
                }

                copy_dir_all(&package, &project_path).unwrap();

                project_path
            }
            BuildKind::InPlace => package,
        };

        let mut config = BuildConfig::new_for_testing();
        config.run_bytecode_verifier = true;
        config.build_async(&project_path).await.unwrap()
    }

    // Recursively copy a directory and all its contents
    // Copied from `sui/tests/cli_tests.rs`
    fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> io::Result<()> {
        fs::create_dir_all(&dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            if ty.is_dir() {
                copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
            } else {
                fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
            }
        }
        Ok(())
    }
}
