// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! These tests send each `TransactionExecutionService/SimulateTransaction` request to kv-rpc, which
//! simulates against BigTable at its served checkpoint, and to the fullnode of the test cluster
//! whose checkpoints kv-rpc indexes, and compare the answers.
//!
//! Three kv-rpc servers read the same BigTable emulator: uncached, `READ_CACHE` with polling,
//! and `READ_CACHE` with streamed version caching. Both cached replicas answer each request
//! twice. Each answer is compared with the fullnode's.
//!
//! Before each comparison kv-rpc serves at least the checkpoint of the last transaction the test
//! executed, so all servers read the same versions of the objects a simulation names. The servers
//! can still differ in what changes at every checkpoint, such as the clock, so no simulation here
//! reads it.
//!
//! The servers differ by design in ways that the tests leave out or assert:
//!
//! - kv-rpc suggests no gas price.
//! - kv-rpc renders no `Display` for an object.
//! - kv-rpc resolves the constant names of a clever abort from the packages at its served
//!   checkpoint, while the fullnode uses its latest packages. No test upgrades a package, so the
//!   two agree here.
//! - kv-rpc never restricts a transaction that it resolves to allowed proposers.
//! - kv-rpc refuses an owned input at a version that a transaction consumed.
//! - kv-rpc cannot select gas coins.
//!
//! kv-rpc's configuration does not validate unless `enable-objects-v2` is on when simulation is
//! on, so no test runs a simulation without it. The indexer then does not write the `objects`
//! table, so these tests also check that no simulation reads it.

use std::path::PathBuf;
use std::time::Duration;

use move_core_types::identifier::Identifier;
use move_core_types::language_storage::TypeTag;
use prometheus::Registry;
use prost::Message as _;
use sui_indexer_alt_e2e_tests::OffchainCluster;
use sui_indexer_alt_e2e_tests::OffchainClusterConfig;
use sui_indexer_alt_framework::ingestion::ClientArgs;
use sui_indexer_alt_framework::ingestion::ingestion_client::IngestionClientArgs;
use sui_kv_rpc::KvRpcConfig;
use sui_kv_rpc::ReadCacheConfig;
use sui_rpc::client::Client;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::merge::Merge;
use sui_rpc::proto::google::rpc::ErrorInfo;
use sui_rpc::proto::google::rpc::Status as RpcStatus;
use sui_rpc::proto::sui::rpc::v2::CommandResult;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::GasPayment;
use sui_rpc::proto::sui::rpc::v2::GetServiceInfoRequest;
use sui_rpc::proto::sui::rpc::v2::Input;
use sui_rpc::proto::sui::rpc::v2::ObjectReference;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::Transaction as ProtoTransaction;
use sui_rpc::proto::sui::rpc::v2::execution_error::ErrorDetails;
use sui_rpc::proto::sui::rpc::v2::simulate_transaction_request::TransactionChecks;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
use sui_rpc::proto::sui::rpc::v2::transaction_kind;
use sui_rpc_api::ErrorReason;
use sui_test_transaction_builder::FundSource;
use sui_types::MOVE_STDLIB_PACKAGE_ID;
use sui_types::SUI_DENY_LIST_OBJECT_ID;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::base_types::ObjectID;
use sui_types::base_types::ObjectRef;
use sui_types::base_types::SequenceNumber;
use sui_types::base_types::SuiAddress;
use sui_types::coin_reservation::ParsedObjectRefWithdrawal;
use sui_types::digests::CheckpointDigest;
use sui_types::effects::TransactionEffects;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::gas_coin::GAS;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::Argument;
use sui_types::transaction::Command;
use sui_types::transaction::FundsWithdrawalArg;
use sui_types::transaction::GasData;
use sui_types::transaction::ObjectArg;
use sui_types::transaction::ProgrammableTransaction;
use sui_types::transaction::SharedObjectMutability;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction::TransactionDataV1;
use sui_types::transaction::TransactionExpiration;
use sui_types::transaction::TransactionKind;
use sui_types::transaction::add_gasless_token_for_testing;
use tempfile::TempDir;
use test_cluster::TestCluster;
use test_cluster::TestClusterBuilder;
use test_cluster::addr_balance_test_env::get_sui_accumulator_object_id;

/// How long a test waits for kv-rpc to index what the fullnode has written.
const INDEXING_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the epochs last. It is longer than any test, so epoch 0, which the coin reservation,
/// the gasless transactions, and each `ValidDuring` expiration name, stays current.
const EPOCH_DURATION_MS: u64 = 600_000;

/// The budget of each transaction a test builds with its gas payment and budget set.
const GAS_BUDGET: u64 = 50_000_000;

/// How many MIST a test sends to an address balance, which covers the budget of any simulation
/// here.
const ADDRESS_BALANCE: u64 = 1_000_000_000;

/// The BigTable read cache of the second kv-rpc server. The cache can rely on `consistent_reads`
/// here, because the indexer and kv-rpc use the same single emulator process, so a read sees every
/// write that finished before it.
const READ_CACHE: ReadCacheConfig = ReadCacheConfig {
    capacity_bytes: 64 << 20,
    consistent_reads: true,
};

/// How many times a test sends a request to the fullnode while the fullnode's cache check fails
/// the simulation. See [`simulate_on_fullnode`].
const FULLNODE_ATTEMPTS: usize = 3;

/// Every field of a simulation that both servers render alike. It leaves out
/// `suggested_gas_price`, which kv-rpc does not suggest. It names `transaction.objects.objects`
/// rather than `transaction.objects`, because the fullnode renders no objects for a bare
/// `objects` path.
const PARITY_READ_MASK: &str = "transaction.transaction,transaction.effects,transaction.events,\
    transaction.balance_changes,transaction.objects.objects,command_outputs";

/// One answer from a kv-rpc server to a request.
struct KvRpcAnswer {
    /// The read cache setting of the server, and which sending of the request it answers.
    setting: &'static str,
    answer: Result<SimulateTransactionResponse, tonic::Status>,
}

impl KvRpcAnswer {
    /// The simulation kv-rpc answered with. Panics if kv-rpc refused the request.
    fn expect_simulation(self, case: &str) -> SimulateTransactionResponse {
        let setting = self.setting;
        self.answer
            .unwrap_or_else(|status| panic!("{case}: kv-rpc with {setting}: {status:?}"))
    }

    /// The status kv-rpc refused the request with. Panics if kv-rpc simulated the transaction.
    fn expect_refusal(self, case: &str) -> tonic::Status {
        let setting = self.setting;
        match self.answer {
            Ok(response) => panic!(
                "{case}: kv-rpc with {setting}: expected a refusal, but it simulated: {response:?}"
            ),
            Err(status) => status,
        }
    }
}

/// A test cluster and simulation replicas over its fullnode's indexed checkpoints.
struct SimulatingCluster {
    onchain: TestCluster,
    offchain: OffchainCluster,
    registry: Registry,
    /// The directory the fullnode writes checkpoints to and kv-rpc's indexer reads them from.
    _ingestion_dir: TempDir,
}

impl SimulatingCluster {
    async fn new() -> Self {
        let ingestion_dir = TempDir::new().unwrap();
        let onchain = TestClusterBuilder::new()
            .with_data_ingestion_dir(ingestion_dir.path().to_path_buf())
            .with_epoch_duration_ms(EPOCH_DURATION_MS)
            .build()
            .await;
        let registry = Registry::new();
        let offchain = OffchainCluster::new(
            ClientArgs {
                ingestion: IngestionClientArgs {
                    local_ingestion_path: Some(ingestion_dir.path().to_path_buf()),
                    ..Default::default()
                },
                ..Default::default()
            },
            OffchainClusterConfig {
                kv_rpc_config: KvRpcConfig {
                    enable_simulate_transaction: Some(true),
                    enable_objects_v2: Some(true),
                    ..Default::default()
                },
                kv_rpc_with_read_cache: Some(READ_CACHE),
                kv_rpc_version_cache_bytes: Some(8 << 20),
                ..Default::default()
            },
            &registry,
        )
        .await
        .unwrap();
        Self {
            onchain,
            offchain,
            registry,
            _ingestion_dir: ingestion_dir,
        }
    }

    /// The URL of the kv-rpc server without a read cache.
    fn uncached_kv_rpc_url(&self) -> String {
        self.offchain.kv_rpc_url().to_string()
    }

    /// The URL of the kv-rpc server that reads through `READ_CACHE`.
    fn cached_kv_rpc_url(&self) -> String {
        self.offchain
            .kv_rpc_with_read_cache_url()
            .expect("the cluster runs a kv-rpc with a read cache")
            .to_string()
    }

    fn version_cached_url(&self) -> String {
        self.offchain
            .kv_rpc_with_version_cache_url()
            .unwrap()
            .to_string()
    }

    fn live_version_hits(&self) -> f64 {
        self.registry
            .gather()
            .iter()
            .filter(|family| family.name() == "kv_rpc_version_cache_lookups_total")
            .flat_map(|family| family.get_metric())
            .filter(|metric| {
                [("outcome", "hit"), ("result", "live")]
                    .iter()
                    .all(|&(name, value)| {
                        metric
                            .get_label()
                            .iter()
                            .any(|label| label.name() == name && label.value() == value)
                    })
            })
            .map(|metric| metric.get_counter().value())
            .sum()
    }

    fn sender(&self) -> SuiAddress {
        self.onchain.get_address_0()
    }

    async fn gas_price(&self) -> u64 {
        self.onchain.get_reference_gas_price().await
    }

    /// One of address 0's coins, at its current version.
    async fn gas_coin(&self) -> ObjectRef {
        self.onchain
            .wallet
            .get_one_gas_object_owned_by_address(self.sender())
            .await
            .unwrap()
            .expect("address 0 owns a coin")
    }

    /// A transaction from address 0 that runs `kind`, paid for with one of its coins.
    async fn transaction(&self, kind: ProgrammableTransaction) -> TransactionData {
        TransactionData::new_programmable(
            self.sender(),
            vec![self.gas_coin().await],
            kind,
            GAS_BUDGET,
            self.gas_price().await,
        )
    }

    /// Signs `tx_data` as its sender, executes it on the fullnode, and waits until all kv-rpc
    /// servers serve the checkpoint that includes it. Returns the transaction's effects.
    async fn execute(&self, tx_data: &TransactionData) -> TransactionEffects {
        let executed = self.onchain.sign_and_execute_transaction(tx_data).await;
        let checkpoint = executed
            .checkpoint
            .expect("the fullnode waits for the transaction's checkpoint");
        self.offchain
            .wait_for_kv_rpc(checkpoint, INDEXING_TIMEOUT)
            .await
            .unwrap_or_else(|_| panic!("kv-rpc did not serve checkpoint {checkpoint}"));
        executed.effects
    }

    /// Sends `amount` MIST from address 0's coins to `recipient`'s address balance, and waits
    /// until all kv-rpc servers serve the checkpoint that settles it.
    async fn fund_address_balance(&self, recipient: SuiAddress, amount: u64) {
        let gas = self.gas_coin().await;
        let tx_data = self
            .onchain
            .test_transaction_builder_with_gas_object(self.sender(), gas)
            .await
            .transfer_sui_to_address_balance(FundSource::Coin(gas), vec![(amount, recipient)])
            .build();
        self.execute(&tx_data).await;
    }

    /// The kv-rpc servers' answers to `request`, including a repeat on each cached replica.
    async fn simulate_on_all(
        &self,
        request: &SimulateTransactionRequest,
    ) -> (
        Vec<KvRpcAnswer>,
        Result<SimulateTransactionResponse, tonic::Status>,
    ) {
        let mut on_kv_rpc = Vec::new();
        for (setting, url) in [
            ("read cache off", self.uncached_kv_rpc_url()),
            ("read cache on, first request", self.cached_kv_rpc_url()),
            ("read cache on, repeated request", self.cached_kv_rpc_url()),
            ("version cache on, first request", self.version_cached_url()),
            (
                "version cache on, repeated request",
                self.version_cached_url(),
            ),
        ] {
            let answer = simulate(url, request.clone()).await;
            on_kv_rpc.push(KvRpcAnswer { setting, answer });
        }
        let on_fullnode = simulate_on_fullnode(self.onchain.rpc_url(), request).await;
        (on_kv_rpc, on_fullnode)
    }

    /// Simulates `request` on every server, asserts that each kv-rpc answer equals the fullnode's,
    /// and returns that answer.
    async fn assert_simulates_alike(
        &self,
        case: &str,
        request: &SimulateTransactionRequest,
    ) -> SimulateTransactionResponse {
        let (on_kv_rpc, on_fullnode) = self.simulate_on_all(request).await;
        let on_fullnode =
            on_fullnode.unwrap_or_else(|status| panic!("{case}: fullnode: {status:?}"));
        for answer in on_kv_rpc {
            let setting = answer.setting;
            assert_same_simulation(
                &format!("{case}, kv-rpc with {setting}"),
                &answer.expect_simulation(case),
                &on_fullnode,
            );
        }
        on_fullnode
    }

    /// Simulates `request` on every server, and asserts that each kv-rpc answer refuses it with the
    /// fullnode's status.
    async fn assert_refuses_alike(&self, case: &str, request: &SimulateTransactionRequest) {
        let (on_kv_rpc, on_fullnode) = self.simulate_on_all(request).await;
        let on_fullnode = on_fullnode.expect_err(case);
        for answer in on_kv_rpc {
            let setting = answer.setting;
            let on_kv_rpc = answer.expect_refusal(case);
            assert_eq!(
                on_kv_rpc.code(),
                on_fullnode.code(),
                "{case}: kv-rpc with {setting} {on_kv_rpc:?}, fullnode {on_fullnode:?}"
            );
            assert_eq!(
                on_kv_rpc.message(),
                on_fullnode.message(),
                "{case}: kv-rpc with {setting} {on_kv_rpc:?}, fullnode {on_fullnode:?}"
            );
            assert_eq!(
                status_details(&on_kv_rpc),
                status_details(&on_fullnode),
                "{case}: kv-rpc with {setting}: details"
            );
        }
    }

    /// Simulates `unresolved` on every server, each of which resolves it to a transaction with a
    /// `ValidDuring` expiration for the cluster's chain. Asserts that each transaction kv-rpc
    /// resolves differs from the fullnode's only in the expiration's nonce, which a server draws at
    /// random for each request, that the simulations end alike, and that the fullnode's transaction
    /// simulates alike on every server. Returns the fullnode's transaction and the simulation of
    /// it that the servers agree on.
    async fn assert_resolves_alike_but_for_the_nonce(
        &self,
        case: &str,
        unresolved: &SimulateTransactionRequest,
    ) -> (TransactionData, SimulateTransactionResponse) {
        let (on_kv_rpc, on_fullnode) = self.simulate_on_all(unresolved).await;
        let on_fullnode =
            on_fullnode.unwrap_or_else(|status| panic!("{case}: fullnode: {status:?}"));
        let fullnode_transaction = resolved_transaction(&on_fullnode);
        let TransactionExpiration::ValidDuring {
            chain,
            nonce: fullnode_nonce,
            ..
        } = fullnode_transaction.expiration()
        else {
            panic!("{case}: expected a ValidDuring expiration: {fullnode_transaction:?}");
        };
        assert_eq!(*chain, self.onchain.get_chain_identifier(), "{case}");

        for answer in on_kv_rpc {
            let setting = answer.setting;
            let on_kv_rpc = answer.expect_simulation(case);
            assert_eq!(
                succeeded(&on_kv_rpc),
                succeeded(&on_fullnode),
                "{case}: kv-rpc with {setting} {on_kv_rpc:?}, fullnode {on_fullnode:?}"
            );
            let mut kv_rpc_transaction = resolved_transaction(&on_kv_rpc);
            let TransactionExpiration::ValidDuring { nonce, .. } =
                kv_rpc_transaction.expiration_mut()
            else {
                panic!(
                    "{case}: kv-rpc with {setting}: expected a ValidDuring expiration: \
                     {kv_rpc_transaction:?}"
                );
            };
            *nonce = *fullnode_nonce;
            assert_eq!(
                kv_rpc_transaction, fullnode_transaction,
                "{case}: transaction resolved by kv-rpc with {setting}"
            );
        }

        let response = self
            .assert_simulates_alike(
                &format!("{case}, as the fullnode resolved it"),
                &request(&fullnode_transaction),
            )
            .await;
        (fullnode_transaction, response)
    }
}

/// Simulates `request` on the server at `url`. The client reports no protocol version, so the
/// fullnode leaves each transaction it resolves open to every validator, as kv-rpc always does,
/// instead of restricting it to the validators the fullnode would submit it to.
async fn simulate(
    url: String,
    request: SimulateTransactionRequest,
) -> Result<SimulateTransactionResponse, tonic::Status> {
    let mut client = TransactionExecutionServiceClient::connect(url.clone())
        .await
        .unwrap_or_else(|error| panic!("connect to {url}: {error}"));
    Ok(client.simulate_transaction(request).await?.into_inner())
}

/// Simulates `request` on the fullnode at `url`, up to `FULLNODE_ATTEMPTS` times while the
/// fullnode's cache check fails it.
///
/// In a debug build, each read of an object's latest version checks that the fullnode's object
/// cache agrees with its dirty set and database. The check reads them without a lock that covers
/// all three, so a concurrent commit of a newer version, such as of the accumulator root, can fail
/// it, and the fullnode answers `Internal`. A release build skips the check.
async fn simulate_on_fullnode(
    url: &str,
    request: &SimulateTransactionRequest,
) -> Result<SimulateTransactionResponse, tonic::Status> {
    let mut attempt = 1;
    loop {
        let answer = simulate(url.to_owned(), request.clone()).await;
        match &answer {
            Err(status)
                if attempt < FULLNODE_ATTEMPTS
                    && status.code() == tonic::Code::Internal
                    && status.message().contains("cache is incoherent") =>
            {
                attempt += 1;
            }
            _ => return answer,
        }
    }
}

/// A request to simulate `tx_data` as it is, with nothing to resolve, that reads
/// `PARITY_READ_MASK`.
fn request(tx_data: &TransactionData) -> SimulateTransactionRequest {
    SimulateTransactionRequest::new(ProtoTransaction::from(tx_data.clone()))
        .with_read_mask(FieldMask::from_str(PARITY_READ_MASK))
}

/// A request for `tx_data` as an SDK sends one to be resolved: its kind and sender, with each
/// object input named by its ID alone, and no gas payment, budget, price, or expiration. The
/// server selects gas and estimates the budget. The request reads `PARITY_READ_MASK`.
fn unresolved_request(tx_data: &TransactionData) -> SimulateTransactionRequest {
    let mut proto = ProtoTransaction::merge_from(
        tx_data,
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
    SimulateTransactionRequest::new(proto)
        .with_do_gas_selection(true)
        .with_read_mask(FieldMask::from_str(PARITY_READ_MASK))
}

/// `request` with `payment` as its gas payment, owned by the transaction's sender, each coin
/// named by `reference`.
fn with_gas_payment(
    mut request: SimulateTransactionRequest,
    payment: &[ObjectRef],
    reference: impl Fn(&ObjectRef) -> ObjectReference,
) -> SimulateTransactionRequest {
    let transaction = request.transaction.as_mut().unwrap();
    let mut gas_payment = GasPayment::default();
    gas_payment.owner = transaction.sender.clone();
    gas_payment.objects = payment.iter().map(reference).collect();
    transaction.gas_payment = Some(gas_payment);
    request
}

/// The full reference to the object version `object_ref` names.
fn full_reference(&(id, version, digest): &ObjectRef) -> ObjectReference {
    let mut reference = ObjectReference::default();
    reference.object_id = Some(id.to_canonical_string(true));
    reference.version = Some(version.value());
    reference.digest = Some(digest.to_string());
    reference
}

/// A reference to the object `object_ref` names, by its ID alone.
fn id_reference(&(id, _, _): &ObjectRef) -> ObjectReference {
    let mut reference = ObjectReference::default();
    reference.object_id = Some(id.to_canonical_string(true));
    reference
}

/// Asserts that kv-rpc's simulation equals the fullnode's, one field at a time first, so that a
/// failure names the field that differs.
fn assert_same_simulation(
    case: &str,
    on_kv_rpc: &SimulateTransactionResponse,
    on_fullnode: &SimulateTransactionResponse,
) {
    let kv_rpc = on_kv_rpc.transaction.as_ref();
    let fullnode = on_fullnode.transaction.as_ref();
    assert_eq!(
        kv_rpc.map(|executed| &executed.transaction),
        fullnode.map(|executed| &executed.transaction),
        "{case}: transaction"
    );
    assert_eq!(
        kv_rpc.map(|executed| &executed.effects),
        fullnode.map(|executed| &executed.effects),
        "{case}: effects"
    );
    assert_eq!(
        kv_rpc.map(|executed| &executed.events),
        fullnode.map(|executed| &executed.events),
        "{case}: events"
    );
    assert_eq!(
        kv_rpc.map(|executed| &executed.balance_changes),
        fullnode.map(|executed| &executed.balance_changes),
        "{case}: balance changes"
    );
    assert_eq!(
        kv_rpc.map(|executed| &executed.objects),
        fullnode.map(|executed| &executed.objects),
        "{case}: objects"
    );
    assert_eq!(
        on_kv_rpc.command_outputs, on_fullnode.command_outputs,
        "{case}: command outputs"
    );
    assert_eq!(on_kv_rpc, on_fullnode, "{case}");
}

/// The transaction a simulation resolved, from its BCS.
fn resolved_transaction(response: &SimulateTransactionResponse) -> TransactionData {
    response
        .transaction
        .as_ref()
        .and_then(|executed| executed.transaction.as_ref())
        .and_then(|transaction| transaction.bcs.as_ref())
        .expect("the simulation renders its transaction's BCS")
        .deserialize()
        .expect("the transaction's BCS decodes")
}

/// Whether `response` reports that its transaction succeeded.
fn succeeded(response: &SimulateTransactionResponse) -> bool {
    executed(response)
        .effects
        .as_ref()
        .and_then(|effects| effects.status.as_ref())
        .and_then(|status| status.success)
        .unwrap_or(false)
}

/// The transaction `response` renders.
fn executed(response: &SimulateTransactionResponse) -> &ExecutedTransaction {
    response
        .transaction
        .as_ref()
        .expect("the simulation renders its transaction")
}

/// `status`'s details, decoded.
fn status_details(status: &tonic::Status) -> RpcStatus {
    RpcStatus::decode(status.details()).expect("status details decode as google.rpc.Status")
}

/// The `ErrorInfo` among `status`'s details.
fn error_info(status: &tonic::Status) -> ErrorInfo {
    let error_infos: Vec<ErrorInfo> = status_details(status)
        .details
        .iter()
        .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
        .collect();
    let [error_info] = error_infos.as_slice() else {
        panic!("expected exactly one ErrorInfo in {status:?}");
    };
    error_info.clone()
}

/// The value that the first return value of `result` holds, as BCS.
fn return_value(result: &CommandResult) -> Vec<u8> {
    result.return_values[0]
        .value
        .as_ref()
        .and_then(|bcs| bcs.value.as_ref())
        .expect("the command returns a value")
        .to_vec()
}

/// Asserts that each of `answers` is kv-rpc's refusal to select gas coins: `Unimplemented` /
/// `NOT_SERVED_HERE` with cause `no_rpc_indexes`.
fn assert_cannot_select_coins(case: &str, answers: Vec<KvRpcAnswer>) {
    for answer in answers {
        let setting = answer.setting;
        let status = answer.expect_refusal(case);
        assert_eq!(
            status.code(),
            tonic::Code::Unimplemented,
            "{case}: kv-rpc with {setting}: {status:?}"
        );
        let error_info = error_info(&status);
        assert_eq!(
            error_info.reason,
            ErrorReason::NotServedHere.as_str_name(),
            "{case}: kv-rpc with {setting}: {status:?}"
        );
        assert_eq!(
            error_info.metadata.get("cause").map(String::as_str),
            Some("no_rpc_indexes"),
            "{case}: kv-rpc with {setting}: {status:?}"
        );
    }
}

/// Adds a call to `function` in `module` of `package` with `arguments` to `builder`, and returns
/// the call's result.
fn move_call(
    builder: &mut ProgrammableTransactionBuilder,
    package: ObjectID,
    module: &str,
    function: &str,
    type_arguments: Vec<TypeTag>,
    arguments: Vec<Argument>,
) -> Argument {
    builder.programmable_move_call(
        package,
        Identifier::new(module).unwrap(),
        Identifier::new(function).unwrap(),
        type_arguments,
        arguments,
    )
}

/// A transaction kind that calls `std::u64::max(1, 2)`, which reads no object.
fn u64_max() -> ProgrammableTransaction {
    let mut builder = ProgrammableTransactionBuilder::new();
    let one = builder.pure(1u64).unwrap();
    let two = builder.pure(2u64).unwrap();
    move_call(
        &mut builder,
        MOVE_STDLIB_PACKAGE_ID,
        "u64",
        "max",
        vec![],
        vec![one, two],
    );
    builder.finish()
}

/// kv-rpc simulates transactions over objects as the fullnode simulates them: a transfer, with the
/// parity read mask and with every field, table operations that read and write dynamic fields with
/// the values they return, the same operations with the checks disabled and a mock gas coin, reads
/// of a shared object and of the transaction context, a request whose budget each server estimates
/// for its gas payment, and requests whose inputs each server resolves from their IDs.
#[tokio::test]
async fn simulates_object_transactions_as_the_fullnode_simulates_them() {
    let cluster = SimulatingCluster::new().await;
    let sender = cluster.sender();

    // kv-rpc names the chain the fullnode serves, which coin reservations and `ValidDuring`
    // expirations encode.
    for (setting, url) in [
        ("read cache off", cluster.uncached_kv_rpc_url()),
        ("read cache on", cluster.cached_kv_rpc_url()),
        ("version cache on", cluster.version_cached_url()),
    ] {
        let service_info = Client::new(url)
            .unwrap()
            .ledger_client()
            .get_service_info(GetServiceInfoRequest::default())
            .await
            .unwrap_or_else(|status| panic!("kv-rpc with {setting}: {status:?}"))
            .into_inner();
        assert_eq!(
            service_info.chain_id,
            Some(
                CheckpointDigest::new(*cluster.onchain.get_chain_identifier().as_bytes())
                    .base58_encode()
            ),
            "kv-rpc with {setting}"
        );
    }

    // A `Table<u64, u64>` with entries 1 and 2, owned by the sender. Each entry is a dynamic field
    // that a simulation reads at the checkpoint kv-rpc serves.
    let u64_tag = TypeTag::U64;
    let mut builder = ProgrammableTransactionBuilder::new();
    let table = move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "table",
        "new",
        vec![u64_tag.clone(), u64_tag.clone()],
        vec![],
    );
    for (key, value) in [(1u64, 10u64), (2, 20)] {
        let key = builder.pure(key).unwrap();
        let value = builder.pure(value).unwrap();
        move_call(
            &mut builder,
            SUI_FRAMEWORK_PACKAGE_ID,
            "table",
            "add",
            vec![u64_tag.clone(), u64_tag.clone()],
            vec![table, key, value],
        );
    }
    builder.transfer_arg(sender, table);
    let effects = cluster
        .execute(&cluster.transaction(builder.finish()).await)
        .await;
    let table_ref = effects
        .created()
        .into_iter()
        .find_map(|(object_ref, owner)| {
            (owner == Owner::AddressOwner(sender)).then_some(object_ref)
        })
        .expect("the table is created for the sender");

    let transfer = cluster
        .onchain
        .test_transaction_builder_with_gas_object(sender, cluster.gas_coin().await)
        .await
        .transfer_sui(Some(1), sender)
        .build();
    let response = cluster
        .assert_simulates_alike("transfer", &request(&transfer))
        .await;
    assert!(succeeded(&response), "{response:?}");

    // A request without a read mask reads every field, including the gas price that only the
    // fullnode suggests.
    let mut every_field = request(&transfer);
    every_field.read_mask = None;
    let (on_kv_rpc, on_fullnode) = cluster.simulate_on_all(&every_field).await;
    let mut on_fullnode = on_fullnode.expect("the fullnode renders every field");
    on_fullnode.suggested_gas_price = None;
    for answer in on_kv_rpc {
        let case = format!("transfer with every field, kv-rpc with {}", answer.setting);
        let on_kv_rpc = answer.expect_simulation("transfer with every field");
        assert_eq!(on_kv_rpc.suggested_gas_price, None, "{case}: {on_kv_rpc:?}");
        assert_same_simulation(&case, &on_kv_rpc, &on_fullnode);
    }

    // Moves entry 1 to key 3, and returns whether entry 2 exists and the table's length.
    let mut builder = ProgrammableTransactionBuilder::new();
    let table = builder.obj(ObjectArg::ImmOrOwnedObject(table_ref)).unwrap();
    let (one, two, three) = (
        builder.pure(1u64).unwrap(),
        builder.pure(2u64).unwrap(),
        builder.pure(3u64).unwrap(),
    );
    let type_arguments = vec![u64_tag.clone(), u64_tag.clone()];
    let value = move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "table",
        "remove",
        type_arguments.clone(),
        vec![table, one],
    );
    move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "table",
        "add",
        type_arguments.clone(),
        vec![table, three, value],
    );
    move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "table",
        "contains",
        type_arguments.clone(),
        vec![table, two],
    );
    move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "table",
        "length",
        type_arguments,
        vec![table],
    );
    let table_kind = builder.finish();
    let table_operations = cluster.transaction(table_kind.clone()).await;
    let assert_table_outputs = |case: &str, response: &SimulateTransactionResponse| {
        assert!(succeeded(response), "{case}: {response:?}");
        let [remove, _add, contains, length] = response.command_outputs.as_slice() else {
            panic!("{case}: expected four command results: {response:?}");
        };
        assert_eq!(remove.mutated_by_ref.len(), 1, "{case}: {remove:?}");
        assert_eq!(
            return_value(contains),
            bcs::to_bytes(&true).unwrap(),
            "{case}"
        );
        assert_eq!(
            return_value(length),
            bcs::to_bytes(&2u64).unwrap(),
            "{case}"
        );
    };
    let response = cluster
        .assert_simulates_alike("table operations", &request(&table_operations))
        .await;
    assert_table_outputs("table operations", &response);

    // With the checks disabled, a transaction without a gas payment pays with a mock gas coin.
    let mut dev_inspect = request(&TransactionData::new_programmable(
        sender,
        vec![],
        table_kind,
        GAS_BUDGET,
        cluster.gas_price().await,
    ));
    dev_inspect.set_checks(TransactionChecks::Disabled);
    let response = cluster
        .assert_simulates_alike("dev inspect", &dev_inspect)
        .await;
    assert_table_outputs("dev inspect", &response);

    // Reads whether the deny list, a shared object, denies the sender SUI, and when the epoch
    // started.
    let deny_list_object = cluster
        .onchain
        .get_object_from_fullnode_store(&SUI_DENY_LIST_OBJECT_ID)
        .await
        .expect("the chain has a deny list");
    let Owner::Shared {
        initial_shared_version,
    } = *deny_list_object.owner()
    else {
        panic!("expected a shared deny list: {deny_list_object:?}");
    };
    let mut builder = ProgrammableTransactionBuilder::new();
    let deny_list = builder
        .obj(ObjectArg::SharedObject {
            id: SUI_DENY_LIST_OBJECT_ID,
            initial_shared_version,
            mutability: SharedObjectMutability::Immutable,
        })
        .unwrap();
    let address = builder.pure(sender).unwrap();
    move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "coin",
        "deny_list_v2_contains_next_epoch",
        vec![GAS::type_tag()],
        vec![deny_list, address],
    );
    move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "tx_context",
        "epoch_timestamp_ms",
        vec![],
        vec![],
    );
    let shared_input = cluster.transaction(builder.finish()).await;
    let response = cluster
        .assert_simulates_alike("a shared input", &request(&shared_input))
        .await;
    assert!(succeeded(&response), "{response:?}");
    let [denied, _epoch_timestamp_ms] = response.command_outputs.as_slice() else {
        panic!("expected two command results: {response:?}");
    };
    assert_eq!(return_value(denied), bcs::to_bytes(&false).unwrap());

    let resolved = with_gas_payment(
        unresolved_request(&shared_input),
        &[cluster.gas_coin().await],
        full_reference,
    );
    let response = cluster
        .assert_simulates_alike("a shared input to resolve", &resolved)
        .await;
    assert!(succeeded(&response), "{response:?}");
    assert_eq!(resolved_transaction(&response).kind(), shared_input.kind());

    let estimated = with_gas_payment(
        unresolved_request(&transfer),
        &[cluster.gas_coin().await],
        full_reference,
    );
    let response = cluster
        .assert_simulates_alike("budget estimation", &estimated)
        .await;
    assert!(succeeded(&response), "{response:?}");
    assert!(resolved_transaction(&response).gas_data().budget > 0);

    let resolved = with_gas_payment(
        unresolved_request(&table_operations),
        &[cluster.gas_coin().await],
        id_reference,
    );
    let response = cluster
        .assert_simulates_alike("owned inputs to resolve", &resolved)
        .await;
    assert!(succeeded(&response), "{response:?}");
    assert_eq!(
        resolved_transaction(&response).kind(),
        table_operations.kind()
    );
}

/// kv-rpc renders the JSON of an event and an object whose types a simulated publish defines, as
/// the fullnode renders them, and a clever abort in a published package.
#[tokio::test]
async fn simulates_package_transactions_as_the_fullnode_simulates_them() {
    let cluster = SimulatingCluster::new().await;
    let packages = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packages");

    // The package's `init` emits an event of a type the package defines.
    let publish = cluster
        .onchain
        .test_transaction_builder_with_gas_object(cluster.sender(), cluster.gas_coin().await)
        .await
        .publish_async(packages.join("emit_event"))
        .await
        .build();
    let response = cluster
        .assert_simulates_alike("publish with an event", &request(&publish))
        .await;
    assert!(succeeded(&response), "{response:?}");
    let events = &executed(&response).events.as_ref().unwrap().events;
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(events[0].json.is_some(), "{events:?}");

    // The package's `init` creates an object of a type the package defines, whose field has
    // another type the package defines.
    let publish = cluster
        .onchain
        .test_transaction_builder_with_gas_object(cluster.sender(), cluster.gas_coin().await)
        .await
        .publish_async(packages.join("package_resolver_test"))
        .await
        .build();
    let response = cluster
        .assert_simulates_alike("publish with an object", &request(&publish))
        .await;
    assert!(succeeded(&response), "{response:?}");
    let objects = &executed(&response).objects.as_ref().unwrap().objects;
    let simple_object = objects
        .iter()
        .find(|object| {
            object
                .object_type
                .as_deref()
                .is_some_and(|object_type| object_type.ends_with("::resolver_test::SimpleObject"))
        })
        .unwrap_or_else(|| panic!("the publish creates a SimpleObject: {objects:?}"));
    assert!(simple_object.json.is_some(), "{simple_object:?}");

    let publish = cluster
        .onchain
        .test_transaction_builder_with_gas_object(cluster.sender(), cluster.gas_coin().await)
        .await
        .publish_async(packages.join("clever_abort"))
        .await
        .build();
    let effects = cluster.execute(&publish).await;
    let [package_id] = effects.published_packages()[..] else {
        panic!("expected one published package: {effects:?}");
    };
    let abort = cluster
        .onchain
        .test_transaction_builder_with_gas_object(cluster.sender(), cluster.gas_coin().await)
        .await
        .move_call(package_id, "clever_abort", "fail", vec![])
        .build();
    let response = cluster
        .assert_simulates_alike("clever abort", &request(&abort))
        .await;
    assert!(!succeeded(&response), "{response:?}");
    let clever_error = executed(&response)
        .effects
        .as_ref()
        .and_then(|effects| effects.status.as_ref())
        .and_then(|status| status.error.as_ref())
        .and_then(|error| match &error.error_details {
            Some(ErrorDetails::Abort(move_abort)) => move_abort.clever_error.as_ref(),
            _ => None,
        });
    assert_eq!(
        clever_error.and_then(|clever_error| clever_error.constant_name.as_deref()),
        Some("ENotAllowed"),
        "{response:?}"
    );
}

/// kv-rpc simulates transactions that address balances pay for as the fullnode simulates them:
/// gas that each server draws from the sender's address balance, a coin reservation, and a gasless
/// transfer, both as built and as each server resolves it.
#[tokio::test]
async fn simulates_address_balance_payments_as_the_fullnode_simulates_them() {
    let cluster = SimulatingCluster::new().await;
    let sender = cluster.sender();
    let chain_identifier = cluster.onchain.get_chain_identifier();

    // A sender with no coins, so that each server pays for gas from the sender's address balance.
    let funded = SuiAddress::random_for_testing_only();
    cluster.fund_address_balance(funded, ADDRESS_BALANCE).await;
    let tx_data = TransactionData::new_programmable(funded, vec![], u64_max(), 0, 0);
    let (resolved, response) = cluster
        .assert_resolves_alike_but_for_the_nonce(
            "address balance gas",
            &unresolved_request(&tx_data),
        )
        .await;
    assert!(succeeded(&response), "{response:?}");
    assert!(resolved.gas_data().payment.is_empty(), "{resolved:?}");
    assert!(resolved.gas_data().price > 0, "{resolved:?}");

    // A coin reservation is an object reference that names part of the sender's address balance,
    // encoded for the chain. The transaction sends 1,000 MIST of the reservation back to the
    // address balance.
    cluster.fund_address_balance(sender, ADDRESS_BALANCE).await;
    let reservation = ParsedObjectRefWithdrawal::new(
        get_sui_accumulator_object_id(sender),
        0,
        ADDRESS_BALANCE / 2,
    )
    .encode(SequenceNumber::new(), chain_identifier);
    let tx_data = cluster
        .onchain
        .test_transaction_builder_with_gas_object(sender, cluster.gas_coin().await)
        .await
        .transfer_sui_to_address_balance(FundSource::Coin(reservation), vec![(1_000, sender)])
        .build();
    let response = cluster
        .assert_simulates_alike("coin reservation", &request(&tx_data))
        .await;
    assert!(succeeded(&response), "{response:?}");

    // The package defines coins, and the `init` of `coin_a` sends the whole supply of `COIN_A` to
    // the publisher's address balance. The package is test data of sui-e2e-tests, which
    // test-cluster's address-balance test environment also publishes. A gasless transaction may
    // only transfer allowed coin types, and a test chain allows none until a test allows one. The
    // allowlist is global to the process, and nextest runs each test in its own process.
    let coins = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../sui-e2e-tests/tests/data/coins");
    let publish = cluster
        .onchain
        .test_transaction_builder_with_gas_object(sender, cluster.gas_coin().await)
        .await
        .publish_async(coins)
        .await
        .build();
    let effects = cluster.execute(&publish).await;
    let [package_id] = effects.published_packages()[..] else {
        panic!("expected one published package: {effects:?}");
    };
    let coin_type: TypeTag = format!("{package_id}::coin_a::COIN_A").parse().unwrap();
    add_gasless_token_for_testing(coin_type.to_canonical_string(true), 0);

    let mut builder = ProgrammableTransactionBuilder::new();
    let withdrawal = builder
        .funds_withdrawal(FundsWithdrawalArg::balance_from_sender(
            1_000,
            coin_type.clone(),
        ))
        .unwrap();
    let balance = move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "balance",
        "redeem_funds",
        vec![coin_type.clone()],
        vec![withdrawal],
    );
    let recipient = builder.pure(funded).unwrap();
    move_call(
        &mut builder,
        SUI_FRAMEWORK_PACKAGE_ID,
        "balance",
        "send_funds",
        vec![coin_type],
        vec![balance, recipient],
    );
    let gasless = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(builder.finish()),
        sender,
        gas_data: GasData {
            payment: vec![],
            owner: sender,
            price: 0,
            budget: 0,
        },
        expiration: TransactionExpiration::ValidDuring {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: chain_identifier,
            nonce: 0,
        },
    });
    let response = cluster
        .assert_simulates_alike("gasless", &request(&gasless))
        .await;
    assert!(succeeded(&response), "{response:?}");

    let (resolved, response) = cluster
        .assert_resolves_alike_but_for_the_nonce(
            "gasless to resolve",
            &unresolved_request(&gasless),
        )
        .await;
    assert!(succeeded(&response), "{response:?}");
    assert_eq!(resolved.gas_data().price, 0, "{resolved:?}");
    assert_eq!(resolved.gas_data().budget, 0, "{resolved:?}");
}

/// kv-rpc refuses a request to resolve a deleted input as the fullnode refuses it. Where the
/// servers differ by design, kv-rpc refuses an input at a version that a transaction consumed,
/// which the fullnode reads until it prunes it, and refuses each request that needs gas coins
/// selected, because it has no index of the coins each address owns.
#[tokio::test]
async fn refuses_deleted_inputs_and_coin_selection() {
    let cluster = SimulatingCluster::new().await;
    let sender = cluster.sender();

    // A new coin, which the next transaction merges into the gas coin, deleting it.
    let split = cluster
        .onchain
        .test_transaction_builder_with_gas_object(sender, cluster.gas_coin().await)
        .await
        .transfer_sui(Some(1_000), sender)
        .build();
    let created = cluster.execute(&split).await.created();
    let [(deleted, _)] = created[..] else {
        panic!("expected one created coin: {created:?}");
    };

    // Simulations that read the coin while it exists, by reference and by ID, leave it in the read
    // cache. The simulations after the merge fail if kv-rpc still answers from those entries.
    let mut builder = ProgrammableTransactionBuilder::new();
    let coin = builder.obj(ObjectArg::ImmOrOwnedObject(deleted)).unwrap();
    builder.transfer_arg(sender, coin);
    let transfer_existing = cluster.transaction(builder.finish()).await;
    for (case, request) in [
        ("an input before its deletion", request(&transfer_existing)),
        (
            "an input to resolve before its deletion",
            with_gas_payment(
                unresolved_request(&transfer_existing),
                &[cluster.gas_coin().await],
                full_reference,
            ),
        ),
    ] {
        let response = cluster.assert_simulates_alike(case, &request).await;
        assert!(succeeded(&response), "{case}: {response:?}");
    }

    let mut builder = ProgrammableTransactionBuilder::new();
    let coin = builder.obj(ObjectArg::ImmOrOwnedObject(deleted)).unwrap();
    builder.command(Command::MergeCoins(Argument::GasCoin, vec![coin]));
    assert!(
        cluster.live_version_hits() > 0.0,
        "repeated simulations must reuse live versions before deletion"
    );
    let merge = cluster.transaction(builder.finish()).await;
    cluster.execute(&merge).await;

    let mut builder = ProgrammableTransactionBuilder::new();
    let coin = builder.obj(ObjectArg::ImmOrOwnedObject(deleted)).unwrap();
    builder.transfer_arg(sender, coin);
    let transfer_deleted = cluster.transaction(builder.finish()).await;
    // The merge consumed the coin's last version. A fullnode reads a consumed version until it
    // prunes it, so it simulates the transfer. kv-rpc reads an owned input only at the object's
    // version at the served checkpoint, where the coin no longer exists.
    let (on_kv_rpc, on_fullnode) = cluster.simulate_on_all(&request(&transfer_deleted)).await;
    let on_fullnode = on_fullnode.expect("the fullnode reads the consumed version");
    assert!(succeeded(&on_fullnode), "{on_fullnode:?}");
    for answer in on_kv_rpc {
        let setting = answer.setting;
        let status = answer.expect_refusal("a deleted input");
        assert_eq!(
            status.code(),
            tonic::Code::InvalidArgument,
            "kv-rpc with {setting}: {status:?}"
        );
        assert!(
            status.message().contains(&format!(
                "Could not find the referenced object {}",
                deleted.0
            )),
            "kv-rpc with {setting}: {status:?}"
        );
    }
    cluster
        .assert_refuses_alike(
            "a deleted input to resolve",
            &with_gas_payment(
                unresolved_request(&transfer_deleted),
                &[cluster.gas_coin().await],
                full_reference,
            ),
        )
        .await;

    // The sender owns coins and has no address balance.
    let tx_data = TransactionData::new_programmable(sender, vec![], u64_max(), 0, 0);
    let (on_kv_rpc, on_fullnode) = cluster.simulate_on_all(&unresolved_request(&tx_data)).await;
    let on_fullnode = on_fullnode.expect("the fullnode selects the sender's coins");
    assert!(succeeded(&on_fullnode), "{on_fullnode:?}");
    assert_cannot_select_coins("a sender with coins", on_kv_rpc);

    // `option::destroy_some` on `None` aborts. For a sender with no coins and no address balance,
    // the fullnode finds no coins to pay with and reports the abort, and kv-rpc refuses to look
    // for coins.
    let mut builder = ProgrammableTransactionBuilder::new();
    let none = builder.pure(Option::<u64>::None).unwrap();
    move_call(
        &mut builder,
        MOVE_STDLIB_PACKAGE_ID,
        "option",
        "destroy_some",
        vec![TypeTag::U64],
        vec![none],
    );
    let tx_data = TransactionData::new_programmable(
        SuiAddress::random_for_testing_only(),
        vec![],
        builder.finish(),
        0,
        0,
    );
    let (on_kv_rpc, on_fullnode) = cluster.simulate_on_all(&unresolved_request(&tx_data)).await;
    let on_fullnode = on_fullnode.expect_err("the transaction aborts");
    assert_eq!(
        on_fullnode.code(),
        tonic::Code::InvalidArgument,
        "{on_fullnode:?}"
    );
    assert_eq!(
        error_info(&on_fullnode).reason,
        ErrorReason::TransactionExecutionFailed.as_str_name(),
        "{on_fullnode:?}"
    );
    assert_cannot_select_coins("a sender without coins", on_kv_rpc);
}
