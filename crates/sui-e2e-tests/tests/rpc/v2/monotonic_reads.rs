// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A fullnode honors `x-sui-min-checkpoint`: an opted-in request is answered only once the
//! height its method reads from reaches the client's floor, and is refused as retryable otherwise.

use std::time::Duration;

use sui_macros::sim_test;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::headers::X_SUI_CHECKPOINT_HEIGHT;
use sui_rpc::proto::sui::rpc::v2::Checkpoint;
use sui_rpc::proto::sui::rpc::v2::ErrorReason;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointResponse;
use sui_rpc::proto::sui::rpc::v2::ListTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::ledger_service_client::LedgerServiceClient;
use sui_rpc_api::monotonic_read::X_SUI_MIN_CHECKPOINT;
use test_cluster::TestCluster;
use test_cluster::TestClusterBuilder;
use tokio::time::Instant;
use tonic::transport::Channel;

use crate::rpc::v2::RpcStatusExt;
use crate::rpc::v2::error_info;
use crate::rpc::v2::halt_chain;

async fn cluster(rpc_config: sui_config::RpcConfig) -> (TestCluster, LedgerServiceClient<Channel>) {
    let cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .with_rpc_config(rpc_config)
        .build()
        .await;
    let client = LedgerServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap();
    (cluster, client)
}

/// `message` with the floor `floor`.
fn at_floor<T>(message: T, floor: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert(X_SUI_MIN_CHECKPOINT, floor.parse().unwrap());
    request
}

fn latest_checkpoint() -> GetCheckpointRequest {
    GetCheckpointRequest::latest().with_read_mask(FieldMask::from_paths(["sequence_number"]))
}

fn sequence_number(response: GetCheckpointResponse) -> u64 {
    response.checkpoint.unwrap().sequence_number.unwrap()
}

/// Asserts `status` is the refusal of a floor this replica did not reach: `UNAVAILABLE` with an
/// `ABOVE_LATEST_AVAILABLE` ErrorInfo whose `bound` is `min_checkpoint`. Returns its
/// `firstUnavailableCheckpoint`.
fn assert_floor_not_reached(status: &tonic::Status, floor: u64) -> u64 {
    let status = status.rpc_status();
    assert_eq!(status.code, tonic::Code::Unavailable as i32, "{status:?}");
    let error_info = error_info(&status);
    assert_eq!(
        error_info.reason,
        ErrorReason::AboveLatestAvailable.as_str_name()
    );
    assert_eq!(error_info.domain, ErrorReason::DOMAIN);
    let metadata = &error_info.metadata;
    assert_eq!(metadata.len(), 3, "{metadata:?}");
    assert_eq!(metadata["bound"], "min_checkpoint");
    assert_eq!(metadata["requestedCheckpoint"], floor.to_string());
    let first_unavailable: u64 = metadata["firstUnavailableCheckpoint"].parse().unwrap();
    assert!(first_unavailable <= floor, "{metadata:?}");
    first_unavailable
}

/// How many opted-in Tip requests the fullnode has served after holding them for their floor.
fn tip_requests_served_after_wait(cluster: &TestCluster) -> u64 {
    let families = cluster
        .fullnode_handle
        .sui_node
        .with(|node| node.prometheus_metrics_for_testing());
    families
        .iter()
        .filter(|family| family.name() == "rpc_monotonic_read_outcomes")
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            let label = |name: &str| {
                metric
                    .get_label()
                    .iter()
                    .find(|label| label.name() == name)
                    .map(|label| label.value())
            };
            label("group") == Some("tip") && label("outcome") == Some("served_after_wait")
        })
        .map(|metric| metric.get_counter().value() as u64)
        .sum()
}

/// Asserts that a `GetCheckpoint` whose floor is a few checkpoints above `latest` is held, woken
/// when the node reaches the floor, and served at or above it well before `wait` runs out. A
/// waiter that is never woken would sit out the whole wait before its final check admits it.
async fn assert_woken_at_floor(
    cluster: &TestCluster,
    client: &mut LedgerServiceClient<Channel>,
    latest: u64,
    wait: Duration,
) {
    // A few checkpoints ahead, so the node cannot reach the floor before the request arrives.
    let floor = latest + 3;
    let held_before = tip_requests_served_after_wait(cluster);
    let start = Instant::now();
    let served = client
        .get_checkpoint(at_floor(latest_checkpoint(), &floor.to_string()))
        .await
        .unwrap();
    assert!(sequence_number(served.into_inner()) >= floor);
    assert!(start.elapsed() < wait / 2, "{:?}", start.elapsed());
    assert_eq!(tip_requests_served_after_wait(cluster), held_before + 1);
}

/// The contract on an indexed fullnode, with the default maximum lag of three checkpoints and a
/// wait long enough that a request refused at once is told apart from one that waited.
#[sim_test]
async fn indexed_fullnode_honors_the_floor() {
    const WAIT: Duration = Duration::from_secs(30);
    let (_cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        ..Default::default()
    })
    .await;

    // A floor the node has reached is served.
    let latest = sequence_number(
        client
            .get_checkpoint(at_floor(latest_checkpoint(), "0"))
            .await
            .unwrap()
            .into_inner(),
    );

    // GraphQL raises its floor from the checkpoint `GetCheckpoint` returns. The same replica
    // serves its List calls at that floor.
    let mut transactions = client
        .list_transactions(at_floor(
            ListTransactionsRequest::default(),
            &latest.to_string(),
        ))
        .await
        .expect("a floor from GetCheckpoint is reachable by List calls")
        .into_inner();
    assert!(transactions.message().await.unwrap().is_some());

    // A floor far above the node (more than the maximum lag) is refused at once, as retryable,
    // by Tip and History methods alike, without waiting out the configured wait.
    let unreachable = latest + 1_000;
    let start = Instant::now();
    let status = client
        .get_checkpoint(at_floor(latest_checkpoint(), &unreachable.to_string()))
        .await
        .unwrap_err();
    assert_floor_not_reached(&status, unreachable);
    let status = client
        .list_transactions(at_floor(
            ListTransactionsRequest::default(),
            &unreachable.to_string(),
        ))
        .await
        .unwrap_err();
    assert_floor_not_reached(&status, unreachable);
    assert!(start.elapsed() < WAIT / 10, "{:?}", start.elapsed());

    // A malformed floor is a client bug.
    let status = client
        .get_checkpoint(at_floor(latest_checkpoint(), "latest"))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
}

/// A request whose floor is a few checkpoints above the node waits for it, is woken when the node
/// gets there, and is served at that height rather than at the one it had when it arrived.
#[sim_test]
async fn request_waits_for_its_floor() {
    const WAIT: Duration = Duration::from_secs(30);
    let (cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        // The checkpoint `GetCheckpoint` returns can be read a moment before the heights see it.
        monotonic_read_max_lag_checkpoints: Some(10),
        ..Default::default()
    })
    .await;
    let latest = sequence_number(
        client
            .get_checkpoint(latest_checkpoint())
            .await
            .unwrap()
            .into_inner(),
    );
    assert_woken_at_floor(&cluster, &mut client, latest, WAIT).await;
}

/// On a halted node, a floor one above it waits out the configured wait and is refused, naming the
/// first checkpoint the node lacks.
#[sim_test]
async fn floor_above_a_halted_node_is_refused_after_the_wait() {
    const WAIT: Duration = Duration::from_secs(2);
    let (cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        ..Default::default()
    })
    .await;
    let halted = halt_chain(&cluster).await;
    let floor = halted + 1;

    let start = Instant::now();
    let status = client
        .get_checkpoint(at_floor(latest_checkpoint(), &floor.to_string()))
        .await
        .unwrap_err();
    let waited = start.elapsed();
    assert_eq!(assert_floor_not_reached(&status, floor), floor);
    assert!(waited >= WAIT && waited < WAIT * 2, "{waited:?}");
}

/// A fullnode without the rpc indexes still honors the floor: point reads wait on its executed
/// checkpoint, and methods that need the indexes refuse opted-in requests as not served here.
#[sim_test]
async fn fullnode_without_indexes_honors_the_floor() {
    const WAIT: Duration = Duration::from_secs(30);
    let (cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(false),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        // The checkpoint `GetCheckpoint` returns can be read a moment before the heights see it.
        monotonic_read_max_lag_checkpoints: Some(10),
        ..Default::default()
    })
    .await;

    let latest = sequence_number(
        client
            .get_checkpoint(at_floor(latest_checkpoint(), "0"))
            .await
            .unwrap()
            .into_inner(),
    );

    // The executed checkpoint is this node's only height, so its advance must wake the waiter.
    assert_woken_at_floor(&cluster, &mut client, latest, WAIT).await;

    let unreachable = latest + 1_000;
    let status = client
        .get_checkpoint(at_floor(latest_checkpoint(), &unreachable.to_string()))
        .await
        .unwrap_err();
    assert_floor_not_reached(&status, unreachable);

    // A floor the node cannot reach is refused as not served here, not as a floor not reached:
    // the wait layer refuses the method before it looks at a height.
    let status = client
        .list_transactions(at_floor(
            ListTransactionsRequest::default(),
            &unreachable.to_string(),
        ))
        .await
        .unwrap_err();
    let status = status.rpc_status();
    assert_eq!(status.code, tonic::Code::Unimplemented as i32, "{status:?}");
    let error_info = error_info(&status);
    assert_eq!(error_info.reason, ErrorReason::NotServedHere.as_str_name());
    assert_eq!(error_info.metadata["cause"], "no_rpc_indexes");
}

/// The `x-sui-checkpoint-height` of a response or refusal, if it carries one.
fn stamp(metadata: &tonic::metadata::MetadataMap) -> Option<u64> {
    metadata
        .get(X_SUI_CHECKPOINT_HEIGHT)
        .map(|height| height.to_str().unwrap().parse().unwrap())
}

fn summary_mask() -> FieldMask {
    FieldMask::from_paths(["sequence_number", "summary.epoch", "summary.timestamp"])
}

/// Asserts that `metadata` carries the epoch and timestamp of `checkpoint`, read with
/// [`summary_mask`].
fn assert_headers_of(metadata: &tonic::metadata::MetadataMap, checkpoint: &Checkpoint) {
    let summary = checkpoint.summary.as_ref().unwrap();
    let timestamp = summary.timestamp.unwrap();
    let timestamp_ms = timestamp.seconds as u64 * 1_000 + timestamp.nanos as u64 / 1_000_000;
    let header = |name: &str| metadata.get(name).unwrap().to_str().unwrap().to_owned();
    assert_eq!(header("x-sui-epoch"), summary.epoch.unwrap().to_string());
    assert_eq!(header("x-sui-timestamp-ms"), timestamp_ms.to_string());
}

/// A certified unary answer carries a checkpoint that bounds it, the committed checkpoint height
/// read after the handler: `GetCheckpoint` for the latest checkpoint returns a checkpoint at or
/// below its stamp. A listing stream is stamped with the highest checkpoint its indexes had
/// committed when it was planned: it lists every checkpoint from its floor up to its stamp and
/// none above, and ends with `LEDGER_TIP`, and a floor taken from its stamp is reachable. Each
/// stamp carries the epoch and timestamp of its checkpoint. A refusal carries no stamp.
#[sim_test]
async fn opted_in_answers_are_stamped_with_their_bound() {
    const WAIT: Duration = Duration::from_secs(30);
    let (_cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        // A listing's floor comes from a unary answer's stamp, the committed checkpoint height,
        // which can run ahead of the history indexes by more than the default lag while they catch
        // up.
        monotonic_read_max_lag_checkpoints: Some(10),
        ..Default::default()
    })
    .await;

    // Each iteration's floor is above the previous listing's stamp, so every iteration reads a
    // newer checkpoint.
    let mut floor = 0;
    let mut height = 0;
    for _ in 0..10 {
        let (metadata, response, _) = client
            .get_checkpoint(at_floor(
                GetCheckpointRequest::latest().with_read_mask(summary_mask()),
                &floor.to_string(),
            ))
            .await
            .unwrap()
            .into_parts();
        height = stamp(&metadata).expect("an answer is stamped");
        assert!(height >= floor, "stamped {height} below the floor {floor}");
        let checkpoint = response.checkpoint.unwrap();
        let served = checkpoint.sequence_number.unwrap();
        assert!(served <= height, "served {served}, stamped {height}");
        if served == height {
            assert_headers_of(&metadata, &checkpoint);
        }

        let mut request = ListTransactionsRequest::default();
        request.start_checkpoint = Some(height);
        request.read_mask = Some(FieldMask::from_paths(["checkpoint"]));
        let response = client
            .list_transactions(at_floor(request, &height.to_string()))
            .await
            .unwrap();
        let listing_height = stamp(response.metadata()).expect("a listing is stamped");
        assert!(
            listing_height >= height,
            "listing stamped {listing_height} below the floor {height}"
        );
        // The node may not have executed the checkpoint its indexes committed yet.
        let listed_checkpoint = client
            .get_checkpoint(at_floor(
                GetCheckpointRequest::by_sequence_number(listing_height)
                    .with_read_mask(summary_mask()),
                &listing_height.to_string(),
            ))
            .await
            .unwrap()
            .into_inner()
            .checkpoint
            .unwrap();
        assert_headers_of(response.metadata(), &listed_checkpoint);
        let mut stream = response.into_inner();
        let mut end_reason = None;
        let mut highest_listed = None;
        while let Some(frame) = stream.message().await.unwrap() {
            if let Some(transaction) = frame.transaction {
                highest_listed = highest_listed.max(transaction.checkpoint);
            }
            if let Some(end) = frame.end {
                end_reason = Some(end.reason());
            }
        }
        assert_eq!(end_reason, Some(QueryEndReason::LedgerTip));
        // Every checkpoint holds at least one transaction, so a listing admitted at its floor
        // lists a transaction of the floor's checkpoint or a later one, and one of its stamp.
        let highest_listed = highest_listed.expect("the listing reaches its floor");
        assert_eq!(
            highest_listed, listing_height,
            "listed up to {highest_listed}, stamped {listing_height}"
        );
        floor = listing_height + 1;
    }

    let floor = height + 1_000;
    let status = client
        .get_checkpoint(at_floor(latest_checkpoint(), &floor.to_string()))
        .await
        .unwrap_err();
    assert_floor_not_reached(&status, floor);
    assert_eq!(stamp(status.metadata()), None);
    assert_eq!(status.metadata().get("x-sui-epoch"), None);
    assert_eq!(status.metadata().get("x-sui-timestamp-ms"), None);

    // A request without the header is stamped as an opted-in answer is.
    let response = client.get_checkpoint(latest_checkpoint()).await.unwrap();
    assert!(stamp(response.metadata()).is_some());
    assert!(response.metadata().get("x-sui-epoch").is_some());
}

/// Registers a one-shot async failpoint on `fullnode` that pauses the first hit where `when()`
/// returns `true`, returning `(held, release)`.
#[cfg(msim)]
fn hold_fullnode_once(
    failpoint: &'static str,
    fullnode: sui_simulator::task::NodeId,
    when: impl Fn() -> bool + Send + Sync + 'static,
) -> (
    std::sync::Arc<tokio::sync::Notify>,
    std::sync::Arc<tokio::sync::Notify>,
) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::Notify;

    let armed = Arc::new(AtomicBool::new(true));
    let held = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (held_cb, release_cb) = (held.clone(), release.clone());
    sui_macros::register_fail_point_async(failpoint, move || {
        let hold = sui_simulator::current_simnode_id() == fullnode
            && when()
            && armed.swap(false, Ordering::SeqCst);
        let (held, release) = (held_cb.clone(), release_cb.clone());
        async move {
            if hold {
                held.notify_one();
                release.notified().await;
            }
        }
    });
    (held, release)
}

/// Committed-only `certified` reads vs live `executed` reads, and `H_commit` stamping across
/// pipeline stages:
///
/// 1. While the fullnode holds a checkpoint after stage-1 transaction execution and before
///    stage-5 commit (`checkpoint-executor-after-transactions-executed`):
///    - `certified` `GetObject("0x6")` reads committed state only (does not observe the
///      uncommitted clock version) and stamps `H_commit` (`<= executed`).
///    - `executed` `GetObject("0x6")` observes the newer uncommitted clock version and omits
///      `x-sui-checkpoint-height`.
///    - `certified` `SimulateTransaction` carries an `x-sui-checkpoint-height` stamp, while
///      `executed` `SimulateTransaction` omits it.
/// 2. While the fullnode holds the next checkpoint after stage-5 commit and before stage-8
///    `BumpHighestExecutedCheckpoint` (`checkpoint-executor-after-commit`):
///    - `certified` `GetObject("0x6")` observes the newly committed clock (`written_at > executed`)
///      and stamps `H_commit == written_at`, with or without `x-sui-min-checkpoint`.
///    - Follow-up `GetTransaction` and `ListTransactions` with floor `H_commit` wait while the
///      History indexes trail `H_commit` and succeed once released.
#[cfg(msim)]
#[sim_test]
async fn committed_read_stamp_covers_the_object_and_history_reads_follow_it() {
    use sui_rpc::proto::sui::rpc::v2::Argument;
    use sui_rpc::proto::sui::rpc::v2::Command;
    use sui_rpc::proto::sui::rpc::v2::GetObjectRequest;
    use sui_rpc::proto::sui::rpc::v2::GetTransactionRequest;
    use sui_rpc::proto::sui::rpc::v2::Input;
    use sui_rpc::proto::sui::rpc::v2::MoveCall;
    use sui_rpc::proto::sui::rpc::v2::ProgrammableTransaction;
    use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
    use sui_rpc::proto::sui::rpc::v2::Transaction;
    use sui_rpc::proto::sui::rpc::v2::TransactionKind;
    use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
    const WAIT: Duration = Duration::from_secs(30);
    let (cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        monotonic_read_max_lag_checkpoints: Some(10),
        ..Default::default()
    })
    .await;
    let mut exec_client = TransactionExecutionServiceClient::connect(cluster.rpc_url().to_owned())
        .await
        .unwrap();

    let fullnode = cluster
        .fullnode_handle
        .sui_node
        .with(|node| node.get_sim_node_id());

    // Part 1: Hold a checkpoint after stage-1 execution (dirty written, uncommitted).
    let (held_exec, release_exec) = hold_fullnode_once(
        "checkpoint-executor-after-transactions-executed",
        fullnode,
        || true,
    );
    tokio::time::timeout(WAIT, held_exec.notified())
        .await
        .expect("the fullnode holds a checkpoint after stage-1 execution");

    let clock_req = || {
        GetObjectRequest::new(&"0x6".parse().unwrap())
            .with_read_mask(FieldMask::from_paths(["version", "previous_transaction"]))
    };
    let certified_clock = client.get_object(at_floor(clock_req(), "0")).await.unwrap();
    let certified_stamp = stamp(certified_clock.metadata()).expect("certified GetObject stamped");
    let certified_obj = certified_clock.into_inner().object.unwrap();

    let mut executed_req = at_floor(clock_req(), "0");
    executed_req.metadata_mut().insert(
        sui_rpc_api::X_SUI_FINALITY_LEVEL,
        "executed".parse().unwrap(),
    );
    let executed_clock = client.get_object(executed_req).await.unwrap();
    assert_eq!(
        stamp(executed_clock.metadata()),
        None,
        "executed GetObject carries no checkpoint-height stamp"
    );
    assert!(executed_clock.metadata().get("x-sui-epoch").is_none());
    assert!(
        executed_clock
            .metadata()
            .get("x-sui-timestamp-ms")
            .is_none()
    );
    assert!(executed_clock.metadata().get("x-sui-timestamp").is_none());
    let executed_obj = executed_clock.into_inner().object.unwrap();
    assert!(
        executed_obj.version() > certified_obj.version(),
        "executed read sees uncommitted clock ({}) ahead of certified committed clock ({}, \
         stamp {certified_stamp})",
        executed_obj.version(),
        certified_obj.version(),
    );

    // `SimulateTransaction`: `certified` reads the committed clock and stamps `H_commit`, while
    // `executed` reads the dirty uncommitted clock and omits the stamp.
    let (sender, _) = cluster.wallet.get_one_account().await.unwrap();
    let build_sim = || {
        let mut tx = Transaction::default();
        tx.kind = Some(TransactionKind::from({
            let mut ptb = ProgrammableTransaction::default();
            ptb.inputs = vec![{
                let mut input = Input::default();
                input.object_id = Some("0x6".to_owned());
                input
            }];
            ptb.commands = vec![Command::from({
                let mut call = MoveCall::default();
                call.package = Some("0x2".to_owned());
                call.module = Some("clock".to_owned());
                call.function = Some("timestamp_ms".to_owned());
                call.arguments = vec![Argument::new_input(0)];
                call
            })];
            ptb
        }));
        tx.sender = Some(sender.to_string());
        SimulateTransactionRequest::new(tx)
            .with_do_gas_selection(true)
            .with_read_mask(FieldMask::from_paths([
                "transaction.effects.unchanged_consensus_objects",
            ]))
    };
    let sim_clock_version =
        |response: sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse| {
            let clock_id: sui_sdk_types::Address = "0x6".parse().unwrap();
            response
                .transaction
                .unwrap()
                .effects
                .unwrap()
                .unchanged_consensus_objects
                .into_iter()
                .find(|obj| {
                    obj.object_id().parse::<sui_sdk_types::Address>().ok() == Some(clock_id)
                })
                .expect("simulation effects record 0x6 in unchanged_consensus_objects")
                .version()
        };
    let certified_sim = exec_client
        .simulate_transaction(at_floor(build_sim(), "0"))
        .await
        .unwrap();
    assert!(stamp(certified_sim.metadata()).is_some());
    assert_eq!(
        sim_clock_version(certified_sim.into_inner()),
        certified_obj.version(),
        "certified SimulateTransaction must read the committed clock version"
    );
    let mut executed_sim_req = at_floor(build_sim(), "0");
    executed_sim_req.metadata_mut().insert(
        sui_rpc_api::X_SUI_FINALITY_LEVEL,
        "executed".parse().unwrap(),
    );
    let executed_sim = exec_client
        .simulate_transaction(executed_sim_req)
        .await
        .unwrap();
    assert_eq!(stamp(executed_sim.metadata()), None);
    let executed_sim_clock = sim_clock_version(executed_sim.into_inner());
    assert!(
        executed_sim_clock >= executed_obj.version()
            && executed_sim_clock > certified_obj.version(),
        "executed SimulateTransaction must read the uncommitted dirty clock version \
         (got {executed_sim_clock}, executed_obj={}, certified_obj={})",
        executed_obj.version(),
        certified_obj.version(),
    );
    // Part 2: Hold after stage-5 commit (H_commit > executed), then release part 1.
    let (held_commit, release_commit) =
        hold_fullnode_once("checkpoint-executor-after-commit", fullnode, || true);
    release_exec.notify_one();
    tokio::time::timeout(WAIT, held_commit.notified())
        .await
        .expect("the fullnode holds a checkpoint after stage-5 commit");

    // Read before the executed checkpoint, which can only rise while the node holds.
    let unopted_height = stamp(
        client
            .get_object(GetObjectRequest::new(&"0x6".parse().unwrap()))
            .await
            .unwrap()
            .metadata(),
    )
    .expect("a request without the header carries the checkpoint headers");
    let executed = sequence_number(
        client
            .get_checkpoint(at_floor(latest_checkpoint(), "0"))
            .await
            .unwrap()
            .into_inner(),
    );
    // The consensus commit prologue of every checkpoint writes the clock; at stage 5 it is
    // committed and visible to `certified` reads while `executed` still lags by 1.
    let response = client.get_object(at_floor(clock_req(), "0")).await.unwrap();
    let height = stamp(response.metadata()).expect("an answer is stamped");
    let previous_transaction = response
        .into_inner()
        .object
        .unwrap()
        .previous_transaction
        .unwrap();

    // Sent while the History indexes trail `H_commit`, so both requests wait for them.
    let transaction = tokio::spawn({
        let mut client = client.clone();
        let floor = height.to_string();
        async move {
            client
                .get_transaction(at_floor(
                    GetTransactionRequest::new(&previous_transaction.parse().unwrap())
                        .with_read_mask(FieldMask::from_paths(["checkpoint"])),
                    &floor,
                ))
                .await
        }
    });
    let listing = tokio::spawn({
        let mut client = client.clone();
        let floor = height.to_string();
        async move {
            client
                .list_transactions(at_floor(ListTransactionsRequest::default(), &floor))
                .await
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !transaction.is_finished() && !listing.is_finished(),
        "requests at H_commit wait while the History indexes trail it: executed {executed}, \
         stamped {height}"
    );
    release_commit.notify_one();

    let written_at = transaction
        .await
        .unwrap()
        .unwrap()
        .into_inner()
        .transaction
        .unwrap()
        .checkpoint
        .unwrap();
    assert!(
        executed < written_at && written_at <= unopted_height && unopted_height <= height,
        "executed {executed}, written at {written_at}, without the header {unopted_height}, \
         stamped {height}"
    );
    listing
        .await
        .unwrap()
        .expect("a History read at a floor raised by a committed read waits instead of refusing");
}

/// The change-epoch transaction in an epoch's last checkpoint X commits `0x5` in the next epoch.
/// While the fullnode holds epoch 1's first checkpoint before stage-5 commit (so `H_commit == X`),
/// a `GetEpoch` answer reporting epoch 1 is stamped X + 1 in epoch 1 with X's timestamp, with or
/// without `x-sui-min-checkpoint`, a checkpoint read keeps X in epoch 0, and a follow-up explicit
/// `GetEpoch(1)` at floor X + 1 waits instead of returning `NOT_FOUND`.
#[cfg(msim)]
#[sim_test]
async fn epoch_answer_at_an_epochs_last_checkpoint_is_stamped_with_the_next() {
    use sui_rpc::proto::sui::rpc::v2::GetEpochRequest;
    const WAIT: Duration = Duration::from_secs(30);
    let (cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        ..Default::default()
    })
    .await;

    // Holds the fullnode's first checkpoint of epoch 1 after stage-1 execution and before stage-5
    // commit, so `H_commit` remains at X (the last checkpoint of epoch 0).
    let (fullnode, state) = cluster
        .fullnode_handle
        .sui_node
        .with(|node| (node.get_sim_node_id(), node.state()));
    let (held, release) = hold_fullnode_once(
        "checkpoint-executor-after-transactions-executed",
        fullnode,
        move || state.epoch_store_for_testing().epoch() == 1,
    );
    cluster.trigger_reconfiguration().await;
    tokio::time::timeout(WAIT, held.notified())
        .await
        .expect("the fullnode holds the first checkpoint of epoch 1");

    let response = client
        .get_checkpoint(at_floor(latest_checkpoint(), "0"))
        .await
        .unwrap();
    let last = stamp(response.metadata()).expect("an answer is stamped");
    let last_timestamp_ms = response
        .metadata()
        .get("x-sui-timestamp-ms")
        .unwrap()
        .clone();
    assert_eq!(response.metadata().get("x-sui-epoch").unwrap(), "0");
    assert_eq!(sequence_number(response.into_inner()), last);

    let request = || GetEpochRequest::latest().with_read_mask(FieldMask::from_paths(["epoch"]));
    let response = client.get_epoch(at_floor(request(), "0")).await.unwrap();
    assert_eq!(stamp(response.metadata()), Some(last + 1));
    assert_eq!(response.metadata().get("x-sui-epoch").unwrap(), "1");
    assert_eq!(
        response.metadata().get("x-sui-timestamp-ms").unwrap(),
        last_timestamp_ms
    );
    assert_eq!(response.into_inner().epoch.unwrap().epoch, Some(1));

    // A request without the header is stamped the same way.
    let response = client.get_epoch(request()).await.unwrap();
    assert_eq!(stamp(response.metadata()), Some(last + 1));
    assert_eq!(response.metadata().get("x-sui-epoch").unwrap(), "1");

    // An explicit `GetEpoch(1)` at floor `last + 1` waits until epoch 1 starts instead of
    // returning `NOT_FOUND`.
    let explicit = tokio::spawn({
        let mut client = client.clone();
        let floor = (last + 1).to_string();
        async move {
            let mut req = GetEpochRequest::new(1);
            req.read_mask = Some(FieldMask::from_paths(["epoch"]));
            client.get_epoch(at_floor(req, &floor)).await
        }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        !explicit.is_finished(),
        "explicit GetEpoch(1) waits at floor {}",
        last + 1
    );
    release.notify_one();
    let explicit = explicit
        .await
        .unwrap()
        .expect("explicit GetEpoch(1) served");
    assert_eq!(explicit.into_inner().epoch.unwrap().epoch, Some(1));
}

/// Concurrent `certified` and `executed` reads (`GetObject`, `GetEpoch`) across reconfiguration
/// must stay panic-free and cache-coherent: `certified` answers carry stamps and `executed`
/// answers omit stamps.
#[cfg(msim)]
#[sim_test]
async fn concurrent_certified_and_executed_reads_across_reconfiguration() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use sui_rpc::proto::sui::rpc::v2::GetEpochRequest;
    use sui_rpc::proto::sui::rpc::v2::GetObjectRequest;

    let (cluster, client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        ..Default::default()
    })
    .await;

    let stop = Arc::new(AtomicBool::new(false));
    let certified_task = tokio::spawn({
        let mut client = client.clone();
        let stop = stop.clone();
        async move {
            let mut count = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let obj = client
                    .get_object(at_floor(
                        GetObjectRequest::new(&"0x5".parse().unwrap())
                            .with_read_mask(FieldMask::from_paths(["version"])),
                        "0",
                    ))
                    .await
                    .unwrap();
                assert!(stamp(obj.metadata()).is_some());
                let epoch = client
                    .get_epoch(at_floor(
                        GetEpochRequest::latest().with_read_mask(FieldMask::from_paths(["epoch"])),
                        "0",
                    ))
                    .await
                    .unwrap();
                assert!(stamp(epoch.metadata()).is_some());
                count += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            count
        }
    });
    let executed_task = tokio::spawn({
        let mut client = client.clone();
        let stop = stop.clone();
        async move {
            let mut count = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let mut req = at_floor(
                    GetObjectRequest::new(&"0x6".parse().unwrap())
                        .with_read_mask(FieldMask::from_paths(["version"])),
                    "0",
                );
                req.metadata_mut().insert(
                    sui_rpc_api::X_SUI_FINALITY_LEVEL,
                    "executed".parse().unwrap(),
                );
                let obj = client.get_object(req).await.unwrap();
                assert_eq!(stamp(obj.metadata()), None);
                count += 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            count
        }
    });

    cluster.trigger_reconfiguration().await;
    cluster.trigger_reconfiguration().await;
    stop.store(true, Ordering::Relaxed);
    assert!(certified_task.await.unwrap() > 0);
    assert!(executed_task.await.unwrap() > 0);
}
