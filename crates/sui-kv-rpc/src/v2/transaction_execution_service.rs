// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `TransactionExecutionService` on kv-rpc.
//!
//! `ExecuteTransaction` verifies each transaction's user signatures and runs its validity checks
//! under the served epoch's rules (see [`crate::transaction_checks`]), submits it to validators
//! through the transaction driver that [`crate::KvRpcServer::start_service`] starts when
//! `enable-execute-transaction` is on, and answers as soon as the driver has certified effects. It
//! renders the response from what validators return, as a fullnode does, because no indexed
//! checkpoint holds the transaction yet: `checkpoint` and `timestamp` stay unset. Without a driver
//! it refuses with `Unimplemented` (`NOT_SERVED_HERE`, cause `disabled_by_config`), as kv-rpc
//! refuses its disabled alpha features.
//!
//! A fullnode resolves the clever error of a Move abort against its latest state. kv-rpc resolves
//! it as of the transaction's epoch instead, as it does for an indexed transaction. An abort in a
//! system package then gets a clever error only while the replica serves that epoch, because the
//! served checkpoint locates the system package versions the epoch runs. A transaction from an
//! epoch the replica has not reached, or one resubmitted from an earlier epoch, keeps only its raw
//! abort code.
//!
//! `SimulateTransaction` runs the simulate core against a snapshot of BigTable at the request's
//! served checkpoint (see [`crate::simulate`]), when [`crate::KvRpcServer::start_service`] starts
//! its service with `enable-simulate-transaction` on. The snapshot reads each object at that
//! checkpoint through the version index and `objects_v2`, so the method also needs
//! `enable-objects-v2`.
//! Without either, it refuses as `ExecuteTransaction` does without a driver.

use std::collections::HashMap;
use std::sync::Arc;

use sui_core::transaction_driver::QuorumTransactionResponse;
use sui_package_resolver::PackageStore;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionService;
use sui_rpc_api::NotServedHereCause;
use sui_rpc_api::RpcError;
use sui_rpc_api::grpc::v2::transaction_execution_service::ValidatedExecuteRequest;
use sui_rpc_api::grpc::v2::transaction_execution_service::validate_execute_request;
use sui_rpc_api::not_served_here;
use sui_types::committee::EpochId;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::effects::UnchangedConsensusKind;
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::object::Object;
use sui_types::storage::ObjectKey;
use sui_types::transaction_driver_types::FinalizedEffects;
use tracing::warn;

use crate::KvRpcServer;
use crate::bigtable_client::BigTableClient;
use crate::clever_error::CleverErrorResolver;
use crate::clever_error::ExecutedAt;
use crate::package_store::overlay_resolver;
use crate::render::UnindexedTransaction;
use crate::render::unindexed_transaction_to_response;
use crate::served_height::ServedHeight;
use crate::transaction_checks::TransactionChecker;
use crate::transaction_driver::SubmitTransaction;

#[tonic::async_trait]
impl TransactionExecutionService for KvRpcServer {
    async fn execute_transaction(
        &self,
        request: tonic::Request<ExecuteTransactionRequest>,
    ) -> Result<tonic::Response<ExecuteTransactionResponse>, tonic::Status> {
        let Some(submitter) = &self.transaction_submitter else {
            return Err(not_served_here(
                NotServedHereCause::DisabledByConfig,
                "ExecuteTransaction is not enabled on this instance",
            )
            .into());
        };
        let served = ServedHeight::of(&request);
        execute_transaction(
            submitter.as_ref(),
            &self.transaction_checks,
            served,
            // The transaction can read a consensus object at a version written after the served
            // height. With a point read bound, the read cache could keep answering that such a
            // row is missing after BigTable has it.
            self.limited_client("ExecuteTransaction", None),
            self.package_resolver.package_store().clone(),
            request.into_inner(),
        )
        .await
        .map(tonic::Response::new)
        .map_err(Into::into)
    }

    async fn simulate_transaction(
        &self,
        request: tonic::Request<SimulateTransactionRequest>,
    ) -> Result<tonic::Response<SimulateTransactionResponse>, tonic::Status> {
        let Some(simulation) = &self.simulation else {
            return Err(not_served_here(
                NotServedHereCause::DisabledByConfig,
                "SimulateTransaction is not enabled on this instance",
            )
            .into());
        };
        if !self.alpha_features.objects_v2 {
            return Err(not_served_here(
                NotServedHereCause::DisabledByConfig,
                "SimulateTransaction needs enable-objects-v2, which is not enabled on this instance",
            )
            .into());
        }
        let served = ServedHeight::of(&request);
        let client = self
            .limited_client("SimulateTransaction", served.as_ref().ok().copied())
            .with_version_cache(
                self.version_streams
                    .get()
                    .map(|streams| streams.cache.clone()),
            );
        let client_protocol_version = sui_rpc_api::client_protocol_version(request.metadata());
        simulation
            .simulate(
                served,
                client,
                self.package_resolver.package_store().clone(),
                client_protocol_version,
                request.into_inner(),
            )
            .await
            .map(tonic::Response::new)
            .map_err(Into::into)
    }
}

/// Validate `request`, check its transaction with `checks` as validators running the served epoch
/// check it, submit the transaction through `submitter`, and render what validators return under
/// the request's read mask. An invalid request is refused before `served`, which a replica without
/// a served height does not have, is needed. Packages resolve from the transaction's own objects
/// first, and then from `package_store`. A check error or a submission error maps to its status as
/// on a fullnode, and a transaction that fails a check is never submitted.
///
/// Read-only consensus inputs are read through `client` only to set the `object_type` of their
/// unchanged consensus entries in the effects, as a fullnode reads them from its store. An input
/// that BigTable does not hold yet stays untyped. A failed read is logged and leaves every such
/// entry untyped, because the transaction has executed by then and its effects are the answer.
async fn execute_transaction(
    submitter: &dyn SubmitTransaction,
    checks: &TransactionChecker,
    served: Result<ServedHeight, RpcError>,
    client: BigTableClient,
    package_store: Arc<dyn PackageStore>,
    request: ExecuteTransactionRequest,
) -> Result<ExecuteTransactionResponse, RpcError> {
    let ValidatedExecuteRequest {
        signed_transaction,
        read_mask,
        ..
    } = validate_execute_request(request)?;

    let served = served?;
    checks
        .check_transaction(&client, served.epoch, &signed_transaction)
        .await?;

    let QuorumTransactionResponse {
        effects: FinalizedEffects { effects, .. },
        events,
        input_objects,
        output_objects,
        auxiliary_data: _,
    } = submitter.submit(signed_transaction.clone()).await?;

    let mut objects = ObjectSet::default();
    for object in input_objects.into_iter().chain(output_objects).flatten() {
        objects.insert(object);
    }
    let source = UnindexedTransaction {
        transaction: signed_transaction,
        effects,
        events,
        objects,
    };

    let read_only_objects = if types_unchanged_consensus_objects(&read_mask) {
        read_only_consensus_inputs(&client, &source).await
    } else {
        HashMap::new()
    };

    let resolver = overlay_resolver(&source.objects, package_store);
    let clever_errors = CleverErrorResolver::new(client, resolver.clone());
    let transaction = unindexed_transaction_to_response(
        &source,
        &read_only_objects,
        &read_mask,
        &resolver,
        &clever_errors,
        executed_at(served, source.effects.executed_epoch()),
    )
    .await;
    Ok(ExecuteTransactionResponse::default().with_transaction(transaction))
}

/// Where a transaction that executed in `executed_epoch` executed, for its clever error, on a
/// replica that serves `served`. The served checkpoint locates the system package versions of
/// `executed_epoch` only if it is in that epoch.
fn executed_at(served: ServedHeight, executed_epoch: EpochId) -> ExecutedAt {
    ExecutedAt {
        checkpoint: (served.epoch == executed_epoch).then_some(served.checkpoint),
        epoch: executed_epoch,
    }
}

/// Whether `read_mask` renders the effects' unchanged consensus entries, whose `object_type` needs
/// the read-only consensus inputs. The effects merge copies each entry whole whenever the mask
/// names the entries, whichever of their fields it names, and a fullnode then sets the
/// `object_type` of each entry, so a mask that names only `object_id` gets typed entries too.
fn types_unchanged_consensus_objects(read_mask: &FieldMaskTree) -> bool {
    read_mask.contains(
        ExecutedTransaction::path_builder()
            .effects()
            .unchanged_consensus_objects()
            .finish(),
    )
}

/// The read-only consensus inputs of `source` that BigTable holds, by key, or none if the read
/// fails.
async fn read_only_consensus_inputs(
    client: &BigTableClient,
    source: &UnindexedTransaction,
) -> HashMap<ObjectKey, Object> {
    let keys: Vec<ObjectKey> = source
        .effects
        .unchanged_consensus_objects()
        .into_iter()
        .filter_map(|(object_id, kind)| match kind {
            UnchangedConsensusKind::ReadOnlyRoot((version, _)) => {
                Some(ObjectKey(object_id, version))
            }
            _ => None,
        })
        .collect();
    if keys.is_empty() {
        return HashMap::new();
    }
    match client.get_objects(&keys).await {
        Ok(objects) => objects
            .into_iter()
            .map(|object| (ObjectKey(object.id(), object.version()), object))
            .collect(),
        Err(error) => {
            warn!(
                digest = %source.transaction.digest(),
                "failed to read an executed transaction's read-only consensus inputs, so their \
                 effects entries stay untyped: {error}"
            );
            HashMap::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use bytes::Bytes;
    use move_binary_format::file_format::basic_test_module;
    use move_core_types::account_address::AccountAddress;
    use move_core_types::identifier::Identifier;
    use move_core_types::language_storage::StructTag;
    use prometheus::Registry;
    use prost_types::value::Kind;
    use sui_kvstore::tables::objects;
    use sui_kvstore::tables::packages;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_protocol_config::ProtocolConfig;
    use sui_protocol_config::ProtocolVersion;
    use sui_rpc::field::FieldMask;
    use sui_rpc::field::FieldMaskUtil;
    use sui_rpc::proto::google::rpc::ErrorInfo;
    use sui_rpc::proto::sui::rpc::v2::Transaction as ProtoTransaction;
    use sui_rpc::proto::sui::rpc::v2::UserSignature as ProtoUserSignature;
    use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
    use sui_rpc_api::ErrorReason;
    use sui_types::MOVE_STDLIB_PACKAGE_ID;
    use sui_types::balance_change::derive_balance_changes_2;
    use sui_types::base_types::ObjectID;
    use sui_types::base_types::SequenceNumber;
    use sui_types::base_types::SuiAddress;
    use sui_types::crypto::AccountKeyPair;
    use sui_types::crypto::deterministic_random_account_key;
    use sui_types::crypto::get_key_pair;
    use sui_types::digests::TransactionDigest;
    use sui_types::error::ErrorCategory;
    use sui_types::event::Event;
    use sui_types::full_checkpoint_content::Checkpoint;
    use sui_types::move_package::MovePackage;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;
    use sui_types::transaction::Transaction;
    use sui_types::transaction::TransactionDataAPI;
    use sui_types::transaction::TransactionKind;
    use sui_types::transaction_driver_types::EffectsFinalityInfo;
    use sui_types::transaction_driver_types::TransactionSubmissionError;

    use super::*;
    use crate::AlphaFeatures;
    use crate::ServerConfig;
    use crate::StagesConfig;
    use crate::X_SUI_MIN_CHECKPOINT;
    use crate::clever_error::testing::clever_abort_code;
    use crate::clever_error::testing::clever_error_of;
    use crate::clever_error::testing::expected;
    use crate::clever_error::testing::module;
    use crate::clever_error::testing::move_abort;
    use crate::render::transaction_to_response;
    use crate::tests::local_address;
    use crate::transaction_driver::tests::genesis_system_state;
    use crate::transaction_driver::tests::insert_epoch;
    use crate::transaction_driver::tests::system_state_running;
    use crate::v2::test_utils::insert_address_aliases;
    use crate::v2::test_utils::insert_object;
    use crate::v2::test_utils::response_object_keys;
    use crate::v2::test_utils::start_kv_rpc;

    const EXECUTE_PATH: &str = "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction";
    const SIMULATE_PATH: &str = "/sui.rpc.v2.TransactionExecutionService/SimulateTransaction";

    /// Asserts `status` is `Unimplemented` with exactly one `NOT_SERVED_HERE` `ErrorInfo`, whose
    /// only metadata is cause `disabled_by_config`.
    fn assert_disabled_by_config(status: &tonic::Status) {
        assert_eq!(status.code(), tonic::Code::Unimplemented, "{status:?}");
        let details =
            <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(status.details())
                .expect("status details decode as google.rpc.Status");
        let error_infos: Vec<ErrorInfo> = details
            .details
            .iter()
            .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
            .collect();
        let [error_info] = error_infos.as_slice() else {
            panic!("expected exactly one ErrorInfo in {status:?}");
        };
        assert_eq!(
            error_info.reason,
            ErrorReason::NotServedHere.as_str_name(),
            "{status:?}"
        );
        assert_eq!(error_info.domain, ErrorReason::DOMAIN, "{status:?}");
        assert_eq!(
            error_info.metadata,
            [("cause".to_owned(), "disabled_by_config".to_owned())].into(),
            "{status:?}"
        );
    }

    /// Every `(path, status)` series of the `rpc_requests` counter in `registry`.
    fn rpc_requests(registry: &Registry) -> BTreeMap<(String, String), u64> {
        registry
            .gather()
            .iter()
            .filter(|family| family.name() == "rpc_requests")
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let label = |name: &str| {
                    metric
                        .get_label()
                        .iter()
                        .find(|pair| pair.name() == name)
                        .unwrap_or_else(|| panic!("rpc_requests series without {name}"))
                        .value()
                        .to_owned()
                };
                (
                    (label("path"), label("status")),
                    metric.get_counter().value() as u64,
                )
            })
            .collect()
    }

    fn series(path: &str, status: &str) -> (String, String) {
        (path.to_owned(), status.to_owned())
    }

    /// Both methods refuse on an instance without a transaction driver or a simulation service,
    /// even one that serves every alpha feature.
    #[tokio::test]
    async fn both_methods_refuse_as_disabled_by_config() {
        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.expect("start mock BigTable");
        let server = start_kv_rpc(addr, StagesConfig::default(), AlphaFeatures::all()).await;

        let status = TransactionExecutionService::execute_transaction(
            &server,
            server.admitted_request(ExecuteTransactionRequest::default()),
        )
        .await
        .unwrap_err();
        assert_disabled_by_config(&status);

        let status = TransactionExecutionService::simulate_transaction(
            &server,
            server.admitted_request(SimulateTransactionRequest::default()),
        )
        .await
        .unwrap_err();
        assert_disabled_by_config(&status);
    }

    /// The primary and the plaintext listener both serve both methods, behind the metrics and
    /// admission layers.
    #[tokio::test]
    async fn both_listeners_serve_the_refusals() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock BigTable");
        let mut server =
            start_kv_rpc(bigtable, StagesConfig::default(), AlphaFeatures::default()).await;
        server.watermark_source = crate::WatermarkSource::Bigtable;
        let registry = Registry::new();
        let primary = local_address();
        let plaintext = local_address();
        let _service = server
            .start_service(
                primary,
                ServerConfig {
                    metrics_registry: Some(registry.clone()),
                    plaintext_address: Some(plaintext),
                    ..Default::default()
                },
            )
            .await
            .expect("start kv-rpc listeners");

        for address in [primary, plaintext] {
            let mut client =
                TransactionExecutionServiceClient::connect(format!("http://{address}"))
                    .await
                    .unwrap_or_else(|e| panic!("connect to {address}: {e}"));

            let status = client
                .execute_transaction(ExecuteTransactionRequest::default())
                .await
                .unwrap_err();
            assert_disabled_by_config(&status);

            let status = client
                .simulate_transaction(SimulateTransactionRequest::default())
                .await
                .unwrap_err();
            assert_disabled_by_config(&status);

            // The replica serves checkpoint 10. `ExecuteTransaction` ignores a floor above it, as
            // on a fullnode, so the request reaches the handler. `SimulateTransaction` honors the
            // floor, so admission holds the request until its timeout and answers `Unavailable`.
            let mut request = tonic::Request::new(ExecuteTransactionRequest::default());
            request
                .metadata_mut()
                .insert(X_SUI_MIN_CHECKPOINT, "11".parse().unwrap());
            let status = client.execute_transaction(request).await.unwrap_err();
            assert_disabled_by_config(&status);

            let mut request = tonic::Request::new(SimulateTransactionRequest::default());
            request
                .metadata_mut()
                .insert(X_SUI_MIN_CHECKPOINT, "11".parse().unwrap());
            let status = client.simulate_transaction(request).await.unwrap_err();
            assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
        }

        assert_eq!(
            rpc_requests(&registry),
            BTreeMap::from([
                (series(EXECUTE_PATH, "unimplemented"), 4),
                (series(SIMULATE_PATH, "unimplemented"), 2),
                (series(SIMULATE_PATH, "unavailable"), 2),
            ])
        );
    }

    /// The index of the executed transaction in [`executed_checkpoint`].
    const EXECUTED: usize = 1;

    /// A gas budget that the newest protocol accepts at the checkpoint builder's gas price of 1.
    const GAS_BUDGET: u64 = 1_000_000;

    /// Object 1 is owned, object 2 is shared, and object 3 is a coin the executed transaction
    /// creates.
    const OWNED: u64 = 1;
    const SHARED: u64 = 2;

    /// A package that no indexed checkpoint holds, whose module `DUMMY` defines
    /// `struct Bar { x: u64 }`.
    fn unindexed_package() -> Object {
        let mut module = basic_test_module();
        module.address_identifiers[0] = AccountAddress::from(ObjectID::from_single_byte(0xAA));
        Object::new_package(
            &[module],
            TransactionDigest::genesis_marker(),
            &ProtocolConfig::get_for_max_version_UNSAFE(),
            [],
        )
        .expect("build the package")
    }

    /// An ordinary package that no indexed checkpoint holds, whose module `a` names the clever
    /// error `EExecuted`.
    fn clever_package() -> Object {
        Object::new_package_for_testing(
            &[module(ObjectID::from_single_byte(0xCC), "EExecuted", 1)],
            TransactionDigest::genesis_marker(),
            Vec::<MovePackage>::new(),
        )
        .expect("build the package")
    }

    /// A `Bar { x }` event of `package`.
    fn bar_event(package: &Object, x: u64) -> Event {
        Event {
            package_id: package.id(),
            transaction_module: Identifier::new("DUMMY").unwrap(),
            sender: TestCheckpointBuilder::derive_address(0),
            type_: StructTag {
                address: package.id().into(),
                module: Identifier::new("DUMMY").unwrap(),
                name: Identifier::new("Bar").unwrap(),
                type_params: vec![],
            },
            contents: bcs::to_bytes(&x).unwrap(),
        }
    }

    /// A checkpoint whose first transaction creates the owned and the shared object, and whose
    /// second (executed) transaction mutates the owned object, reads the shared object, creates a
    /// coin, and emits a `Bar` event of `package`.
    ///
    /// The executed transaction has a gas budget of [`GAS_BUDGET`], and its effects name its
    /// digest. The builder gives each transaction a gas budget of 1, which fails the validity
    /// checks `ExecuteTransaction` runs before it submits a transaction.
    fn executed_checkpoint(package: &Object) -> Checkpoint {
        let mut checkpoint = TestCheckpointBuilder::new(0)
            .start_transaction(0)
            .create_owned_object(OWNED)
            .create_shared_object(SHARED)
            .finish_transaction()
            .start_transaction(0)
            .mutate_owned_object(OWNED)
            .read_shared_object(SHARED)
            .create_sui_object(3, 1_000)
            .with_events(vec![bar_event(package, 42)])
            .finish_transaction()
            .build_checkpoint();
        let executed = &mut checkpoint.transactions[EXECUTED];
        executed.transaction.gas_data_mut().budget = GAS_BUDGET;
        *executed.effects.transaction_digest_mut_for_testing() = executed.transaction.digest();
        checkpoint
    }

    /// The key that signs for the checkpoint builder's sender, which has no key of its own, and
    /// its address, which [`executing_server`] lists as the sender's alias.
    fn sender_key() -> (SuiAddress, AccountKeyPair) {
        deterministic_random_account_key()
    }

    /// The executed transaction of `checkpoint`, signed by [`sender_key`].
    fn signed_transaction(checkpoint: &Checkpoint) -> Transaction {
        Transaction::from_data_and_signer(
            checkpoint.transactions[EXECUTED].transaction.clone(),
            vec![&sender_key().1],
        )
    }

    /// A request to execute `transaction` under `read_mask`.
    fn request(transaction: &Transaction, read_mask: Option<&str>) -> ExecuteTransactionRequest {
        let mut request = ExecuteTransactionRequest::default();
        request.transaction = Some(ProtoTransaction::from(
            transaction.transaction_data().clone(),
        ));
        request.signatures = transaction
            .tx_signatures()
            .iter()
            .map(ProtoUserSignature::from)
            .collect();
        request.read_mask = read_mask.map(FieldMask::from_str);
        request
    }

    /// What validators return for the executed transaction of `checkpoint`: its effects and
    /// events, the objects it modified at their input versions, and the objects it wrote, with
    /// `published` among them.
    fn validator_response(
        checkpoint: &Checkpoint,
        published: &Object,
    ) -> QuorumTransactionResponse {
        let transaction = &checkpoint.transactions[EXECUTED];
        let object = |key: ObjectKey| {
            checkpoint
                .object_set
                .get(&key)
                .cloned()
                .unwrap_or_else(|| panic!("the checkpoint has no object {key:?}"))
        };
        let input_objects = transaction
            .effects
            .modified_at_versions()
            .into_iter()
            .map(|(id, version)| object(ObjectKey(id, version)))
            .collect();
        let mut output_objects: Vec<_> = transaction
            .effects
            .all_changed_objects()
            .into_iter()
            .map(|(object_ref, _, _)| object(ObjectKey::from(object_ref)))
            .collect();
        output_objects.push(published.clone());
        QuorumTransactionResponse {
            effects: FinalizedEffects {
                effects: transaction.effects.clone(),
                finality_info: EffectsFinalityInfo::QuorumExecuted(0),
            },
            events: transaction.events.clone(),
            input_objects: Some(input_objects),
            output_objects: Some(output_objects),
            auxiliary_data: None,
        }
    }

    /// The key of the shared object as the executed transaction read it.
    fn read_shared_key(checkpoint: &Checkpoint) -> ObjectKey {
        let id = TestCheckpointBuilder::derive_object_id(SHARED);
        let reads: Vec<_> = checkpoint.transactions[EXECUTED]
            .effects
            .unchanged_consensus_objects()
            .into_iter()
            .filter(|(object_id, _)| *object_id == id)
            .collect();
        let [(_, UnchangedConsensusKind::ReadOnlyRoot((version, _)))] = reads.as_slice() else {
            panic!("expected one read-only root read of the shared object: {reads:?}");
        };
        ObjectKey(id, *version)
    }

    /// Reads of `key` from the `objects` table. Reads that resolve packages scan instead.
    async fn object_reads(mock: &MockBigtableServer, key: ObjectKey) -> usize {
        let row_key = Bytes::from(objects::encode_key(&key));
        mock.read_rows_calls()
            .await
            .iter()
            .filter(|call| call.table == objects::NAME && call.row_keys.contains(&row_key))
            .count()
    }

    /// A submitter that records each transaction and answers with `result`.
    struct FakeSubmitter {
        result: Result<QuorumTransactionResponse, TransactionSubmissionError>,
        submitted: Mutex<Vec<Transaction>>,
    }

    #[async_trait::async_trait]
    impl SubmitTransaction for FakeSubmitter {
        async fn submit(
            &self,
            transaction: Transaction,
        ) -> Result<QuorumTransactionResponse, TransactionSubmissionError> {
            self.submitted.lock().unwrap().push(transaction);
            self.result.clone()
        }
    }

    /// A kv-rpc server over `mock` that submits through a [`FakeSubmitter`] answering `result`.
    /// It serves epoch 0, which runs the newest protocol version, in which [`sender_key`] signs
    /// for the checkpoint builder's sender through the sender's `AddressAliases` object.
    async fn executing_server(
        mock: &MockBigtableServer,
        result: Result<QuorumTransactionResponse, TransactionSubmissionError>,
    ) -> (KvRpcServer, Arc<FakeSubmitter>, tokio::task::JoinHandle<()>) {
        let epoch_0 =
            system_state_running(&genesis_system_state(), 0, ProtocolVersion::MAX.as_u64());
        insert_epoch(mock, 0, &epoch_0).await;
        insert_address_aliases(
            mock,
            TestCheckpointBuilder::derive_address(0),
            vec![sender_key().0],
        )
        .await;
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let mut server =
            start_kv_rpc(addr, StagesConfig::default(), AlphaFeatures::default()).await;
        let submitter = Arc::new(FakeSubmitter {
            result,
            submitted: Mutex::new(vec![]),
        });
        server.transaction_submitter = Some(submitter.clone());
        (server, submitter, mock_server)
    }

    async fn execute(
        server: &KvRpcServer,
        request: ExecuteTransactionRequest,
    ) -> Result<ExecutedTransaction, tonic::Status> {
        TransactionExecutionService::execute_transaction(server, server.admitted_request(request))
            .await
            .map(|response| {
                response
                    .into_inner()
                    .transaction
                    .expect("the response has a transaction")
            })
    }

    /// The submitter gets the request's signed transaction, and the response renders what
    /// validators returned as `GetTransaction` renders the indexed transaction: the read-only
    /// shared input types its effects entry from BigTable, and the event's JSON resolves from the
    /// package the transaction published. `checkpoint` and `timestamp` stay unset, and `objects`
    /// lists the validators' objects in (id, version) order.
    #[tokio::test]
    async fn executes_and_renders_as_get_transaction_renders_the_indexed_transaction() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let transaction = signed_transaction(&checkpoint);
        let response = validator_response(&checkpoint, &package);
        let mock = MockBigtableServer::new();
        insert_object(
            &mock,
            checkpoint
                .object_set
                .get(&read_shared_key(&checkpoint))
                .unwrap(),
        )
        .await;
        let (server, submitter, _mock_server) = executing_server(&mock, Ok(response.clone())).await;

        let shared_paths = "digest,transaction,signatures,effects,events,balance_changes";
        let executed = execute(
            &server,
            request(
                &transaction,
                Some(&format!("{shared_paths},checkpoint,timestamp,objects")),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            *submitter.submitted.lock().unwrap(),
            std::slice::from_ref(&transaction)
        );

        let effects = &checkpoint.transactions[EXECUTED].effects;
        let indexed = sui_kvstore::TransactionData {
            digest: *transaction.digest(),
            transaction_data: Some(transaction.transaction_data().clone()),
            signatures: Some(transaction.tx_signatures().to_vec()),
            effects: Some(effects.clone()),
            events: checkpoint.transactions[EXECUTED].events.clone(),
            checkpoint_number: 0,
            timestamp: 0,
            balance_changes: derive_balance_changes_2(effects, &checkpoint.object_set),
            unchanged_loaded_runtime_objects: vec![],
        };
        let mut all_objects: HashMap<ObjectKey, Object> = checkpoint
            .object_set
            .iter()
            .map(|object| (ObjectKey(object.id(), object.version()), object.clone()))
            .collect();
        all_objects.insert(ObjectKey(package.id(), package.version()), package.clone());
        let mut package_set = ObjectSet::default();
        package_set.insert(package.clone());
        let resolver = overlay_resolver(
            &package_set,
            server.package_resolver.package_store().clone(),
        );
        let served = ServedHeight::of(&server.admitted_request(())).unwrap();
        let clever_errors = CleverErrorResolver::new(
            server.limited_client("GetTransaction", Some(served)),
            resolver.clone(),
        );
        let expected = transaction_to_response(
            indexed,
            &FieldMaskTree::from(FieldMask::from_str(shared_paths)),
            &all_objects,
            &resolver,
            &clever_errors,
        )
        .await
        .unwrap();

        let mut shared_fields = executed.clone();
        shared_fields.checkpoint = None;
        shared_fields.timestamp = None;
        shared_fields.objects = None;
        assert_eq!(shared_fields, expected);
        assert!(executed.checkpoint.is_none());
        assert!(executed.timestamp.is_none());

        // The comparison holds only if the parts it relies on are present.
        let unchanged = &executed
            .effects
            .as_ref()
            .unwrap()
            .unchanged_consensus_objects;
        assert!(
            unchanged.iter().all(|entry| entry.object_type.is_some()),
            "{unchanged:?}"
        );
        assert!(!executed.balance_changes.is_empty());
        let event = &executed.events.as_ref().unwrap().events[0];
        let Some(Kind::StructValue(json)) = event.json.as_ref().and_then(|json| json.kind.clone())
        else {
            panic!("the event has no struct JSON: {event:?}");
        };
        assert_eq!(
            json.fields["x"].kind,
            Some(Kind::StringValue("42".to_owned()))
        );

        let mut validator_objects: Vec<ObjectKey> = response
            .input_objects
            .iter()
            .chain(&response.output_objects)
            .flatten()
            .map(|object| ObjectKey(object.id(), object.version()))
            .collect();
        validator_objects.sort();
        assert_eq!(response_object_keys(&executed), validator_objects);
    }

    /// Without a read mask the response has the effects alone, as on a fullnode.
    #[tokio::test]
    async fn the_default_read_mask_returns_the_effects() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let transaction = signed_transaction(&checkpoint);
        let mock = MockBigtableServer::new();
        let (server, _, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let executed = execute(&server, request(&transaction, None)).await.unwrap();

        let mut expected = ExecutedTransaction::default();
        expected.effects = executed.effects.clone();
        assert_eq!(executed, expected);
        assert!(expected.effects.is_some());
    }

    /// A read-only shared input that BigTable does not hold leaves its effects entry untyped, and
    /// the response still succeeds. Changed objects are typed from the validators' objects.
    #[tokio::test]
    async fn a_read_only_input_missing_from_bigtable_stays_untyped() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let transaction = signed_transaction(&checkpoint);
        let mock = MockBigtableServer::new();
        let (server, _, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let executed = execute(&server, request(&transaction, Some("effects")))
            .await
            .unwrap();

        let effects = executed.effects.unwrap();
        let [unchanged] = effects.unchanged_consensus_objects.as_slice() else {
            panic!("expected one unchanged consensus entry: {effects:?}");
        };
        assert!(unchanged.object_type.is_none(), "{unchanged:?}");
        assert!(
            effects
                .changed_objects
                .iter()
                .all(|changed| changed.object_type.is_some()),
            "{effects:?}"
        );
        assert_eq!(object_reads(&mock, read_shared_key(&checkpoint)).await, 1);
    }

    /// A failed read of the read-only inputs leaves their effects entries untyped, and the
    /// response still succeeds, because the transaction has executed.
    #[tokio::test]
    async fn a_failed_read_of_the_read_only_inputs_leaves_them_untyped() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let transaction = signed_transaction(&checkpoint);
        let mock = MockBigtableServer::new();
        mock.insert_row(
            objects::NAME,
            objects::encode_key(&read_shared_key(&checkpoint)),
            [(objects::col::OBJECT, Bytes::from_static(b"not an object"))],
        )
        .await;
        let (server, _, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let executed = execute(&server, request(&transaction, Some("effects")))
            .await
            .unwrap();

        let effects = executed.effects.unwrap();
        let [unchanged] = effects.unchanged_consensus_objects.as_slice() else {
            panic!("expected one unchanged consensus entry: {effects:?}");
        };
        assert!(unchanged.object_type.is_none(), "{unchanged:?}");
        assert!(unchanged.object_id.is_some(), "{unchanged:?}");
        assert!(
            effects
                .changed_objects
                .iter()
                .all(|changed| changed.object_type.is_some()),
            "{effects:?}"
        );
        assert_eq!(
            object_reads(&mock, read_shared_key(&checkpoint)).await,
            1,
            "the request read the input"
        );
    }

    /// A read mask that names the effects' unchanged consensus entries, whichever of their fields
    /// it names, renders them whole and typed, as on a fullnode, and reads the read-only inputs
    /// once. Any other mask reads none.
    #[tokio::test]
    async fn reads_the_read_only_inputs_for_any_mask_that_names_unchanged_consensus_entries() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let transaction = signed_transaction(&checkpoint);
        let mock = MockBigtableServer::new();
        let shared = read_shared_key(&checkpoint);
        insert_object(&mock, checkpoint.object_set.get(&shared).unwrap()).await;
        let (server, _, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        for mask in ["digest", "effects.changed_objects", "events,objects"] {
            mock.clear_read_rows_calls().await;
            execute(&server, request(&transaction, Some(mask)))
                .await
                .unwrap();
            assert_eq!(object_reads(&mock, shared).await, 0, "{mask}");
        }
        for mask in [
            "effects",
            "effects.unchanged_consensus_objects",
            "effects.unchanged_consensus_objects.object_type",
            "effects.unchanged_consensus_objects.object_id",
            "effects.unchanged_consensus_objects.kind,effects.unchanged_consensus_objects.version",
        ] {
            mock.clear_read_rows_calls().await;
            let executed = execute(&server, request(&transaction, Some(mask)))
                .await
                .unwrap();
            assert_eq!(object_reads(&mock, shared).await, 1, "{mask}");
            let effects = executed.effects.unwrap();
            let [unchanged] = effects.unchanged_consensus_objects.as_slice() else {
                panic!("{mask}: expected one unchanged consensus entry: {effects:?}");
            };
            assert!(unchanged.object_id.is_some(), "{mask}: {unchanged:?}");
            assert!(unchanged.object_type.is_some(), "{mask}: {unchanged:?}");
        }
    }

    /// A Move abort in an ordinary package renders its clever error under the default read mask,
    /// from the package among the transaction's own objects.
    #[tokio::test]
    async fn renders_the_clever_error_of_an_ordinary_package_abort() {
        let package = clever_package();
        let mut checkpoint = executed_checkpoint(&unindexed_package());
        *checkpoint.transactions[EXECUTED]
            .effects
            .status_mut_for_testing() = move_abort(package.id(), clever_abort_code());
        let transaction = signed_transaction(&checkpoint);
        let mock = MockBigtableServer::new();
        let (server, _, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let executed = execute(&server, request(&transaction, None)).await.unwrap();

        assert_eq!(clever_error_of(&executed), expected("EExecuted", 1));
    }

    /// A Move abort in a system package renders its clever error when the transaction executed in
    /// the served epoch, from the version the `packages` table locates before the served
    /// checkpoint. In another epoch the abort keeps only its code.
    #[tokio::test]
    async fn renders_a_system_package_abort_only_in_the_served_epoch() {
        let package = unindexed_package();
        for (executed_epoch, clever_error) in [(0, expected("EStdlib", 1)), (1, None)] {
            let mut checkpoint = executed_checkpoint(&package);
            let effects = &mut checkpoint.transactions[EXECUTED].effects;
            *effects.status_mut_for_testing() =
                move_abort(MOVE_STDLIB_PACKAGE_ID, clever_abort_code());
            *effects.executed_epoch_mut_for_testing() = executed_epoch;
            let transaction = signed_transaction(&checkpoint);
            let mock = MockBigtableServer::new();
            let stdlib = Object::new_system_package(
                &[module(MOVE_STDLIB_PACKAGE_ID, "EStdlib", 1)],
                SequenceNumber::from_u64(1),
                vec![],
                TransactionDigest::genesis_marker(),
            );
            insert_object(&mock, &stdlib).await;
            mock.insert_row(
                packages::NAME,
                Bytes::from(packages::encode_key(MOVE_STDLIB_PACKAGE_ID.as_ref(), 1)),
                packages::encode(0, MOVE_STDLIB_PACKAGE_ID.as_ref(), true),
            )
            .await;
            let (server, _, _mock_server) =
                executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

            let executed = execute(&server, request(&transaction, None)).await.unwrap();

            assert_eq!(
                clever_error_of(&executed),
                clever_error,
                "executed in epoch {executed_epoch}"
            );
        }
    }

    /// A submission error answers with the status a fullnode answers with.
    #[tokio::test]
    async fn submission_errors_map_to_the_fullnodes_status() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let transaction = signed_transaction(&checkpoint);
        let cases = [
            (
                TransactionSubmissionError::TransactionFailed {
                    category: ErrorCategory::InvalidTransaction,
                    details: "insufficient gas".to_owned(),
                },
                tonic::Code::InvalidArgument,
            ),
            (
                TransactionSubmissionError::TimeoutBeforeFinalityWithErrors {
                    last_error: "validators are busy".to_owned(),
                    attempts: 3,
                    timeout: std::time::Duration::from_secs(1),
                },
                tonic::Code::Unavailable,
            ),
        ];
        for (error, code) in cases {
            let mock = MockBigtableServer::new();
            let (server, _, _mock_server) = executing_server(&mock, Err(error.clone())).await;

            let status = execute(&server, request(&transaction, None))
                .await
                .unwrap_err();

            assert_eq!(
                tonic::Status::from(RpcError::from(error)).code(),
                code,
                "the fullnode's mapping"
            );
            assert_eq!(status.code(), code, "{status:?}");
        }
    }

    /// An invalid request is refused before anything is submitted.
    #[tokio::test]
    async fn refuses_an_invalid_request_without_submitting() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let mock = MockBigtableServer::new();
        let (server, submitter, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let status = execute(&server, ExecuteTransactionRequest::default())
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        assert!(submitter.submitted.lock().unwrap().is_empty());
    }

    /// A transaction that a key other than the sender's aliases signs is refused before it is
    /// submitted, with the status a fullnode refuses it with.
    #[tokio::test]
    async fn refuses_a_signature_validators_would_refuse_without_submitting() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let (_, other_key): (_, AccountKeyPair) = get_key_pair();
        let transaction = Transaction::from_data_and_signer(
            checkpoint.transactions[EXECUTED].transaction.clone(),
            vec![&other_key],
        );
        let mock = MockBigtableServer::new();
        let (server, submitter, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let status = execute(&server, request(&transaction, None))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        assert!(
            status.message().starts_with("Invalid user signature: "),
            "{status:?}"
        );
        assert!(submitter.submitted.lock().unwrap().is_empty());
    }

    /// A transaction whose signature verifies but that fails its validity checks, as a system
    /// transaction does, is refused before it is submitted, with the status a fullnode refuses it
    /// with.
    #[tokio::test]
    async fn refuses_an_invalid_transaction_without_submitting() {
        let package = unindexed_package();
        let checkpoint = executed_checkpoint(&package);
        let mut data = checkpoint.transactions[EXECUTED].transaction.clone();
        *data.kind_mut() = TransactionKind::EndOfEpochTransaction(vec![]);
        let transaction = Transaction::from_data_and_signer(data, vec![&sender_key().1]);
        let mock = MockBigtableServer::new();
        let (server, submitter, _mock_server) =
            executing_server(&mock, Ok(validator_response(&checkpoint, &package))).await;

        let status = execute(&server, request(&transaction, None))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        assert!(
            status
                .message()
                .contains("SenderSignedData must not contain system transaction"),
            "{status:?}"
        );
        assert!(submitter.submitted.lock().unwrap().is_empty());
    }
}
