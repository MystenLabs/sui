// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of `SimulateTransaction` through kv-rpc's handler, against a genesis chain in a mock
//! BigTable.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use move_binary_format::file_format::Bytecode;
use move_binary_format::file_format::Constant;
use move_binary_format::file_format::SignatureToken;
use move_binary_format::file_format::Visibility;
use move_binary_format::file_format::basic_test_module;
use move_core_types::account_address::AccountAddress;
use mysten_common::ZipDebugEqIteratorExt;
use prometheus::Registry;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_kvstore::tables::object_versions_by_checkpoint;
use sui_kvstore::tables::objects_v2;
use sui_kvstore::testing::MockBigtableServer;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::merge::Merge;
use sui_rpc::proto::google::rpc::BadRequest;
use sui_rpc::proto::google::rpc::ErrorInfo;
use sui_rpc::proto::sui::rpc::v2::BalanceChange as ProtoBalanceChange;
use sui_rpc::proto::sui::rpc::v2::ExecutionError as ProtoExecutionError;
use sui_rpc::proto::sui::rpc::v2::GasPayment;
use sui_rpc::proto::sui::rpc::v2::Input;
use sui_rpc::proto::sui::rpc::v2::ObjectReference;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::Transaction as ProtoTransaction;
use sui_rpc::proto::sui::rpc::v2::argument::ArgumentKind;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionService;
use sui_rpc::proto::sui::rpc::v2::transaction_kind;
use sui_rpc_api::ErrorReason;
use sui_rpc_api::RpcError;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::SimulationBackend;
use sui_swarm_config::network_config_builder::ConfigBuilder;
use sui_types::IMPLICITLY_READ_SYSTEM_OBJECTS;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::TypeTag;
use sui_types::accumulator_root::AccumulatorValue;
use sui_types::balance::Balance;
use sui_types::balance_change::BalanceChange;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::KeypairTraits;
use sui_types::digests::ChainIdentifier;
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffects;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::execution_status::ExecutionErrorKind;
use sui_types::execution_status::ExecutionFailure;
use sui_types::execution_status::ExecutionStatus;
use sui_types::gas_coin::GAS;
use sui_types::gas_coin::GasCoin;
use sui_types::object::Object;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::storage::ObjectKey;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::transaction::InputObjectKind;
use sui_types::transaction::ObjectArg;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction::TransactionExpiration;
use sui_types::transaction_executor::TransactionChecks;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::backend::KvSimulationBackend;
use super::service::SimulationService;
use super::service::estimation_failure_error;
use super::simulator::Simulator;
use super::snapshot::ReadLimits;
use super::snapshot_tests::insert_live;
use super::snapshot_tests::insert_undecodable_row;
use crate::AlphaFeatures;
use crate::KvRpcServer;
use crate::ServerConfig;
use crate::SimulateTransactionConfig;
use crate::StagesConfig;
use crate::WatermarkSource;
use crate::clever_error::CleverErrorResolver;
use crate::clever_error::ExecutedAt;
use crate::clever_error::testing::clever_abort_code;
use crate::clever_error::testing::clever_error_of;
use crate::clever_error::testing::expected;
use crate::clever_error::testing::module;
use crate::clever_error::testing::move_abort;
use crate::served_height::ServedHeight;
use crate::tests::local_address;
use crate::transaction_driver::tests::insert_epoch;
use crate::v2::test_utils::OBJECTS_V2;
use crate::v2::test_utils::start_kv_rpc;
use crate::version_cache::VersionCache;

/// The checkpoint that [`start_kv_rpc`] serves.
const SERVED_CHECKPOINT: u64 = 10;

const GAS_BUDGET: u64 = 50_000_000;

/// The SUI that a test transfer sends.
const AMOUNT: u64 = 1_000;

fn config() -> SimulateTransactionConfig {
    SimulateTransactionConfig {
        max_concurrency: 4,
        timeout: Duration::from_secs(60),
        read_timeout: Duration::from_secs(10),
        package_cache_bytes: 1 << 26,
        prefetch: true,
    }
}

/// A genesis chain of two validators in a mock BigTable, with every genesis object live at the
/// end of checkpoint 0 and the `epochs` row of epoch 0, and a kv-rpc server over it at checkpoint
/// [`SERVED_CHECKPOINT`] of epoch 0.
struct Fixture {
    mock: MockBigtableServer,
    bigtable: JoinHandle<()>,
    server: KvRpcServer,
    chain_identifier: ChainIdentifier,
    objects: Vec<Object>,
    sender: SuiAddress,
    reference_gas_price: u64,
    /// The registry of the simulation service's metrics.
    registry: Registry,
}

/// The sums of a simulation service's per-request metrics.
#[derive(Clone, Copy, Debug)]
struct Reads {
    /// The requests that took a snapshot.
    requests: u64,
    /// The requests whose prefetch finished.
    prefetches: u64,
    prefetch: u64,
    failures: u64,
    hits: u64,
    misses: u64,
    unused: u64,
    blocking: u64,
    blocked_ms: f64,
    executions: u64,
}

impl Fixture {
    /// A server that serves `alpha_features`, and simulates under `config` if it is set.
    async fn new(alpha_features: AlphaFeatures, config: Option<SimulateTransactionConfig>) -> Self {
        let network = ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(2).unwrap())
            .build();
        let mock = MockBigtableServer::new();
        for object in network.genesis.objects() {
            insert_live(&mock, 0, object).await;
        }
        let state = network.genesis.sui_system_object();
        insert_epoch(&mock, 0, &state).await;
        let (addr, bigtable) = mock.start().await.expect("start mock BigTable");
        let server = start_kv_rpc(addr, StagesConfig::default(), alpha_features).await;
        let chain_identifier = ChainIdentifier::from(*network.genesis.checkpoint().digest());
        let mut fixture = Self {
            mock,
            bigtable,
            server,
            chain_identifier,
            objects: network.genesis.objects().to_vec(),
            sender: network.account_keys[0].public().into(),
            reference_gas_price: state.reference_gas_price(),
            registry: Registry::new(),
        };
        if let Some(config) = config {
            fixture.serve_under(config);
        }
        fixture
    }

    /// Serve simulations under `config` from now on, with new caches and metrics.
    fn serve_under(&mut self, config: SimulateTransactionConfig) {
        self.registry = Registry::new();
        self.server.simulation = Some(Arc::new(
            SimulationService::new(self.chain_identifier, config, &self.registry)
                .expect("a valid simulation config"),
        ));
    }

    /// The series of the simulation service's metric `name`, none if it has none yet.
    fn series(&self, name: &str) -> Vec<prometheus::proto::Metric> {
        self.registry
            .gather()
            .into_iter()
            .find(|family| family.name() == name)
            .map(|family| family.get_metric().to_vec())
            .unwrap_or_default()
    }

    /// The only series of the simulation service's metric `name`.
    fn metric(&self, name: &str) -> prometheus::proto::Metric {
        let series = self.series(name);
        let [metric] = series.as_slice() else {
            panic!("{name} has {} series", series.len());
        };
        metric.clone()
    }

    /// The reads of every request that the simulation service has run so far.
    fn reads(&self) -> Reads {
        let sum = |name: &str| self.metric(name).get_histogram().get_sample_sum();
        Reads {
            requests: self
                .metric("kv_rpc_simulate_blocking_reads")
                .get_histogram()
                .get_sample_count(),
            prefetches: self
                .metric("kv_rpc_simulate_prefetch_ms")
                .get_histogram()
                .get_sample_count(),
            prefetch: sum("kv_rpc_simulate_prefetch_reads") as u64,
            failures: self
                .metric("kv_rpc_simulate_prefetch_failures_total")
                .get_counter()
                .value() as u64,
            hits: sum("kv_rpc_simulate_prefetch_hits") as u64,
            misses: sum("kv_rpc_simulate_prefetch_misses") as u64,
            unused: sum("kv_rpc_simulate_prefetch_unused") as u64,
            blocking: sum("kv_rpc_simulate_blocking_reads") as u64,
            blocked_ms: sum("kv_rpc_simulate_blocked_ms"),
            executions: sum("kv_rpc_simulate_executions") as u64,
        }
    }

    /// The requests that a failed read of kind `kind` stopped.
    fn snapshot_failures(&self, kind: &str) -> u64 {
        self.series("kv_rpc_simulate_snapshot_failures_total")
            .iter()
            .find(|metric| metric.get_label().iter().any(|label| label.value() == kind))
            .map_or(0, |metric| metric.get_counter().value() as u64)
    }

    /// The value of the simulation service's gauge `name`.
    fn gauge(&self, name: &str) -> i64 {
        self.metric(name).get_gauge().value() as i64
    }

    /// Wait until the simulation service's gauge `name` is `value`.
    async fn until_gauge(&self, name: &str, value: i64) {
        tokio::time::timeout(Duration::from_secs(30), async {
            while self.gauge(name) != value {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{name} did not reach {value}"));
    }

    async fn simulating() -> Self {
        Self::new(OBJECTS_V2, Some(config())).await
    }

    /// A gas coin that the sender owns at genesis.
    fn gas_coin(&self) -> &Object {
        self.gas_coins().next().expect("the sender owns a gas coin")
    }

    /// The gas coins that the sender owns at genesis.
    fn gas_coins(&self) -> impl Iterator<Item = &Object> {
        self.objects.iter().filter(|object| {
            object.is_gas_coin() && object.owner == Owner::AddressOwner(self.sender)
        })
    }

    /// A transaction that sends [`AMOUNT`] of the sender's SUI to `recipient`, paid for by
    /// `payment`.
    fn transfer(&self, recipient: SuiAddress, payment: Vec<Object>) -> TransactionData {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_sui(recipient, Some(AMOUNT));
        TransactionData::new_programmable(
            self.sender,
            payment
                .iter()
                .map(|object| object.compute_object_reference())
                .collect(),
            builder.finish(),
            GAS_BUDGET,
            self.reference_gas_price,
        )
    }

    async fn simulate(
        &self,
        request: SimulateTransactionRequest,
    ) -> Result<SimulateTransactionResponse, tonic::Status> {
        TransactionExecutionService::simulate_transaction(
            &self.server,
            self.server.admitted_request(request),
        )
        .await
        .map(tonic::Response::into_inner)
    }

    fn service(&self) -> &SimulationService {
        self.server
            .simulation
            .as_ref()
            .expect("the server simulates")
    }
}

impl Reads {
    /// The reads since `before`.
    fn since(self, before: Reads) -> Reads {
        Reads {
            requests: self.requests - before.requests,
            prefetches: self.prefetches - before.prefetches,
            prefetch: self.prefetch - before.prefetch,
            failures: self.failures - before.failures,
            hits: self.hits - before.hits,
            misses: self.misses - before.misses,
            unused: self.unused - before.unused,
            blocking: self.blocking - before.blocking,
            blocked_ms: self.blocked_ms - before.blocked_ms,
            executions: self.executions - before.executions,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.bigtable.abort();
    }
}

pub(super) fn request(transaction: TransactionData) -> SimulateTransactionRequest {
    let mut request = SimulateTransactionRequest::default();
    request.transaction = Some(ProtoTransaction::from(transaction));
    request
}

/// A request for `transaction` as an SDK sends one to be resolved: its kind and sender, with each
/// object input named by its ID alone, and no BCS, gas payment, or expiration.
pub(super) fn unresolved_request(transaction: TransactionData) -> SimulateTransactionRequest {
    let mut proto = ProtoTransaction::merge_from(
        &transaction,
        &FieldMaskTree::from(FieldMask::from_paths(["kind", "sender"])),
    );
    let Some(transaction_kind::Data::ProgrammableTransaction(programmable)) =
        proto.kind.as_mut().and_then(|kind| kind.data.as_mut())
    else {
        panic!("expected a programmable transaction: {proto:?}");
    };
    for input in &mut programmable.inputs {
        if let Some(object_id) = input.object_id.take() {
            let mut unresolved = Input::default();
            unresolved.object_id = Some(object_id);
            *input = unresolved;
        }
    }
    let mut request = SimulateTransactionRequest::default();
    request.transaction = Some(proto);
    request
}

/// A package at `id` whose module `DUMMY` has a public function `foo` that aborts with
/// [`clever_abort_code`], which names the constant `name`, holding `value`.
fn aborting_package(id: ObjectID, name: &str, value: u64) -> Object {
    let mut module = basic_test_module();
    module.address_identifiers[0] = AccountAddress::from(id);
    let foo = &mut module.function_defs[0];
    foo.visibility = Visibility::Public;
    foo.code.as_mut().expect("foo has code").code =
        vec![Bytecode::LdU64(clever_abort_code()), Bytecode::Abort];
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
    Object::new_package(
        &[module],
        TransactionDigest::genesis_marker(),
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        [],
    )
    .expect("build the package")
}

/// The `ErrorInfo` among the details of `status`.
fn error_info(status: &tonic::Status) -> ErrorInfo {
    let details = <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(status.details())
        .expect("status details decode as google.rpc.Status");
    let error_infos: Vec<ErrorInfo> = details
        .details
        .iter()
        .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
        .collect();
    let [error_info] = error_infos.as_slice() else {
        panic!("expected exactly one ErrorInfo in {status:?}");
    };
    error_info.clone()
}

/// Asserts `status` is `Unimplemented` / `NOT_SERVED_HERE` with cause `cause`.
fn assert_not_served_here(status: &tonic::Status, cause: &str) {
    assert_eq!(status.code(), tonic::Code::Unimplemented, "{status:?}");
    let error_info = error_info(status);
    assert_eq!(
        error_info.reason,
        ErrorReason::NotServedHere.as_str_name(),
        "{status:?}"
    );
    assert_eq!(
        error_info.metadata.get("cause").map(String::as_str),
        Some(cause),
        "{status:?}"
    );
}

fn coin_type() -> String {
    TypeTag::from(GasCoin::type_()).to_canonical_string(true)
}

/// A transfer simulates against the served checkpoint and renders as a fullnode renders it: no
/// digest or signatures, effects typed from the simulation's objects, balance changes derived
/// from them, every object it read and wrote, and each command's values with their JSON.
#[tokio::test]
async fn simulates_a_transfer_and_renders_it_as_a_fullnode_does() {
    let fixture = Fixture::simulating().await;
    let recipient = SuiAddress::random_for_testing_only();
    let gas = fixture.gas_coin().clone();
    let transaction = fixture.transfer(recipient, vec![gas.clone()]);

    let response = fixture
        .simulate(request(transaction.clone()))
        .await
        .expect("the transfer simulates");

    let executed = response
        .transaction
        .expect("the response has a transaction");
    assert_eq!(executed.digest, None);
    assert!(executed.signatures.is_empty());
    assert_eq!(executed.checkpoint, None);
    assert_eq!(executed.timestamp, None);
    let rendered: TransactionData = executed
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.bcs.as_ref())
        .expect("the transaction has BCS")
        .deserialize()
        .expect("the transaction BCS decodes");
    assert_eq!(rendered, transaction);

    let effects_proto = executed.effects.as_ref().expect("the response has effects");
    let effects: TransactionEffects = effects_proto
        .bcs
        .as_ref()
        .expect("the effects have BCS")
        .deserialize()
        .expect("the effects BCS decode");
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    assert_eq!(effects.executed_epoch(), 0);
    assert_eq!(effects_proto.changed_objects.len(), 2);
    for changed in &effects_proto.changed_objects {
        assert_eq!(changed.object_type(), coin_type(), "{changed:?}");
    }

    let net_gas = i128::from(effects.gas_cost_summary().net_gas_usage());
    let mut balance_changes = executed.balance_changes.clone();
    balance_changes.sort_by(|a, b| a.address.cmp(&b.address));
    let mut expected_changes: Vec<ProtoBalanceChange> = [
        (fixture.sender, -i128::from(AMOUNT) - net_gas),
        (recipient, i128::from(AMOUNT)),
    ]
    .into_iter()
    .map(|(address, amount)| {
        ProtoBalanceChange::from(BalanceChange {
            address,
            coin_type: GAS::type_tag(),
            amount,
        })
    })
    .collect();
    expected_changes.sort_by(|a, b| a.address.cmp(&b.address));
    assert_eq!(balance_changes, expected_changes);

    let mut expected_objects: BTreeSet<ObjectKey> = effects
        .modified_at_versions()
        .into_iter()
        .map(|(id, version)| ObjectKey(id, version))
        .collect();
    expected_objects.extend(
        effects
            .all_changed_objects()
            .into_iter()
            .map(|(object_ref, _, _)| ObjectKey::from(object_ref)),
    );
    let objects = &executed
        .objects
        .as_ref()
        .expect("the response has objects")
        .objects;
    let object_keys: BTreeSet<ObjectKey> = objects
        .iter()
        .map(|object| {
            ObjectKey(
                object.object_id().parse().expect("an object ID"),
                object.version().into(),
            )
        })
        .collect();
    assert_eq!(object_keys, expected_objects);
    assert!(object_keys.contains(&ObjectKey(gas.id(), gas.version())));
    assert!(
        objects.iter().all(|object| object.json.is_some()),
        "every coin renders its JSON: {objects:?}"
    );

    // `SplitCoins` returns the new coin and mutates the gas coin. `TransferObjects` returns
    // nothing.
    let [split, transfer] = response.command_outputs.as_slice() else {
        panic!(
            "expected two command results: {:?}",
            response.command_outputs
        );
    };
    let [new_coin] = split.return_values.as_slice() else {
        panic!("expected one coin from SplitCoins: {split:?}");
    };
    assert_eq!(new_coin.argument, None);
    assert_eq!(new_coin.value.as_ref().unwrap().name(), coin_type());
    assert!(new_coin.json.is_some(), "{new_coin:?}");
    let [gas_coin] = split.mutated_by_ref.as_slice() else {
        panic!("expected SplitCoins to mutate the gas coin: {split:?}");
    };
    assert_eq!(
        gas_coin.argument.as_ref().unwrap().kind(),
        ArgumentKind::Gas
    );
    assert_eq!(gas_coin.value.as_ref().unwrap().name(), coin_type());
    assert!(gas_coin.json.is_some(), "{gas_coin:?}");
    assert!(transfer.return_values.is_empty() && transfer.mutated_by_ref.is_empty());

    assert_eq!(response.suggested_gas_price, None);
}

/// The read mask selects the parts of the response, as on a fullnode.
#[tokio::test]
async fn renders_only_what_the_read_mask_names() {
    let fixture = Fixture::simulating().await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );
    let mut request = request(transaction);
    request.read_mask = Some(FieldMask::from_paths(["transaction.effects.status"]));

    let response = fixture
        .simulate(request)
        .await
        .expect("the transfer simulates");

    assert!(response.command_outputs.is_empty());
    let executed = response
        .transaction
        .expect("the response has a transaction");
    assert!(executed.transaction.is_none());
    assert!(executed.balance_changes.is_empty());
    assert!(executed.objects.is_none());
    let effects = executed.effects.expect("the response has effects");
    assert!(effects.status.is_some());
    assert!(effects.bcs.is_none() && effects.changed_objects.is_empty());
}

/// kv-rpc has no index of the coins an address owns, so a request that needs coin selection is
/// sent to a server that has one.
#[tokio::test]
async fn refuses_coin_selection_as_no_rpc_indexes() {
    let fixture = Fixture::simulating().await;
    let transaction = fixture.transfer(SuiAddress::random_for_testing_only(), vec![]);
    let mut request = request(transaction);
    request.do_gas_selection = Some(true);

    let status = fixture.simulate(request).await.unwrap_err();

    assert_not_served_here(&status, "no_rpc_indexes");
}

/// The snapshot reads `objects_v2` at the served checkpoint, so a replica without it refuses
/// even with simulation enabled.
#[tokio::test]
async fn refuses_without_objects_v2() {
    let fixture = Fixture::new(AlphaFeatures::default(), Some(config())).await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );

    let status = fixture.simulate(request(transaction)).await.unwrap_err();

    assert_not_served_here(&status, "disabled_by_config");
    assert!(status.message().contains("enable-objects-v2"), "{status:?}");
}

/// An invalid read mask, or a missing transaction, is refused before the served height is needed,
/// so a replica without one refuses it as invalid too.
#[tokio::test]
async fn refuses_an_invalid_request_before_reading_the_served_height() {
    let fixture = Fixture::simulating().await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );
    let simulate = |request| {
        fixture.service().simulate(
            Err(RpcError::new(tonic::Code::Unavailable, "no served height")),
            fixture.server.limited_client("Test", None),
            fixture.server.package_resolver.package_store().clone(),
            None,
            request,
        )
    };
    let mut invalid = request(transaction.clone());
    invalid.read_mask = Some(FieldMask::from_paths(["transaction.not_a_field"]));

    let status = tonic::Status::from(simulate(invalid).await.unwrap_err());
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");

    let status = tonic::Status::from(
        simulate(SimulateTransactionRequest::default())
            .await
            .unwrap_err(),
    );
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
    let details = <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(status.details())
        .expect("status details decode as google.rpc.Status");
    let violations: Vec<String> = details
        .details
        .iter()
        .filter_map(|detail| detail.to_msg::<BadRequest>().ok())
        .flat_map(|bad_request| bad_request.field_violations)
        .map(|violation| violation.field)
        .collect();
    assert_eq!(violations, ["transaction"], "{status:?}");

    let status = tonic::Status::from(simulate(request(transaction)).await.unwrap_err());
    assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
}

/// A request as an SDK sends it resolves its object inputs at the served checkpoint, gets its
/// gas price from the served epoch and its budget from an estimation run, and pays for gas from
/// the sender's address balance.
#[tokio::test]
async fn resolves_and_estimates_an_unresolved_request() {
    let fixture = Fixture::simulating().await;
    let balance = AccumulatorValue::create_for_testing(
        fixture.sender,
        Balance::type_tag(GAS::type_tag()),
        1_000_000_000_000,
    );
    insert_live(&fixture.mock, 1, &balance).await;
    let coin = fixture
        .gas_coins()
        .nth(1)
        .expect("the sender owns two gas coins");
    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .transfer_object(
            SuiAddress::random_for_testing_only(),
            coin.compute_full_object_reference(),
        )
        .expect("transfer the coin");
    let transaction = TransactionData::new_programmable(
        fixture.sender,
        vec![],
        builder.finish(),
        GAS_BUDGET,
        fixture.reference_gas_price,
    );
    let mut request = unresolved_request(transaction);
    request.do_gas_selection = Some(true);

    let response = fixture
        .simulate(request)
        .await
        .expect("the transfer simulates");

    let executed = response
        .transaction
        .expect("the response has a transaction");
    let simulated: TransactionData = executed
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.bcs.as_ref())
        .expect("the transaction has BCS")
        .deserialize()
        .expect("the transaction BCS decodes");
    assert!(
        simulated
            .input_objects()
            .expect("the inputs are valid")
            .contains(&InputObjectKind::ImmOrOwnedMoveObject(
                coin.compute_object_reference()
            )),
        "{simulated:?}"
    );
    let gas_data = simulated.gas_data();
    assert!(gas_data.payment.is_empty(), "{gas_data:?}");
    assert_eq!(gas_data.price, fixture.reference_gas_price);
    let max_budget = ProtocolConfig::get_for_max_version_UNSAFE().max_tx_gas();
    assert!(
        gas_data.budget > 0 && gas_data.budget < max_budget,
        "the budget {} is not an estimate",
        gas_data.budget
    );
    assert!(
        matches!(
            simulated.expiration(),
            TransactionExpiration::ValidDuring { .. }
        ),
        "{:?}",
        simulated.expiration()
    );
    let effects: TransactionEffects = executed
        .effects
        .as_ref()
        .and_then(|effects| effects.bcs.as_ref())
        .expect("the effects have BCS")
        .deserialize()
        .expect("the effects BCS decode");
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}

/// A Move abort in the simulation renders its clever error, from the aborting package as BigTable
/// holds it at the served checkpoint, and an execution that failed returns no command outputs.
#[tokio::test]
async fn renders_the_clever_error_of_an_abort_without_command_outputs() {
    let fixture = Fixture::simulating().await;
    let package = aborting_package(ObjectID::random(), "EAborted", 7);
    insert_live(&fixture.mock, 1, &package).await;
    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .move_call(
            package.id(),
            "DUMMY".parse().unwrap(),
            "foo".parse().unwrap(),
            vec![],
            vec![],
        )
        .unwrap();
    let transaction = TransactionData::new_programmable(
        fixture.sender,
        vec![fixture.gas_coin().compute_object_reference()],
        builder.finish(),
        GAS_BUDGET,
        fixture.reference_gas_price,
    );

    let response = fixture
        .simulate(request(transaction))
        .await
        .expect("the transaction simulates");

    assert!(
        response.command_outputs.is_empty(),
        "{:?}",
        response.command_outputs
    );
    let executed = response
        .transaction
        .expect("the response has a transaction");
    assert_eq!(clever_error_of(&executed), expected("EAborted", 7));
}

/// A transaction that does not use the gas coin pays for gas from the sender's address balance,
/// read at the served checkpoint, and gets the validity window of the served epoch on the
/// simulated chain.
#[tokio::test]
async fn pays_gas_from_the_address_balance() {
    let fixture = Fixture::simulating().await;
    let balance = AccumulatorValue::create_for_testing(
        fixture.sender,
        Balance::type_tag(GAS::type_tag()),
        1_000_000_000_000,
    );
    insert_live(&fixture.mock, 1, &balance).await;
    let coin = fixture
        .gas_coins()
        .nth(1)
        .expect("the sender owns two gas coins");
    let recipient = SuiAddress::random_for_testing_only();
    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .transfer_object(recipient, coin.compute_full_object_reference())
        .expect("transfer the coin");
    let transaction = TransactionData::new_programmable(
        fixture.sender,
        vec![],
        builder.finish(),
        GAS_BUDGET,
        fixture.reference_gas_price,
    );
    let mut request = request(transaction);
    request.do_gas_selection = Some(true);

    let response = fixture
        .simulate(request)
        .await
        .expect("the transfer simulates");

    let executed = response
        .transaction
        .expect("the response has a transaction");
    let simulated: TransactionData = executed
        .transaction
        .as_ref()
        .and_then(|transaction| transaction.bcs.as_ref())
        .expect("the transaction has BCS")
        .deserialize()
        .expect("the transaction BCS decodes");
    assert!(simulated.gas_data().payment.is_empty(), "{simulated:?}");
    let TransactionExpiration::ValidDuring {
        min_epoch,
        max_epoch,
        chain,
        ..
    } = simulated.expiration()
    else {
        panic!("expected a validity window: {:?}", simulated.expiration());
    };
    assert_eq!((*min_epoch, *max_epoch), (Some(0), Some(1)));
    assert_eq!(*chain, fixture.chain_identifier);
    let effects: TransactionEffects = executed
        .effects
        .as_ref()
        .and_then(|effects| effects.bcs.as_ref())
        .expect("the effects have BCS")
        .deserialize()
        .expect("the effects BCS decode");
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}

/// The backend's reads answer from the snapshot at the served checkpoint, in the served epoch,
/// and fail once a read of the snapshot has failed, rather than answer that the data is absent.
#[tokio::test]
async fn backend_reads_fail_once_the_snapshot_is_poisoned() {
    let fixture = Fixture::simulating().await;
    let gas = fixture.gas_coin().clone();
    let broken = ObjectID::random();
    insert_undecodable_row(&fixture.mock, broken, 1).await;
    let simulator = Arc::new(Simulator::new(
        fixture.chain_identifier,
        1 << 26,
        &Registry::new(),
    ));
    let served = ServedHeight {
        checkpoint: SERVED_CHECKPOINT,
        epoch: 0,
    };
    let (store, epoch) = simulator
        .snapshot(
            fixture.server.limited_client("Test", Some(served)),
            served,
            ReadLimits {
                read_timeout: Duration::from_secs(10),
                deadline: Instant::now() + Duration::from_secs(60),
            },
        )
        .await
        .expect("open a snapshot");
    let sender = fixture.sender;
    let transfer = fixture.transfer(SuiAddress::random_for_testing_only(), vec![gas.clone()]);
    let (results, received) = std::sync::mpsc::channel();

    let error = store
        .run_blocking(move |snapshot| {
            let backend = KvSimulationBackend::new(&simulator, snapshot, &epoch);
            let parameters = backend.parameters().expect("the epoch's parameters");
            results
                .send((
                    backend.chain_identifier(),
                    backend.current_epoch().ok(),
                    parameters.reference_gas_price,
                    parameters.protocol_config.version,
                    backend.get_object(&gas.id()).ok().flatten(),
                    backend
                        .get_object(&ObjectID::random())
                        .map(|object| object.is_none())
                        .ok(),
                    backend.sui_address_balance(sender).ok(),
                    // This run fills the snapshot's caches with every read of the transfer.
                    backend
                        .simulate_transaction(transfer.clone(), TransactionChecks::Enabled, false)
                        .is_ok_and(|result| result.effects.status().is_ok()),
                    backend.get_object(&broken).is_err(),
                    // The snapshot's caches answer these, but the backend fails them anyway.
                    backend.get_object(&gas.id()).is_err(),
                    backend.sui_address_balance(sender).is_err(),
                    backend
                        .simulate_transaction(transfer, TransactionChecks::Enabled, false)
                        .is_err(),
                ))
                .expect("send the reads");
        })
        .await
        .expect_err("the broken read poisons the snapshot");

    assert_eq!(error.code(), tonic::Code::Internal, "{error:?}");
    let (
        chain_identifier,
        current_epoch,
        reference_gas_price,
        protocol_version,
        found,
        missing,
        balance,
        simulated,
        broken_failed,
        poisoned_cached_object_failed,
        poisoned_balance_failed,
        poisoned_simulation_failed,
    ) = received.recv().expect("receive the reads");
    assert_eq!(chain_identifier, fixture.chain_identifier);
    assert_eq!(current_epoch, Some(0));
    assert_eq!(reference_gas_price, fixture.reference_gas_price);
    assert_eq!(
        protocol_version,
        ProtocolConfig::get_for_max_version_UNSAFE().version
    );
    assert_eq!(found, Some(fixture.gas_coin().clone()));
    assert_eq!(missing, Some(true));
    assert_eq!(balance, Some(None));
    assert!(simulated);
    assert!(broken_failed);
    assert!(poisoned_cached_object_failed);
    assert!(poisoned_balance_failed);
    assert!(poisoned_simulation_failed);
}

/// A request waits for a permit within its timeout. One that gets none in time never ran, and
/// answers `Unavailable`, which a client retries on another replica.
#[tokio::test]
async fn a_request_that_gets_no_permit_in_time_answers_unavailable() {
    // The first request waits out the whole timeout. The second runs a cold simulation within
    // it, which loads and verifies the framework packages, and which took over 2 s while the rest
    // of the suite ran alongside.
    let fixture = Fixture::new(
        OBJECTS_V2,
        Some(SimulateTransactionConfig {
            max_concurrency: 1,
            timeout: Duration::from_secs(10),
            ..config()
        }),
    )
    .await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );

    let permit = fixture
        .service()
        .permits()
        .acquire()
        .await
        .expect("acquire the only permit");
    let mut simulate = Box::pin(fixture.simulate(request(transaction.clone())));
    tokio::select! {
        answer = &mut simulate => panic!("the request answered without a permit: {answer:?}"),
        () = fixture.until_gauge("kv_rpc_simulate_waiting_requests", 1) => {}
    }
    let status = simulate.await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
    assert_eq!(fixture.gauge("kv_rpc_simulate_waiting_requests"), 0);
    let waits = fixture
        .metric("kv_rpc_simulate_permit_wait_ms")
        .get_histogram()
        .clone();
    assert_eq!(waits.get_sample_count(), 1);
    assert!(waits.get_sample_sum() >= 9_000.0, "{waits:?}");
    // Nothing that took a snapshot ran.
    assert_eq!(fixture.reads().requests, 0);
    assert!(
        status.message().contains("no simulation could start"),
        "{status:?}"
    );

    drop(permit);
    fixture
        .simulate(request(transaction))
        .await
        .expect("the transfer simulates once the permit is free");
}

/// A request that runs past its timeout answers `DeadlineExceeded`.
#[tokio::test]
async fn a_request_that_runs_past_its_timeout_answers_deadline_exceeded() {
    let fixture = Fixture::new(
        OBJECTS_V2,
        Some(SimulateTransactionConfig {
            timeout: Duration::from_millis(200),
            ..config()
        }),
    )
    .await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(5))
        .await;

    let status = fixture.simulate(request(transaction)).await.unwrap_err();

    assert_eq!(status.code(), tonic::Code::DeadlineExceeded, "{status:?}");
}

/// A request that ends before its simulation starts, as one whose client goes away during its
/// prefetch does, records its reads when it ends.
#[tokio::test]
async fn a_request_that_ends_early_records_its_reads() {
    let fixture = Fixture::simulating().await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );
    // A first request builds the epoch's context, so that the next one takes its snapshot
    // without a read.
    fixture
        .simulate(request(transaction.clone()))
        .await
        .expect("the transfer simulates");
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    let before = fixture.reads();

    let mut simulate = Box::pin(fixture.simulate(request(transaction)));
    tokio::select! {
        answer = &mut simulate => panic!("the request answered before its reads: {answer:?}"),
        () = fixture.until_gauge("kv_rpc_simulate_running_requests", 1) => {}
    }
    assert_eq!(fixture.reads().since(before).requests, 0);
    drop(simulate);

    assert_eq!(fixture.gauge("kv_rpc_simulate_running_requests"), 0);
    let reads = fixture.reads().since(before);
    assert!(
        (reads.requests, reads.prefetches) == (1, 0) && reads.prefetch > 0,
        "{reads:?}"
    );
}

/// A request that ends while its simulation blocks on a read counts when the simulation returns,
/// with the read and the failure that the request's end causes.
#[tokio::test]
async fn a_simulation_that_outlives_its_request_records_its_failure() {
    let fixture = Fixture::new(
        OBJECTS_V2,
        Some(SimulateTransactionConfig {
            prefetch: false,
            ..config()
        }),
    )
    .await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );
    // A first request builds the epoch's context, so that the next one takes its snapshot
    // without a read, and its simulation starts at once.
    fixture
        .simulate(request(transaction.clone()))
        .await
        .expect("the transfer simulates");
    fixture
        .mock
        .set_read_rows_latency(Duration::from_secs(30))
        .await;
    let before = fixture.reads();

    let mut simulate = Box::pin(fixture.simulate(request(transaction)));
    tokio::select! {
        answer = &mut simulate => panic!("the request answered before its reads: {answer:?}"),
        () = fixture.until_gauge("kv_rpc_simulate_running_requests", 1) => {}
    }
    drop(simulate);

    // The simulation records the request before it releases its permit.
    fixture
        .until_gauge("kv_rpc_simulate_running_requests", 0)
        .await;
    let reads = fixture.reads().since(before);
    assert!(reads.requests == 1 && reads.executions == 0, "{reads:?}");
    assert_eq!((reads.blocking, reads.misses), (1, 1), "{reads:?}");
    assert_eq!(fixture.snapshot_failures("cancelled"), 1);
}

/// `start_service` refuses a simulation config that allows no request to run.
#[tokio::test]
async fn start_service_refuses_an_invalid_simulation_config() {
    let fixture = Fixture::new(OBJECTS_V2, None).await;

    let mut server = fixture.server.clone();
    server.watermark_source = WatermarkSource::Bigtable;
    let Err(error) = server
        .start_service(
            local_address(),
            ServerConfig {
                simulate_transaction: Some(SimulateTransactionConfig {
                    max_concurrency: 0,
                    ..config()
                }),
                ..Default::default()
            },
        )
        .await
    else {
        panic!("an invalid config fails startup");
    };

    assert!(
        format!("{error:#}").contains("max_concurrency must be between 1 and"),
        "{error:#}"
    );
}

/// A failed read of the snapshot fails the request with the read's error, whatever the
/// simulation made of the missing object. With the prefetch, the prefetch's read of the object
/// fails first, and the request reads it again.
#[tokio::test]
async fn a_failed_read_fails_the_request() {
    let mut fixture = Fixture::simulating().await;
    let gas = fixture.gas_coin().clone();
    insert_undecodable_row(&fixture.mock, gas.id(), gas.version().value() + 1).await;
    let transaction = fixture.transfer(SuiAddress::random_for_testing_only(), vec![gas.clone()]);

    for prefetch in [true, false] {
        fixture.serve_under(SimulateTransactionConfig {
            prefetch,
            ..config()
        });

        let status = fixture
            .simulate(request(transaction.clone()))
            .await
            .unwrap_err();

        assert_eq!(
            status.code(),
            tonic::Code::Internal,
            "{prefetch}: {status:?}"
        );
        assert!(
            status.message().contains(&gas.id().to_string()),
            "{prefetch}: {status:?}"
        );
        assert_eq!(fixture.reads().failures, u64::from(prefetch));
        assert_eq!(fixture.snapshot_failures("read_error"), 1, "{prefetch}");
    }
}

/// A failed read of an implicitly read system object stops the request before the core reads
/// the transaction's inputs, so the adapter never finds the object missing. The request blocks
/// on that one read, with the prefetch or without it.
#[tokio::test]
async fn a_failed_read_of_a_system_object_stops_the_request_before_the_core_runs() {
    let mut fixture = Fixture::simulating().await;
    let system_object = IMPLICITLY_READ_SYSTEM_OBJECTS[0];
    insert_undecodable_row(&fixture.mock, system_object, 2).await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );

    for prefetch in [true, false] {
        fixture.serve_under(SimulateTransactionConfig {
            prefetch,
            ..config()
        });
        fixture.mock.clear_read_rows_calls().await;

        let status = fixture
            .simulate(request(transaction.clone()))
            .await
            .unwrap_err();

        assert_eq!(
            status.code(),
            tonic::Code::Internal,
            "{prefetch}: {status:?}"
        );
        assert!(
            status.message().contains(&system_object.to_string()),
            "{prefetch}: {status:?}"
        );
        let reads = fixture.reads();
        assert_eq!(
            (reads.blocking, reads.failures, reads.executions),
            (1, u64::from(prefetch), 0),
            "{prefetch}"
        );
        assert_eq!(fixture.snapshot_failures("read_error"), 1, "{prefetch}");
        let calls = fixture.mock.read_rows_calls().await;
        assert!(
            !calls
                .iter()
                .any(|call| call.table == object_versions_by_checkpoint::NAME)
        );
        let object_reads = calls
            .iter()
            .filter(|call| call.table == objects_v2::NAME)
            .count();
        assert_eq!(object_reads as u64, reads.prefetch + reads.blocking);
    }
}

/// A transaction that fails in the run that estimates its budget answers with the failure, and
/// with its clever error rendered as the effects of a simulation render it.
#[tokio::test]
async fn an_estimation_failure_renders_its_clever_error() {
    let fixture = Fixture::simulating().await;
    let package_id = ObjectID::random();
    let package = Object::new_package(
        &[module(package_id, "EEstimated", 1)],
        TransactionDigest::genesis_marker(),
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        [],
    )
    .expect("build the package");
    insert_live(&fixture.mock, 1, &package).await;
    let ExecutionStatus::Failure(failure) = move_abort(package.id(), clever_abort_code()) else {
        panic!("a Move abort is a failure");
    };
    let served = ServedHeight {
        checkpoint: SERVED_CHECKPOINT,
        epoch: 0,
    };
    let clever_errors = CleverErrorResolver::new(
        fixture.server.limited_client("Test", Some(served)),
        fixture.server.package_resolver.clone(),
    );
    let executed_at = ExecutedAt {
        checkpoint: Some(served.checkpoint),
        epoch: served.epoch,
    };

    let status = tonic::Status::from(
        estimation_failure_error(failure.clone(), &clever_errors, executed_at).await,
    );

    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
    assert_eq!(
        error_info(&status).reason,
        ErrorReason::TransactionExecutionFailed.as_str_name()
    );
    let details = <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(status.details())
        .expect("status details decode as google.rpc.Status");
    let execution_errors: Vec<ProtoExecutionError> = details
        .details
        .iter()
        .filter_map(|detail| detail.to_msg::<ProtoExecutionError>().ok())
        .filter(|error| error.error_details.is_some())
        .collect();
    let [execution_error] = execution_errors.as_slice() else {
        panic!("expected one ExecutionError in {status:?}");
    };
    let Some(sui_rpc::proto::sui::rpc::v2::execution_error::ErrorDetails::Abort(abort)) =
        &execution_error.error_details
    else {
        panic!("expected a Move abort: {execution_error:?}");
    };
    assert_eq!(abort.clever_error, expected("EEstimated", 1));

    // A failure that is not an abort keeps its kind.
    let failure = ExecutionFailure::new(ExecutionErrorKind::InsufficientCoinBalance, Some(0));
    let status =
        tonic::Status::from(estimation_failure_error(failure, &clever_errors, executed_at).await);
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
    assert_eq!(
        error_info(&status).metadata.get("kind").map(String::as_str),
        Some("INSUFFICIENT_COIN_BALANCE")
    );
}

/// Both listeners serve simulations when `start_service` is configured to.
#[tokio::test]
async fn start_service_serves_simulations_on_both_listeners() {
    let fixture = Fixture::new(OBJECTS_V2, None).await;
    let transaction = fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    );
    let primary = local_address();
    let plaintext = local_address();
    let mut server = fixture.server.clone();
    server.watermark_source = WatermarkSource::Bigtable;
    let _service = server
        .start_service(
            primary,
            ServerConfig {
                plaintext_address: Some(plaintext),
                simulate_transaction: Some(config()),
                ..Default::default()
            },
        )
        .await
        .expect("start kv-rpc listeners");

    for address in [primary, plaintext] {
        let mut client = TransactionExecutionServiceClient::connect(format!("http://{address}"))
            .await
            .unwrap_or_else(|e| panic!("connect to {address}: {e}"));
        let response = client
            .simulate_transaction(request(transaction.clone()))
            .await
            .unwrap_or_else(|status| panic!("simulate through {address}: {status:?}"))
            .into_inner();
        assert!(response.transaction.is_some());
    }
}

/// A request pinned at a higher checkpoint can reuse every unchanged input, including the
/// packages needed for execution. Compare the actual effects with an uncached request.
#[tokio::test]
async fn a_transfer_reuses_unchanged_contents_across_checkpoints() {
    let mut fixture = Fixture::simulating().await;
    let mut request = request(fixture.transfer(
        SuiAddress::random_for_testing_only(),
        vec![fixture.gas_coin().clone()],
    ));
    request.read_mask = Some(FieldMask::from_paths(["transaction.effects.bcs"]));
    let expected = fixture.simulate(request.clone()).await.unwrap();
    assert!(
        expected
            .transaction
            .as_ref()
            .and_then(|tx| tx.effects.as_ref())
            .and_then(|effects| effects.bcs.as_ref())
            .is_some()
    );

    for prefetch in [true, false] {
        fixture.serve_under(SimulateTransactionConfig {
            prefetch,
            ..config()
        });
        fixture.server.client = fixture
            .server
            .client
            .clone()
            .with_read_cache(256 << 20)
            .with_cache_progress(|_| {
                Some(CommitterWatermark {
                    checkpoint_hi_inclusive: SERVED_CHECKPOINT + 1,
                    ..Default::default()
                })
            });
        let cache = Arc::new(VersionCache::new(64 << 20, &Registry::new()));
        cache.reset(Some(SERVED_CHECKPOINT));
        for checkpoint in [SERVED_CHECKPOINT, SERVED_CHECKPOINT + 1] {
            if checkpoint > SERVED_CHECKPOINT {
                cache.advance(SERVED_CHECKPOINT, checkpoint, &[]).unwrap();
            }
            fixture.mock.clear_read_rows_calls().await;
            let served = ServedHeight {
                checkpoint,
                epoch: 0,
            };
            let client = fixture
                .server
                .limited_client("SimulateTransaction", Some(served))
                .with_version_cache(Some(cache.clone()));
            let response = fixture
                .service()
                .simulate(
                    Ok(served),
                    client,
                    fixture.server.package_resolver.package_store().clone(),
                    None,
                    request.clone(),
                )
                .await
                .unwrap();
            assert_eq!(
                response, expected,
                "prefetch {prefetch}, checkpoint {checkpoint}"
            );
            let calls = fixture.mock.read_rows_calls().await;
            assert!(
                !calls
                    .iter()
                    .any(|call| call.table == object_versions_by_checkpoint::NAME)
            );
            assert_eq!(
                calls.iter().any(|call| call.table == objects_v2::NAME),
                checkpoint == SERVED_CHECKPOINT,
                "prefetch {prefetch}, checkpoint {checkpoint}: {calls:?}"
            );
        }
    }
}

/// The prefetch changes no answer, and each request blocks on fewer reads with it than without
/// it: a transfer paid with a coin, one paid from the address balance, one whose input and
/// budget the core resolves, a clever abort, calls into a user package and into the framework
/// that the core resolves, and a missing gas coin. With the prefetch, a request blocks on no read
/// but the Sui system package, which the first simulation of an epoch loads.
#[tokio::test]
async fn the_prefetch_changes_no_answer_and_takes_reads_off_the_blocking_thread() {
    let mut fixture = Fixture::simulating().await;
    let balance = AccumulatorValue::create_for_testing(
        fixture.sender,
        Balance::type_tag(GAS::type_tag()),
        1_000_000_000_000,
    );
    insert_live(&fixture.mock, 1, &balance).await;
    let package = aborting_package(ObjectID::random(), "EAborted", 7);
    insert_live(&fixture.mock, 1, &package).await;
    let recipient = SuiAddress::random_for_testing_only();
    let gas = fixture.gas_coin().clone();
    let coin = fixture
        .gas_coins()
        .nth(1)
        .expect("the sender owns two gas coins")
        .clone();
    let programmable = |kind, payment: Vec<Object>| {
        TransactionData::new_programmable(
            fixture.sender,
            payment
                .iter()
                .map(|object| object.compute_object_reference())
                .collect(),
            kind,
            GAS_BUDGET,
            fixture.reference_gas_price,
        )
    };
    let transfer_coin = |payment: Vec<Object>| {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .transfer_object(recipient, coin.compute_full_object_reference())
            .expect("transfer the coin");
        programmable(builder.finish(), payment)
    };
    // The core resolves the inputs of these requests, and estimates their budgets, with `gas`
    // paying for gas.
    let resolved = |transaction: TransactionData| {
        let mut request = unresolved_request(transaction);
        let mut reference = ObjectReference::default();
        let (id, version, digest) = gas.compute_object_reference();
        reference.object_id = Some(id.to_canonical_string(true));
        reference.version = Some(version.value());
        reference.digest = Some(digest.to_string());
        let mut payment = GasPayment::default();
        payment.objects = vec![reference];
        payment.owner = Some(fixture.sender.to_string());
        request.transaction.as_mut().unwrap().gas_payment = Some(payment);
        request.do_gas_selection = Some(true);
        request
    };

    // A fixed validity window, because the core draws a random nonce for one it sets.
    let mut balance_gas = transfer_coin(vec![]);
    *balance_gas.expiration_mut() = TransactionExpiration::ValidDuring {
        min_epoch: Some(0),
        max_epoch: Some(1),
        min_timestamp: None,
        max_timestamp: None,
        chain: fixture.chain_identifier,
        nonce: 7,
    };
    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .move_call(
            package.id(),
            "DUMMY".parse().unwrap(),
            "foo".parse().unwrap(),
            vec![],
            vec![],
        )
        .unwrap();
    let call_package = builder.finish();
    let mut builder = ProgrammableTransactionBuilder::new();
    let coin_argument = builder
        .obj(ObjectArg::ImmOrOwnedObject(coin.compute_object_reference()))
        .unwrap();
    builder.programmable_move_call(
        SUI_FRAMEWORK_PACKAGE_ID,
        "coin".parse().unwrap(),
        "value".parse().unwrap(),
        vec![GAS::type_tag()],
        vec![coin_argument],
    );
    let call_framework = builder.finish();
    let missing_gas = Object::with_id_owner_for_testing(ObjectID::random(), fixture.sender);
    // Each request, whether the core answers it with a response, and how many times the core
    // runs its transaction: twice for one whose budget it estimates.
    let requests = [
        (
            "a transfer",
            request(fixture.transfer(recipient, vec![gas.clone()])),
            true,
            1,
        ),
        ("address balance gas", request(balance_gas), true, 1),
        ("resolution", resolved(transfer_coin(vec![])), true, 2),
        (
            "a clever abort",
            request(programmable(call_package.clone(), vec![gas.clone()])),
            true,
            1,
        ),
        (
            "a resolved call into a user package",
            resolved(programmable(call_package, vec![])),
            true,
            2,
        ),
        (
            "a resolved call into the framework",
            resolved(programmable(call_framework, vec![])),
            true,
            2,
        ),
        (
            "a missing gas coin",
            request(fixture.transfer(recipient, vec![missing_gas])),
            false,
            1,
        ),
    ];

    let mut runs = Vec::new();
    for prefetch in [true, false] {
        fixture.serve_under(SimulateTransactionConfig {
            prefetch,
            ..config()
        });
        let mut run = Vec::new();
        for (_, request, _, _) in &requests {
            let before = fixture.reads();
            let answer = fixture
                .simulate(request.clone())
                .await
                .map_err(|status| (status.code(), status.message().to_owned()));
            run.push((answer, fixture.reads().since(before)));
        }
        runs.push(run);
    }

    let [with_prefetch, without_prefetch] = runs.as_slice() else {
        unreachable!("one run with the prefetch and one without");
    };
    let cases = requests
        .iter()
        .zip_debug_eq(with_prefetch)
        .zip_debug_eq(without_prefetch);
    for (index, (((case, _, answers, executions), with), without)) in cases.enumerate() {
        let (with_answer, with_reads) = with;
        let (without_answer, without_reads) = without;
        assert_eq!(with_answer, without_answer, "{case}");
        assert_eq!(with_answer.is_ok(), *answers, "{case}: {with_answer:?}");
        // The first simulation of the service's epoch loads the Sui system package, which the
        // prefetch does not name, and blocks on its single latest scan.
        let (blocking, misses) = if index == 0 { (1, 1) } else { (0, 0) };
        assert!(
            (with_reads.requests, with_reads.prefetches) == (1, 1)
                && with_reads.prefetch > 0
                && with_reads.failures == 0
                && with_reads.hits > 0
                && (with_reads.blocking, with_reads.misses) == (blocking, misses)
                && (blocking > 0 || with_reads.blocked_ms == 0.0),
            "{case}: {with_reads:?} with the prefetch"
        );
        assert!(
            (without_reads.requests, without_reads.prefetches) == (1, 0)
                && without_reads.prefetch == 0
                && (without_reads.hits, without_reads.unused) == (0, 0)
                && without_reads.blocking > blocking
                && without_reads.misses > misses
                && without_reads.blocked_ms > 0.0,
            "{case}: {without_reads:?} without the prefetch"
        );
        assert_eq!(
            (with_reads.executions, without_reads.executions),
            (*executions, *executions),
            "{case}"
        );
    }
}
