// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `TransactionExecutionService/ExecuteTransaction` on kv-rpc, which submits to the validators of a
//! test cluster through its transaction driver, compared with the same request on the cluster's
//! fullnode.
//!
//! Two kv-rpc servers read the same BigTable emulator, one without a read cache and one with
//! `READ_CACHE`. Each test sends its requests to both, and a failure names the server's read cache
//! setting.

use std::path::PathBuf;
use std::time::Duration;

use prometheus::Registry;
use sui_indexer_alt_e2e_tests::OffchainCluster;
use sui_indexer_alt_e2e_tests::OffchainClusterConfig;
use sui_indexer_alt_framework::ingestion::ClientArgs;
use sui_indexer_alt_framework::ingestion::ingestion_client::IngestionClientArgs;
use sui_kv_rpc::KvRpcConfig;
use sui_kv_rpc::ReadCacheConfig;
use sui_rpc::client::Client;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::GetServiceInfoRequest;
use sui_rpc::proto::sui::rpc::v2::GetTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::Transaction as ProtoTransaction;
use sui_rpc::proto::sui::rpc::v2::UserSignature;
use sui_rpc::proto::sui::rpc::v2::execution_error::ErrorDetails;
use sui_types::base_types::ObjectRef;
use sui_types::crypto::AccountKeyPair;
use sui_types::crypto::get_key_pair;
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::transaction::Transaction;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction::TransactionKind;
use tempfile::TempDir;
use test_cluster::TestCluster;
use test_cluster::TestClusterBuilder;

/// How long kv-rpc's transaction driver tries to reach finality. It is shorter than the fullnode's
/// default, so that a transaction kv-rpc cannot execute fails a test sooner.
const FINALITY_TIMEOUT_MS: u64 = 30_000;

/// How long a test waits for kv-rpc to index what the fullnode has written.
const INDEXING_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the epochs last unless a test ends one. It is longer than any test, so that only
/// `trigger_reconfiguration` changes the epoch.
const EPOCH_DURATION_MS: u64 = 600_000;

/// The BigTable read cache of the second kv-rpc server. The cache can rely on `consistent_reads`
/// here, because the indexer and kv-rpc use the same single emulator process, so a read sees every
/// write that finished before it.
const READ_CACHE: ReadCacheConfig = ReadCacheConfig {
    capacity_bytes: 64 << 20,
    consistent_reads: true,
    disk: None,
};

/// Every field of an executed transaction. It names `objects.objects` rather than `objects`,
/// because the fullnode's `ExecuteTransaction` renders no objects for a bare `objects` path,
/// although its `GetTransaction` renders all of them.
const FULL_READ_MASK: &str = "digest,transaction,signatures,effects,events,checkpoint,timestamp,\
    balance_changes,objects.objects";

/// The fields `GetTransaction` renders from the indexed transaction as `ExecuteTransaction` renders
/// them from what validators return.
const SHARED_READ_MASK: &str = "digest,transaction,signatures,effects,events,balance_changes";

/// A test cluster, and two kv-rpc servers, one without and one with a read cache, over an index of
/// the checkpoints the cluster's fullnode writes, with `ExecuteTransaction` enabled. kv-rpc reads
/// objects from `objects_v2`, and nothing writes the `objects` table.
struct ExecutingCluster {
    onchain: TestCluster,
    offchain: OffchainCluster,
    /// The directory the fullnode writes checkpoints to and kv-rpc's indexer reads them from.
    _ingestion_dir: TempDir,
}

impl ExecutingCluster {
    async fn new() -> Self {
        let ingestion_dir = TempDir::new().unwrap();
        let onchain = TestClusterBuilder::new()
            .with_data_ingestion_dir(ingestion_dir.path().to_path_buf())
            .with_epoch_duration_ms(EPOCH_DURATION_MS)
            .build()
            .await;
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
                    enable_execute_transaction: Some(true),
                    enable_objects_v2: Some(true),
                    execute_transaction_finality_timeout_ms: Some(FINALITY_TIMEOUT_MS),
                    ..Default::default()
                },
                kv_rpc_with_read_cache: Some(READ_CACHE),
                ..Default::default()
            },
            &Registry::new(),
        )
        .await
        .unwrap();
        Self {
            onchain,
            offchain,
            _ingestion_dir: ingestion_dir,
        }
    }

    /// A client for each kv-rpc server, with the server's read cache setting.
    fn kv_rpcs(&self) -> [(&'static str, Client); 2] {
        let cached_url = self
            .offchain
            .kv_rpc_with_read_cache_url()
            .expect("the cluster runs a kv-rpc with a read cache");
        [
            ("read cache off", self.offchain.kv_rpc_url()),
            ("read cache on", cached_url),
        ]
        .map(|(setting, url)| (setting, Client::new(url.to_string()).unwrap()))
    }

    fn fullnode(&self) -> Client {
        Client::new(self.onchain.rpc_url()).unwrap()
    }

    /// A transaction from address 0 that sends `amount` MIST to itself, paid for with `gas`.
    async fn transfer_to_self(&self, gas: ObjectRef, amount: u64) -> TransactionData {
        let sender = self.onchain.get_address_0();
        self.onchain
            .test_transaction_builder_with_gas_object(sender, gas)
            .await
            .transfer_sui(Some(amount), sender)
            .build()
    }

    /// The signed transaction from address 0 that sends `amount` MIST to itself, paid for with
    /// `gas`.
    async fn signed_transfer_to_self(&self, gas: ObjectRef, amount: u64) -> Transaction {
        let tx_data = self.transfer_to_self(gas, amount).await;
        self.onchain.sign_transaction(&tx_data).await
    }

    /// One of address 0's coins, at its current version.
    async fn gas_coin(&self) -> ObjectRef {
        self.onchain
            .wallet
            .get_one_gas_object_owned_by_address(self.onchain.get_address_0())
            .await
            .unwrap()
            .expect("address 0 owns a coin")
    }
}

/// The rendering of the transaction `digest` under `read_mask` by the kv-rpc server that `kv_rpc`
/// connects to, once that server serves it. `setting` names the server in a failure.
async fn indexed_transaction(
    setting: &str,
    kv_rpc: &mut Client,
    digest: &TransactionDigest,
    read_mask: &str,
) -> ExecutedTransaction {
    tokio::time::timeout(INDEXING_TIMEOUT, async {
        loop {
            let mut request = GetTransactionRequest::default();
            request.digest = Some(digest.to_string());
            request.read_mask = Some(FieldMask::from_str(read_mask));
            match kv_rpc.ledger_client().get_transaction(request).await {
                Ok(response) => {
                    return response
                        .into_inner()
                        .transaction
                        .expect("GetTransaction returns the transaction");
                }
                Err(status) if status.code() == tonic::Code::NotFound => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(status) => panic!("{setting}: GetTransaction {digest}: {status:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{setting}: kv-rpc did not index {digest}"))
}

/// Waits until the kv-rpc server that `kv_rpc` connects to serves a checkpoint of `epoch`.
/// `setting` names the server in a failure.
async fn wait_for_kv_rpc_epoch(setting: &str, kv_rpc: &mut Client, epoch: u64) {
    tokio::time::timeout(INDEXING_TIMEOUT, async {
        loop {
            let served = kv_rpc
                .ledger_client()
                .get_service_info(GetServiceInfoRequest::default())
                .await
                .unwrap_or_else(|status| panic!("{setting}: GetServiceInfo: {status:?}"))
                .into_inner()
                .epoch;
            if served.is_some_and(|served| served >= epoch) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{setting}: kv-rpc did not serve epoch {epoch}"))
}

/// Executes `transaction` on the server `client` connects to, rendering `read_mask`.
async fn execute(
    client: &mut Client,
    transaction: &Transaction,
    read_mask: &str,
) -> Result<ExecutedTransaction, tonic::Status> {
    let mut request = ExecuteTransactionRequest::default();
    request.transaction = Some(ProtoTransaction::from(
        transaction.transaction_data().clone(),
    ));
    request.signatures = transaction
        .tx_signatures()
        .iter()
        .map(UserSignature::from)
        .collect();
    request.read_mask = Some(FieldMask::from_str(read_mask));
    let response = client
        .execution_client()
        .execute_transaction(request)
        .await?;
    Ok(response
        .into_inner()
        .transaction
        .expect("ExecuteTransaction returns the executed transaction"))
}

/// Whether `executed` reports that its transaction succeeded.
fn succeeded(executed: &ExecutedTransaction) -> bool {
    executed
        .effects
        .as_ref()
        .and_then(|effects| effects.status.as_ref())
        .and_then(|status| status.success)
        .unwrap_or(false)
}

/// kv-rpc executes a transaction and answers as the fullnode answers the same request, both when
/// kv-rpc submits it first and when kv-rpc submits it again. Once kv-rpc indexes the transaction,
/// `GetTransaction` renders it as `ExecuteTransaction` did, both when kv-rpc first reads it and
/// when kv-rpc reads it again.
#[tokio::test]
async fn executes_and_answers_as_the_fullnode_answers() {
    let cluster = ExecutingCluster::new().await;
    // The package's `init` emits an event, so the event's JSON renders only if kv-rpc resolves the
    // package the transaction publishes, which BigTable does not hold yet.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packages/emit_event");
    // Each server submits a transaction that no other server has submitted. The senders differ, so
    // neither transaction needs a coin at a version that the other one writes.
    let [uncached, cached] = cluster.kv_rpcs();
    for ((setting, mut kv_rpc), sender) in [
        (uncached, cluster.onchain.get_address_0()),
        (cached, cluster.onchain.get_address_1()),
    ] {
        let tx_data = cluster
            .onchain
            .test_transaction_builder_with_sender(sender)
            .await
            .publish_async(path.clone())
            .await
            .build();
        let transaction = cluster.onchain.sign_transaction(&tx_data).await;

        let executed = execute(&mut kv_rpc, &transaction, FULL_READ_MASK)
            .await
            .unwrap_or_else(|status| panic!("{setting}: {status:?}"));
        assert!(succeeded(&executed), "{setting}: {executed:?}");
        assert_eq!(executed.checkpoint, None, "{setting}");
        assert_eq!(executed.timestamp, None, "{setting}");
        let events = &executed.events.as_ref().unwrap().events;
        assert_eq!(events.len(), 1, "{setting}: {events:?}");
        assert!(events[0].json.is_some(), "{setting}: {events:?}");
        let objects = &executed.objects.as_ref().unwrap().objects;
        assert!(!objects.is_empty(), "{setting}");

        let on_fullnode = execute(&mut cluster.fullnode(), &transaction, FULL_READ_MASK)
            .await
            .unwrap();
        assert_eq!(executed, on_fullnode, "{setting}");

        let resubmitted = execute(&mut kv_rpc, &transaction, FULL_READ_MASK)
            .await
            .unwrap_or_else(|status| panic!("{setting}, resubmitted: {status:?}"));
        assert_eq!(executed, resubmitted, "{setting}, resubmitted");

        let mut shared = executed;
        shared.objects = None;
        for read in ["first read", "repeated read"] {
            let indexed =
                indexed_transaction(setting, &mut kv_rpc, transaction.digest(), SHARED_READ_MASK)
                    .await;
            assert_eq!(shared, indexed, "{setting}, {read}");
        }
    }
}

/// kv-rpc renders the clever error of a transaction that aborts in an ordinary package as the
/// fullnode renders it. kv-rpc loads the package from BigTable, because a Move call's objects do
/// not include the package it calls, so the call waits for kv-rpc to index the package.
#[tokio::test]
async fn renders_a_clever_abort_as_the_fullnode_renders_it() {
    let cluster = ExecutingCluster::new().await;
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packages/clever_abort");
    let publish = cluster
        .onchain
        .test_transaction_builder()
        .await
        .publish_async(path)
        .await
        .build();
    let published = cluster.onchain.sign_and_execute_transaction(&publish).await;
    let [package_id] = published.effects.published_packages()[..] else {
        panic!("expected one published package: {:?}", published.effects);
    };
    let tx_data = cluster
        .onchain
        .test_transaction_builder()
        .await
        .move_call(package_id, "clever_abort", "fail", vec![])
        .build();
    let transaction = cluster.onchain.sign_transaction(&tx_data).await;

    // Every request after the first resubmits the transaction, and renders the error again.
    let mut answers = Vec::new();
    for (setting, mut kv_rpc) in cluster.kv_rpcs() {
        indexed_transaction(
            setting,
            &mut kv_rpc,
            published.effects.transaction_digest(),
            "digest",
        )
        .await;
        for request in ["first request", "repeated request"] {
            let executed = execute(&mut kv_rpc, &transaction, "effects")
                .await
                .unwrap_or_else(|status| panic!("{setting}, {request}: {status:?}"));
            assert!(!succeeded(&executed), "{setting}, {request}: {executed:?}");
            let clever_error = executed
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
                "{setting}, {request}: {executed:?}"
            );
            answers.push((setting, request, executed));
        }
    }

    let on_fullnode = execute(&mut cluster.fullnode(), &transaction, "effects")
        .await
        .unwrap();
    for (setting, request, executed) in answers {
        assert_eq!(executed, on_fullnode, "{setting}, {request}");
    }
}

/// kv-rpc refuses each transaction that validators reject with the status the fullnode refuses it
/// with. Both verify signatures and run the validity checks before they submit, under the same
/// rules, so a refusal by those checks has the fullnode's message too.
#[tokio::test]
async fn refuses_a_rejected_transaction_as_the_fullnode_refuses_it() {
    let cluster = ExecutingCluster::new().await;

    // The new coin is worth less than the default gas budget of the transactions below.
    let tx_data = cluster
        .transfer_to_self(cluster.gas_coin().await, 1_000)
        .await;
    let created = cluster
        .onchain
        .sign_and_execute_transaction(&tx_data)
        .await
        .effects
        .created();
    assert_eq!(created.len(), 1, "{created:?}");
    let underfunded = cluster.signed_transfer_to_self(created[0].0, 1).await;

    // The stale transaction sends another amount, because a resubmission of the transaction that
    // spent the coin would get that transaction's effects.
    let spent = cluster.gas_coin().await;
    cluster
        .onchain
        .execute_transaction(cluster.signed_transfer_to_self(spent, 1).await)
        .await;
    let stale_input = cluster.signed_transfer_to_self(spent, 2).await;

    // Built after the transactions above execute, so that their only faults are a signature and
    // a kind that no user may send.
    let (_, other_key): (_, AccountKeyPair) = get_key_pair();
    let wrong_signer = Transaction::from_data_and_signer(
        cluster.transfer_to_self(cluster.gas_coin().await, 1).await,
        vec![&other_key],
    );
    let mut tx_data = cluster.transfer_to_self(cluster.gas_coin().await, 1).await;
    *tx_data.kind_mut() = TransactionKind::EndOfEpochTransaction(vec![]);
    let system = cluster.onchain.sign_transaction(&tx_data).await;

    // Each fault that both find before they submit names the message both refuse with.
    for (case, transaction, message) in [
        ("underfunded gas", &underfunded, None),
        ("stale input", &stale_input, None),
        (
            "wrong signer",
            &wrong_signer,
            Some("Invalid user signature"),
        ),
        (
            "system transaction",
            &system,
            Some("SenderSignedData must not contain system transaction"),
        ),
    ] {
        let mut refusals = Vec::new();
        for (setting, mut kv_rpc) in cluster.kv_rpcs() {
            for request in ["first request", "repeated request"] {
                match execute(&mut kv_rpc, transaction, "effects").await {
                    Ok(executed) => panic!("{case}, {setting}, {request}: {executed:?}"),
                    Err(status) => refusals.push((setting, request, status)),
                }
            }
        }
        let on_fullnode = execute(&mut cluster.fullnode(), transaction, "effects")
            .await
            .unwrap_err();
        for (setting, request, on_kv_rpc) in refusals {
            assert_eq!(
                on_kv_rpc.code(),
                on_fullnode.code(),
                "{case}, {setting}, {request}: kv-rpc {on_kv_rpc:?}, fullnode {on_fullnode:?}",
            );
            assert_eq!(
                on_kv_rpc.code(),
                tonic::Code::InvalidArgument,
                "{case}, {setting}, {request}: {on_kv_rpc:?}",
            );
            if let Some(message) = message {
                assert_eq!(
                    on_kv_rpc.message(),
                    on_fullnode.message(),
                    "{case}, {setting}, {request}"
                );
                assert!(
                    on_kv_rpc.message().contains(message),
                    "{case}, {setting}, {request}: {on_kv_rpc:?}"
                );
            }
        }
    }
}

/// kv-rpc executes a transaction in the next epoch once it serves that epoch. The test cluster
/// keeps its committee across epochs, so the test does not tell whether the transaction driver
/// moved to the next epoch's committee: kv-rpc's unit tests cover that.
#[tokio::test]
async fn executes_in_the_next_epoch() {
    let cluster = ExecutingCluster::new().await;
    cluster.onchain.trigger_reconfiguration().await;

    // Each server submits a transaction that no other server has submitted. The senders differ, so
    // neither transaction needs a coin at a version that the other one writes.
    let [uncached, cached] = cluster.kv_rpcs();
    for ((setting, mut kv_rpc), sender) in [
        (uncached, cluster.onchain.get_address_0()),
        (cached, cluster.onchain.get_address_1()),
    ] {
        wait_for_kv_rpc_epoch(setting, &mut kv_rpc, 1).await;
        let tx_data = cluster
            .onchain
            .test_transaction_builder_with_sender(sender)
            .await
            .transfer_sui(Some(1), sender)
            .build();
        let transaction = cluster.onchain.sign_transaction(&tx_data).await;
        let executed = execute(&mut kv_rpc, &transaction, "effects")
            .await
            .unwrap_or_else(|status| panic!("{setting}: {status:?}"));
        assert!(succeeded(&executed), "{setting}: {executed:?}");
        assert_eq!(
            executed.effects.as_ref().unwrap().epoch,
            Some(1),
            "{setting}"
        );

        let resubmitted = execute(&mut kv_rpc, &transaction, "effects")
            .await
            .unwrap_or_else(|status| panic!("{setting}, resubmitted: {status:?}"));
        let on_fullnode = execute(&mut cluster.fullnode(), &transaction, "effects")
            .await
            .unwrap();
        assert_eq!(executed, on_fullnode, "{setting}");
        assert_eq!(resubmitted, on_fullnode, "{setting}, resubmitted");
    }
}
