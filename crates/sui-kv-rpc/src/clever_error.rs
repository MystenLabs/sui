// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Clever error rendering for the Move aborts in the effects of checkpointed transactions, and of
//! the transactions `ExecuteTransaction` submits.
//!
//! A clever abort code packs a source line number and two indexes into the constant pool of the
//! aborting module. Decoding it needs that module's bytecode at the version the transaction ran
//! against.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use move_command_line_common::error_bitset::ErrorBitset;
use sui_package_resolver::Package;
use sui_package_resolver::PackageStore;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::proto::sui::rpc::v2::Checkpoint;
use sui_rpc::proto::sui::rpc::v2::CleverError;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::MoveAbort;
use sui_rpc::proto::sui::rpc::v2::TransactionEffects;
use sui_rpc::proto::sui::rpc::v2::execution_error::ErrorDetails;
use sui_rpc_api::grpc::v2::{abort_locations_name_storage_id, clever_error_to_proto};
use sui_types::base_types::EpochId;
use sui_types::base_types::ObjectID;
use sui_types::is_system_package;
use tokio::sync::OnceCell;

use crate::PackageResolver;
use crate::bigtable_client::BigTableClient;
use crate::v2::get_protocol_config::epoch_protocol_version;
use crate::v2::move_package_service::load_package_version;

/// The path of `MoveAbort.clever_error` within `TransactionEffects`.
static CLEVER_ERROR_PATH: LazyLock<String> = LazyLock::new(|| {
    TransactionEffects::path_builder()
        .status()
        .error()
        .abort()
        .clever_error()
        .finish()
});

/// One package load that every abort in a response needing that package waits on. It holds
/// `None` when the package cannot be loaded.
type SharedPackageLoad = Arc<OnceCell<Option<Arc<Package>>>>;

/// What a [`SharedPackageLoad`] loads.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PackageLoad {
    /// An ordinary package, which never changes at its ID.
    Ordinary(ObjectID),
    /// The version of a system package that the transactions of an epoch ran against.
    SystemInEpoch {
        package_id: ObjectID,
        epoch: EpochId,
    },
    /// One version of a system package, which epochs without an upgrade between them share.
    SystemVersion { package_id: ObjectID, version: u64 },
}

/// Where a transaction whose effects are rendered executed: `epoch` decides the system package
/// versions its clever error is resolved against, `checkpoint` locates them, and the protocol
/// version of `epoch` decides whether its abort names the aborting package by storage ID.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ExecutedAt {
    /// A checkpoint of `epoch` at or below the served height: the transaction's own, or, for a
    /// transaction no indexed checkpoint holds yet, the served checkpoint. `None` when no such
    /// checkpoint is known, which leaves the clever error of an abort in a system package unset.
    pub(crate) checkpoint: Option<u64>,
    pub(crate) epoch: EpochId,
}

/// Renders the clever errors of the Move aborts in the effects one response returns. Each
/// response builds its own, because it shares each package load among the aborts that need it.
///
/// A clever error is optional: when the aborting package's version cannot be loaded, or cannot
/// be determined for certain, `clever_error` stays unset and the raw abort code remains.
pub(crate) struct CleverErrorResolver {
    client: BigTableClient,
    resolver: PackageResolver,
    loads: Mutex<HashMap<PackageLoad, SharedPackageLoad>>,
    /// Per epoch, whether its aborts name the aborting package by storage ID.
    abort_locations: Mutex<HashMap<EpochId, Arc<OnceCell<bool>>>>,
}

impl CleverErrorResolver {
    pub(crate) fn new(client: BigTableClient, resolver: PackageResolver) -> Self {
        Self {
            client,
            resolver,
            loads: Mutex::default(),
            abort_locations: Mutex::default(),
        }
    }

    /// The shared load of `load`, the same for every caller in this response.
    fn shared_load(&self, load: PackageLoad) -> SharedPackageLoad {
        self.loads
            .lock()
            .expect("CleverErrorResolver loads mutex poisoned")
            .entry(load)
            .or_default()
            .clone()
    }

    /// Set the clever error of the Move abort in `effects`, rendered under `effects_mask`, of a
    /// transaction executed at `executed_at`, if the mask asks for it.
    pub(crate) async fn render(
        &self,
        effects: &mut TransactionEffects,
        effects_mask: &FieldMaskTree,
        executed_at: ExecutedAt,
    ) {
        if !effects_mask.contains(CLEVER_ERROR_PATH.as_str()) {
            return;
        }
        let Some(move_abort) = effects
            .status
            .as_mut()
            .and_then(|status| status.error.as_mut())
            .and_then(|error| match &mut error.error_details {
                Some(ErrorDetails::Abort(move_abort)) => Some(move_abort),
                _ => None,
            })
        else {
            return;
        };
        move_abort.clever_error = self.resolve(move_abort, executed_at).await;
    }

    /// [`Self::render`] for the effects of every transaction of `message`, a checkpoint executed
    /// at `executed_at` and rendered under `read_mask`.
    pub(crate) async fn render_checkpoint(
        &self,
        message: &mut Checkpoint,
        read_mask: &FieldMaskTree,
        executed_at: ExecutedAt,
    ) {
        let Some(effects_mask) = read_mask
            .subtree(Checkpoint::TRANSACTIONS_FIELD.name)
            .and_then(|mask| mask.subtree(ExecutedTransaction::EFFECTS_FIELD.name))
        else {
            return;
        };
        if !effects_mask.contains(CLEVER_ERROR_PATH.as_str()) {
            return;
        }
        futures::future::join_all(
            message
                .transactions
                .iter_mut()
                .filter_map(|transaction| transaction.effects.as_mut())
                .map(|effects| self.render(effects, &effects_mask, executed_at)),
        )
        .await;
    }

    async fn resolve(
        &self,
        move_abort: &MoveAbort,
        executed_at: ExecutedAt,
    ) -> Option<CleverError> {
        let abort_code = move_abort.abort_code();
        // An abort code that is not a clever error needs no package.
        ErrorBitset::from_u64(abort_code)?;
        let location = move_abort.location.as_ref()?;
        let package_id = location.package().parse::<ObjectID>().ok()?;
        let package = self.aborting_package(package_id, executed_at).await?;
        let clever_error = package.resolve_clever_error(location.module(), abort_code)?;
        if !is_system_package(package_id)
            && !self
                .ordinary_abort_location_names_its_version(&package, location.module(), executed_at)
                .await
        {
            return None;
        }

        Some(clever_error_to_proto(clever_error))
    }

    /// The package `package_id` at the version a transaction executed at `executed_at` ran
    /// against.
    ///
    /// The package at an ID never changes, except for system packages, which an upgrade replaces
    /// in place.
    async fn aborting_package(
        &self,
        package_id: ObjectID,
        executed_at: ExecutedAt,
    ) -> Option<Arc<Package>> {
        if is_system_package(package_id) {
            self.system_package_in_epoch(package_id, executed_at).await
        } else {
            self.shared_load(PackageLoad::Ordinary(package_id))
                .get_or_init(|| async {
                    self.resolver
                        .package_store()
                        .fetch(package_id.into())
                        .await
                        .ok()
                })
                .await
                .clone()
        }
    }

    /// Whether a Move abort in `module`, whose location names the ordinary package `package`,
    /// from a transaction executed at `executed_at`, ran in `package`'s code. `false` when that
    /// cannot be told.
    ///
    /// A location naming a later version of an upgraded package, whose ID only a storage ID
    /// location can name, names it exactly. A location naming the package's first version, whose
    /// storage ID is its modules' runtime ID, may instead name a later version's code (see
    /// [`abort_locations_name_storage_id`]), so it needs the protocol version of the
    /// transaction's epoch.
    async fn ordinary_abort_location_names_its_version(
        &self,
        package: &Package,
        module: &str,
        executed_at: ExecutedAt,
    ) -> bool {
        let Ok(module) = package.module(module) else {
            return false;
        };
        if *module.bytecode().address() != package.storage_id() {
            return true;
        }
        let answer = self
            .abort_locations
            .lock()
            .expect("CleverErrorResolver abort_locations mutex poisoned")
            .entry(executed_at.epoch)
            .or_default()
            .clone();
        *answer
            .get_or_init(|| async {
                // A checkpointed transaction's epoch started at or below the served height, which
                // bounds the epoch-start pipeline, so its row is written. An executed transaction's
                // epoch can be newer than the served epoch, and its row then may not be written.
                epoch_protocol_version(&self.client, executed_at.epoch)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(abort_locations_name_storage_id)
            })
            .await
    }

    /// System package `package_id` at the version the transactions of `executed_at`'s epoch ran
    /// against.
    ///
    /// Only the end-of-epoch transaction upgrades system packages, and it is the last
    /// transaction of its epoch's last checkpoint. Every transaction of an epoch, the
    /// end-of-epoch transaction included, therefore ran against the version in force at the end
    /// of the checkpoint before its own, which is the same for every checkpoint of the epoch.
    /// `executed_at.checkpoint` is a checkpoint of the epoch at or below the served height, so
    /// the `packages` rows through the checkpoint before it are written. Without one, the version
    /// is unknown.
    async fn system_package_in_epoch(
        &self,
        package_id: ObjectID,
        executed_at: ExecutedAt,
    ) -> Option<Arc<Package>> {
        // Returning before the shared load leaves it unset for a caller that has a checkpoint.
        let checkpoint = executed_at.checkpoint?;
        let load = self.shared_load(PackageLoad::SystemInEpoch {
            package_id,
            epoch: executed_at.epoch,
        });
        load.get_or_init(|| async {
            // Only genesis, which cannot abort, is in checkpoint 0. A transaction executed while
            // the replica serves only checkpoint 0 gets no clever error from a system package.
            let previous_checkpoint = checkpoint.checked_sub(1)?;
            let data = self
                .client
                .get_package_latest(package_id, previous_checkpoint)
                .await
                .ok()??;
            let load = self.shared_load(PackageLoad::SystemVersion {
                package_id,
                version: data.package_version,
            });
            load.get_or_init(|| async {
                let package = load_package_version(self.client.clone(), data).await.ok()?;
                Package::read_from_package(&package).ok().map(Arc::new)
            })
            .await
            .clone()
        })
        .await
        .clone()
    }
}

/// Move aborts with clever errors, for the tests of every method that renders them.
#[cfg(test)]
pub(crate) mod testing {
    use move_binary_format::file_format::{CompiledModule, Constant, SignatureToken, empty_module};
    use move_command_line_common::error_bitset::ErrorBitsetBuilder;
    use move_core_types::account_address::AccountAddress;
    use move_core_types::identifier::Identifier;
    use move_core_types::language_storage::ModuleId;
    use sui_rpc::proto::sui::rpc::v2::execution_error::ErrorDetails;
    use sui_rpc::proto::sui::rpc::v2::{CleverError, ExecutedTransaction, MoveAbort, clever_error};
    use sui_types::base_types::ObjectID;
    use sui_types::execution_status::{
        ExecutionErrorKind, ExecutionFailure, ExecutionStatus, MoveLocation,
    };

    /// The source line and error code [`clever_abort_code`] packs.
    const LINE: u16 = 7;
    const ERROR_CODE: u8 = 3;

    /// Module `a` at `address`, whose constant pool holds the name `name` at index 0 and the
    /// value `value` at index 1, the indexes [`clever_abort_code`] names.
    pub(crate) fn module(address: ObjectID, name: &str, value: u64) -> CompiledModule {
        let mut module = empty_module();
        module.identifiers[0] = Identifier::new("a").unwrap();
        module.address_identifiers[0] = AccountAddress::from(address);
        module.constant_pool = vec![
            Constant {
                type_: SignatureToken::Vector(Box::new(SignatureToken::U8)),
                data: bcs::to_bytes(name.as_bytes()).unwrap(),
            },
            Constant {
                type_: SignatureToken::U64,
                data: bcs::to_bytes(&value).unwrap(),
            },
        ];
        module
    }

    pub(crate) fn clever_abort_code() -> u64 {
        let mut builder = ErrorBitsetBuilder::new(LINE);
        builder.with_error_code(ERROR_CODE);
        builder.with_identifier_index(0);
        builder.with_constant_index(1);
        builder.build().bits()
    }

    /// The clever error [`clever_abort_code`] renders in a module built by [`module`].
    pub(crate) fn expected(name: &str, value: u64) -> Option<CleverError> {
        let mut clever_error = CleverError::default();
        clever_error.constant_name = Some(name.to_owned());
        clever_error.value = Some(clever_error::Value::Rendered(value.to_string()));
        clever_error.error_code = Some(ERROR_CODE.into());
        clever_error.line_number = Some(LINE.into());
        Some(clever_error)
    }

    /// The Move abort in the effects of `transaction`.
    pub(crate) fn move_abort_of(transaction: &ExecutedTransaction) -> &MoveAbort {
        let details = transaction
            .effects
            .as_ref()
            .and_then(|effects| effects.status.as_ref())
            .and_then(|status| status.error.as_ref())
            .and_then(|error| error.error_details.as_ref());
        match details {
            Some(ErrorDetails::Abort(move_abort)) => move_abort,
            other => panic!("expected a Move abort, got {other:?}"),
        }
    }

    pub(crate) fn clever_error_of(transaction: &ExecutedTransaction) -> Option<CleverError> {
        move_abort_of(transaction).clever_error.clone()
    }

    /// A transaction status that aborts with `abort_code` in module `a` of `package_id`.
    pub(crate) fn move_abort(package_id: ObjectID, abort_code: u64) -> ExecutionStatus {
        let location = MoveLocation {
            module: ModuleId::new(package_id.into(), Identifier::new("a").unwrap()),
            function: 0,
            instruction: 0,
            function_name: Some("f".to_owned()),
        };
        ExecutionStatus::Failure(ExecutionFailure::new(
            ExecutionErrorKind::MoveAbort(location, abort_code),
            Some(0),
        ))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use futures::TryStreamExt;
    use mysten_common::ZipDebugEqIteratorExt;
    use sui_kvstore::tables;
    use sui_kvstore::testing::{MockBigtableServer, insert_checkpoint_rows};
    use sui_protocol_config::ProtocolConfig;
    use sui_rpc::field::{FieldMask, FieldMaskUtil};
    use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId;
    use sui_rpc::proto::sui::rpc::v2::{
        BatchGetTransactionsRequest, GetCheckpointRequest, GetTransactionRequest,
        ListCheckpointsRequest, ListTransactionsRequest,
    };
    use sui_types::base_types::SequenceNumber;
    use sui_types::digests::TransactionDigest;
    use sui_types::effects::TransactionEffectsAPI;
    use sui_types::execution_status::ExecutionStatus;
    use sui_types::full_checkpoint_content::Checkpoint as FullCheckpoint;
    use sui_types::move_package::MovePackage;
    use sui_types::object::{Data, Object};
    use sui_types::storage::ObjectKey;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;
    use sui_types::{MOVE_STDLIB_PACKAGE_ID, SUI_FRAMEWORK_PACKAGE_ID, SUI_SYSTEM_PACKAGE_ID};

    use super::testing::{
        clever_abort_code, clever_error_of, expected, module, move_abort, move_abort_of,
    };
    use super::*;
    use crate::config::StagesConfig;
    use crate::operation::QueryContext;
    use crate::v2::get_checkpoint::get_checkpoint;
    use crate::v2::get_transaction::{batch_get_transactions, get_transaction};
    use crate::v2::list_checkpoints::list_checkpoints;
    use crate::v2::list_transactions::list_transactions;
    use crate::v2::test_utils::{
        UNBOUNDED_SERVED_HEIGHT, ascending_options, insert_epoch_protocol_version,
        query_context_with_mock_and_registry,
    };

    /// The checkpoint whose end-of-epoch transaction upgrades `0x1` from version 1 to version 2.
    const UPGRADE_CHECKPOINT: u64 = 10;
    /// The last checkpoint of the fixture. Every checkpoint holds one transaction.
    const LAST_CHECKPOINT: u64 = UPGRADE_CHECKPOINT + 1;
    /// Checkpoints whose transaction aborts in `0x1` with a clever error.
    const STDLIB_ABORTS: [u64; 3] = [5, UPGRADE_CHECKPOINT, UPGRADE_CHECKPOINT + 1];
    /// The checkpoint whose transaction aborts in an ordinary package with a clever error.
    const ORDINARY_ABORT: u64 = 6;
    /// The checkpoint whose transaction aborts in `0x2` with a clever error. The `packages` row
    /// of `0x2` names a version whose object is not stored.
    const UNSTORED_VERSION_ABORT: u64 = 7;
    /// The checkpoint whose transaction aborts in `0x3` with a clever error. `0x3` has no
    /// `packages` row.
    const UNPUBLISHED_ABORT: u64 = 8;
    /// The checkpoint whose transaction aborts in `0x1` with an abort code that is not a clever
    /// error.
    const PLAIN_ABORT: u64 = 9;
    /// The checkpoint whose two transactions both abort in an ordinary package with a clever
    /// error.
    const TWO_ORDINARY_ABORTS: u64 = 4;
    /// The checkpoint whose transaction aborts with a clever error in version 2 of the ordinary
    /// package, at its own storage ID.
    const UPGRADED_ORDINARY_ABORT: u64 = 3;

    /// The protocol version of epoch 0, whose aborts name packages by storage ID.
    const PROTOCOL_VERSION: u64 = 48;

    fn ordinary_package_id() -> ObjectID {
        ObjectID::from_single_byte(0xAA)
    }

    /// The storage ID of version 2 of the ordinary package.
    fn upgraded_package_id() -> ObjectID {
        ObjectID::from_single_byte(0xBB)
    }

    /// The status of the transaction in `checkpoint`, if it aborts.
    fn abort_in(checkpoint: u64) -> Option<ExecutionStatus> {
        let clever = clever_abort_code();
        Some(match checkpoint {
            checkpoint if STDLIB_ABORTS.contains(&checkpoint) => {
                move_abort(MOVE_STDLIB_PACKAGE_ID, clever)
            }
            ORDINARY_ABORT | TWO_ORDINARY_ABORTS => move_abort(ordinary_package_id(), clever),
            UPGRADED_ORDINARY_ABORT => move_abort(upgraded_package_id(), clever),
            UNSTORED_VERSION_ABORT => move_abort(SUI_FRAMEWORK_PACKAGE_ID, clever),
            UNPUBLISHED_ABORT => move_abort(SUI_SYSTEM_PACKAGE_ID, clever),
            PLAIN_ABORT => move_abort(MOVE_STDLIB_PACKAGE_ID, 3),
            _ => return None,
        })
    }

    async fn insert_object(mock: &MockBigtableServer, object: &Object) {
        mock.insert_row(
            tables::objects::NAME,
            Bytes::from(tables::objects::encode_key(&ObjectKey(
                object.id(),
                object.version(),
            ))),
            tables::objects::encode(object).unwrap(),
        )
        .await;
    }

    /// Checkpoints 0 through [`LAST_CHECKPOINT`], one transaction each except
    /// [`TWO_ORDINARY_ABORTS`], whose transactions abort as [`abort_in`] says. Genesis, in
    /// checkpoint 0, published `0x1` at version 1 and `0x2`,
    /// whose object is not stored. The end-of-epoch transaction of [`UPGRADE_CHECKPOINT`]
    /// ended epoch 0 and upgraded `0x1` to version 2, and the later checkpoints are in epoch 1.
    /// Each version of `0x1` names its clever error after itself.
    struct Fixture {
        ctx: QueryContext,
        mock: MockBigtableServer,
        server: tokio::task::JoinHandle<()>,
        checkpoints: Vec<FullCheckpoint>,
    }

    impl Fixture {
        async fn new() -> Self {
            let (ctx, _registry, mock, server) =
                query_context_with_mock_and_registry("clever_error", LAST_CHECKPOINT + 1).await;

            for (package_id, version, checkpoint, name) in [
                (MOVE_STDLIB_PACKAGE_ID, 1, 0, Some("EVersionOne")),
                (
                    MOVE_STDLIB_PACKAGE_ID,
                    2,
                    UPGRADE_CHECKPOINT,
                    Some("EVersionTwo"),
                ),
                (SUI_FRAMEWORK_PACKAGE_ID, 1, 0, None),
            ] {
                if let Some(name) = name {
                    let package = Object::new_system_package(
                        &[module(package_id, name, version)],
                        SequenceNumber::from_u64(version),
                        vec![],
                        TransactionDigest::genesis_marker(),
                    );
                    insert_object(&mock, &package).await;
                }
                mock.insert_row(
                    tables::packages::NAME,
                    Bytes::from(tables::packages::encode_key(package_id.as_ref(), version)),
                    tables::packages::encode(checkpoint, package_id.as_ref(), true),
                )
                .await;
            }
            let ordinary = Object::new_package_for_testing(
                &[module(ordinary_package_id(), "EOrdinary", 1)],
                TransactionDigest::genesis_marker(),
                Vec::<MovePackage>::new(),
            )
            .unwrap();
            insert_object(&mock, &ordinary).await;
            let Data::Package(ordinary_package) = &ordinary.data else {
                unreachable!("new_package_for_testing builds a package");
            };
            let upgraded = Object::new_package_from_data(
                Data::Package(
                    ordinary_package
                        .new_upgraded(
                            upgraded_package_id(),
                            &[module(ordinary_package_id(), "EUpgraded", 2)],
                            &ProtocolConfig::get_for_max_version_UNSAFE(),
                            [],
                        )
                        .unwrap(),
                ),
                TransactionDigest::genesis_marker(),
            );
            insert_object(&mock, &upgraded).await;
            // Epoch 0 names packages by storage ID. Epoch 1 has no row, so its protocol version
            // is unknown.
            insert_epoch_protocol_version(&mock, 0, PROTOCOL_VERSION).await;

            let mut builder = TestCheckpointBuilder::new(0);
            let mut checkpoints = Vec::new();
            for sequence_number in 0..=LAST_CHECKPOINT {
                let epoch = if sequence_number > UPGRADE_CHECKPOINT {
                    1
                } else {
                    0
                };
                builder = builder.with_epoch(epoch);
                let transactions = if sequence_number == TWO_ORDINARY_ABORTS {
                    2
                } else {
                    1
                };
                for _ in 0..transactions {
                    builder = builder.start_transaction(0).finish_transaction();
                }
                let mut checkpoint = builder.build_checkpoint();
                for transaction in &mut checkpoint.transactions {
                    *transaction.effects.executed_epoch_mut_for_testing() = epoch;
                }
                if let Some(status) = abort_in(sequence_number) {
                    for transaction in &mut checkpoint.transactions {
                        *transaction.effects.status_mut_for_testing() = status.clone();
                    }
                }
                insert_checkpoint_rows(&mock, &checkpoint).await;
                checkpoints.push(checkpoint);
            }

            Self {
                ctx,
                mock,
                server,
                checkpoints,
            }
        }

        fn digest(&self, checkpoint: u64) -> TransactionDigest {
            self.checkpoints[checkpoint as usize].transactions[0]
                .transaction
                .digest()
        }

        /// GetTransaction of the transaction in `checkpoint`, under `read_mask`.
        async fn get_transaction(&self, checkpoint: u64, read_mask: &str) -> ExecutedTransaction {
            let mut request = GetTransactionRequest::default();
            request.digest = Some(self.digest(checkpoint).to_string());
            request.read_mask = Some(FieldMask::from_str(read_mask));
            get_transaction(
                self.ctx.client().clone(),
                &StagesConfig::default(),
                UNBOUNDED_SERVED_HEIGHT,
                request,
                self.ctx.package_resolver(),
            )
            .await
            .expect("GetTransaction succeeds")
            .transaction
            .expect("response carries the transaction")
        }

        /// The clever error GetTransaction renders for the transaction in `checkpoint`.
        async fn clever_error_in(&self, checkpoint: u64) -> Option<CleverError> {
            clever_error_of(&self.get_transaction(checkpoint, "effects.status").await)
        }

        /// The clever error `resolver` renders for the transaction in `checkpoint`, as if it
        /// executed at `executed_at`.
        async fn clever_error_rendered_by(
            &self,
            resolver: &CleverErrorResolver,
            checkpoint: u64,
            executed_at: ExecutedAt,
        ) -> Option<CleverError> {
            let mut transaction = self.get_transaction(checkpoint, "effects.status").await;
            let effects = transaction.effects.as_mut().expect("effects are requested");
            let effects_mask = FieldMaskTree::from(FieldMask::from_str("status"));
            resolver.render(effects, &effects_mask, executed_at).await;
            clever_error_of(&transaction)
        }

        /// The tables of the reads made since the last call.
        async fn tables_read(&self) -> Vec<String> {
            let tables = self
                .mock
                .read_rows_calls()
                .await
                .into_iter()
                .map(|call| call.table)
                .collect();
            self.mock.clear_read_rows_calls().await;
            tables
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    #[tokio::test]
    async fn ordinary_package_abort_renders() {
        let fixture = Fixture::new().await;
        assert_eq!(
            fixture.clever_error_in(ORDINARY_ABORT).await,
            expected("EOrdinary", 1),
        );
    }

    /// Before `resolve_abort_locations_to_package_id`, an abort named an upgraded package's
    /// first version even when a later version aborted, so an abort located at an ordinary
    /// package's first version omits its clever error in such an epoch. An abort located at a
    /// later version, which only a storage ID location can name, and an abort in a system
    /// package, which keeps one ID across upgrades, still render.
    #[tokio::test]
    async fn ordinary_package_abort_before_storage_id_locations_omits_clever_error() {
        let fixture = Fixture::new().await;
        insert_epoch_protocol_version(&fixture.mock, 0, 47).await;

        let transaction = fixture
            .get_transaction(ORDINARY_ABORT, "effects.status")
            .await;
        assert_eq!(
            move_abort_of(&transaction).abort_code,
            Some(clever_abort_code()),
        );
        assert_eq!(clever_error_of(&transaction), None);
        assert_eq!(fixture.clever_error_in(5).await, expected("EVersionOne", 1));
        assert_eq!(
            fixture.clever_error_in(UPGRADED_ORDINARY_ABORT).await,
            expected("EUpgraded", 2),
        );
    }

    /// Within one response, each epoch's protocol version decides alone whether an abort located
    /// at an ordinary package's first version renders, and an epoch whose protocol version is
    /// unknown omits the clever error.
    #[tokio::test]
    async fn abort_location_check_is_per_epoch() {
        let fixture = Fixture::new().await;
        let mut effects = fixture
            .get_transaction(ORDINARY_ABORT, "effects.status")
            .await
            .effects
            .expect("effects are requested");
        let effects_mask = FieldMaskTree::from(FieldMask::from_str("status"));
        let resolver = CleverErrorResolver::new(
            fixture.ctx.client().clone(),
            fixture.ctx.package_resolver().clone(),
        );
        for (epoch, expected_clever_error) in [
            (0, expected("EOrdinary", 1)),
            (1, None),
            (0, expected("EOrdinary", 1)),
        ] {
            let executed_at = ExecutedAt {
                checkpoint: Some(ORDINARY_ABORT),
                epoch,
            };
            resolver
                .render(&mut effects, &effects_mask, executed_at)
                .await;
            let Some(ErrorDetails::Abort(move_abort)) = effects
                .status
                .as_ref()
                .and_then(|status| status.error.as_ref())
                .and_then(|error| error.error_details.as_ref())
            else {
                panic!("expected a Move abort");
            };
            assert_eq!(
                move_abort.clever_error, expected_clever_error,
                "epoch {epoch}"
            );
        }
    }

    /// Without a checkpoint of its epoch, as for a transaction that `ExecuteTransaction` submits
    /// in an epoch the replica does not serve, an abort in an ordinary package renders and an
    /// abort in a system package does not. A later abort in the same response that has a
    /// checkpoint still loads the system package.
    #[tokio::test]
    async fn without_a_checkpoint_only_ordinary_package_aborts_render() {
        let fixture = Fixture::new().await;
        let resolver = CleverErrorResolver::new(
            fixture.ctx.client().clone(),
            fixture.ctx.package_resolver().clone(),
        );
        let without_checkpoint = ExecutedAt {
            checkpoint: None,
            epoch: 0,
        };
        let stdlib_abort = STDLIB_ABORTS[0];

        assert_eq!(
            fixture
                .clever_error_rendered_by(&resolver, ORDINARY_ABORT, without_checkpoint)
                .await,
            expected("EOrdinary", 1),
        );
        assert_eq!(
            fixture
                .clever_error_rendered_by(&resolver, stdlib_abort, without_checkpoint)
                .await,
            None,
        );
        let with_checkpoint = ExecutedAt {
            checkpoint: Some(stdlib_abort),
            epoch: 0,
        };
        assert_eq!(
            fixture
                .clever_error_rendered_by(&resolver, stdlib_abort, with_checkpoint)
                .await,
            expected("EVersionOne", 1),
        );
    }

    /// Aborts in one response that need the same ordinary package share one load of it, even
    /// when they are rendered concurrently.
    #[tokio::test]
    async fn aborts_in_one_response_share_a_package_load() {
        let fixture = Fixture::new().await;
        fixture.tables_read().await;

        let mut request = GetCheckpointRequest::default();
        request.checkpoint_id = Some(CheckpointId::SequenceNumber(TWO_ORDINARY_ABORTS));
        request.read_mask = Some(FieldMask::from_str("transactions.effects.status"));
        let message = get_checkpoint(
            fixture.ctx.client().clone(),
            &StagesConfig::default(),
            UNBOUNDED_SERVED_HEIGHT,
            request,
            fixture.ctx.package_resolver(),
        )
        .await
        .expect("GetCheckpoint succeeds")
        .checkpoint
        .expect("response carries the checkpoint");

        assert_eq!(message.transactions.len(), 2);
        for transaction in &message.transactions {
            assert_eq!(clever_error_of(transaction), expected("EOrdinary", 1));
        }
        let object_reads = fixture
            .tables_read()
            .await
            .into_iter()
            .filter(|table| table == tables::objects::NAME)
            .count();
        assert_eq!(object_reads, 1, "the package is loaded once");
    }

    /// A system package version that cannot be loaded, because its object is not stored or no
    /// version is published, leaves the clever error unset and the read succeeds with the raw
    /// abort code.
    #[tokio::test]
    async fn unloadable_package_version_omits_clever_error() {
        let fixture = Fixture::new().await;
        for checkpoint in [UNSTORED_VERSION_ABORT, UNPUBLISHED_ABORT] {
            let transaction = fixture.get_transaction(checkpoint, "effects.status").await;
            let move_abort = move_abort_of(&transaction);
            assert_eq!(
                move_abort.abort_code,
                Some(clever_abort_code()),
                "checkpoint {checkpoint}",
            );
            assert_eq!(move_abort.clever_error, None, "checkpoint {checkpoint}");
        }
    }

    /// An abort code that is not a clever error, or a read mask without the clever error, reads
    /// no package.
    #[tokio::test]
    async fn clever_error_reads_packages_only_when_rendered() {
        let fixture = Fixture::new().await;
        fixture.tables_read().await;

        let transaction = fixture.get_transaction(PLAIN_ABORT, "effects.status").await;
        assert_eq!(move_abort_of(&transaction).abort_code, Some(3));
        assert_eq!(clever_error_of(&transaction), None);
        assert_eq!(fixture.tables_read().await, [tables::transactions::NAME]);

        let transaction = fixture
            .get_transaction(UPGRADE_CHECKPOINT, "effects.status.error.abort.abort_code")
            .await;
        assert_eq!(
            move_abort_of(&transaction).abort_code,
            Some(clever_abort_code()),
        );
        assert_eq!(clever_error_of(&transaction), None);
        assert_eq!(fixture.tables_read().await, [tables::transactions::NAME]);
    }

    /// Every ledger read that returns effects renders each clever error against the version in
    /// force before its transaction's checkpoint, and one response looks up each epoch's version
    /// and loads each version once.
    #[tokio::test]
    async fn every_ledger_read_renders_against_the_transaction_checkpoint() {
        let fixture = Fixture::new().await;
        // Transactions in the upgrade's checkpoint and before it ran against the replaced version.
        let expected_in = |checkpoint: u64| {
            if checkpoint > UPGRADE_CHECKPOINT {
                expected("EVersionTwo", 2)
            } else {
                expected("EVersionOne", 1)
            }
        };
        fixture.tables_read().await;

        let mut request = BatchGetTransactionsRequest::default();
        request.digests = STDLIB_ABORTS
            .iter()
            .map(|checkpoint| fixture.digest(*checkpoint).to_string())
            .collect();
        request.read_mask = Some(FieldMask::from_str("effects.status"));
        let results = batch_get_transactions(
            fixture.ctx.client().clone(),
            &StagesConfig::default(),
            UNBOUNDED_SERVED_HEIGHT,
            request,
            fixture.ctx.package_resolver(),
        )
        .await
        .expect("BatchGetTransactions succeeds")
        .transactions;
        for (checkpoint, result) in STDLIB_ABORTS.into_iter().zip_debug_eq(results) {
            let transaction = result.to_result().expect("transaction is found");
            assert_eq!(
                clever_error_of(&transaction),
                expected_in(checkpoint),
                "BatchGetTransactions, checkpoint {checkpoint}",
            );
        }
        let reads = fixture.mock.read_rows_calls().await;
        let version_lookups = reads
            .iter()
            .filter(|call| call.table == tables::packages::NAME)
            .count();
        assert_eq!(
            version_lookups, 2,
            "one response looks up the version of each epoch once",
        );
        let version_one_reads = reads
            .into_iter()
            .filter(|call| call.table == tables::objects::NAME)
            .flat_map(|call| call.row_keys)
            .filter(|key| {
                key.as_ref()
                    == tables::objects::encode_key(&ObjectKey(
                        MOVE_STDLIB_PACKAGE_ID,
                        SequenceNumber::from_u64(1),
                    ))
            })
            .count();
        assert_eq!(version_one_reads, 1, "one response loads version 1 once");

        for checkpoint in [UPGRADE_CHECKPOINT, LAST_CHECKPOINT] {
            let mut request = GetCheckpointRequest::default();
            request.checkpoint_id = Some(CheckpointId::SequenceNumber(checkpoint));
            request.read_mask = Some(FieldMask::from_str("transactions.effects.status"));
            let message = get_checkpoint(
                fixture.ctx.client().clone(),
                &StagesConfig::default(),
                UNBOUNDED_SERVED_HEIGHT,
                request,
                fixture.ctx.package_resolver(),
            )
            .await
            .expect("GetCheckpoint succeeds")
            .checkpoint
            .expect("response carries the checkpoint");
            assert_eq!(
                clever_error_of(&message.transactions[0]),
                expected_in(checkpoint),
                "GetCheckpoint, checkpoint {checkpoint}",
            );
        }

        let mut request = ListTransactionsRequest::default();
        request.start_checkpoint = Some(UPGRADE_CHECKPOINT);
        request.end_checkpoint = Some(LAST_CHECKPOINT + 1);
        request.read_mask = Some(FieldMask::from_paths(["checkpoint", "effects.status"]));
        request.options = Some(ascending_options());
        let transactions: Vec<_> = list_transactions(fixture.ctx.clone(), request)
            .await
            .expect("ListTransactions starts")
            .try_collect::<Vec<_>>()
            .await
            .expect("ListTransactions succeeds")
            .into_iter()
            .filter_map(|response| response.transaction)
            .collect();
        assert_eq!(transactions.len(), 2);
        for transaction in transactions {
            let checkpoint = transaction.checkpoint.expect("checkpoint is requested");
            assert_eq!(
                clever_error_of(&transaction),
                expected_in(checkpoint),
                "ListTransactions, checkpoint {checkpoint}",
            );
        }

        let mut request = ListCheckpointsRequest::default();
        request.start_checkpoint = Some(UPGRADE_CHECKPOINT);
        request.end_checkpoint = Some(LAST_CHECKPOINT + 1);
        request.read_mask = Some(FieldMask::from_paths([
            "sequence_number",
            "transactions.effects.status",
        ]));
        request.options = Some(ascending_options());
        let checkpoints: Vec<_> = list_checkpoints(fixture.ctx.clone(), request)
            .await
            .expect("ListCheckpoints starts")
            .try_collect::<Vec<_>>()
            .await
            .expect("ListCheckpoints succeeds")
            .into_iter()
            .filter_map(|response| response.checkpoint)
            .collect();
        assert_eq!(checkpoints.len(), 2);
        for message in checkpoints {
            let checkpoint = message
                .sequence_number
                .expect("sequence number is requested");
            assert_eq!(
                clever_error_of(&message.transactions[0]),
                expected_in(checkpoint),
                "ListCheckpoints, checkpoint {checkpoint}",
            );
        }
    }
}
