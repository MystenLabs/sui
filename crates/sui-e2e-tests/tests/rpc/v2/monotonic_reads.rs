// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A fullnode honors `x-sui-min-checkpoint`: an opted-in request is answered only once the
//! height its method reads from reaches the client's floor, and is refused as retryable otherwise.

use std::time::Duration;

use sui_macros::sim_test;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::headers::X_SUI_CHECKPOINT_HEIGHT;
use sui_rpc::headers::X_SUI_EPOCH;
use sui_rpc::headers::X_SUI_TIMESTAMP;
use sui_rpc::headers::X_SUI_TIMESTAMP_MS;
use sui_rpc::proto::sui::rpc::v2::ErrorReason;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointResponse;
use sui_rpc::proto::sui::rpc::v2::ListTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::ledger_service_client::LedgerServiceClient;
use sui_rpc_api::monotonic_read::X_SUI_MIN_CHECKPOINT;
use test_cluster::TestCluster;
use test_cluster::TestClusterBuilder;
use tokio::time::Instant;
use tonic::transport::Channel;

use crate::rpc::transfer_coin;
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

/// The contract on an indexed fullnode, with the default maximum lag of three checkpoints and a
/// wait long enough that a busy test host cannot time it out.
#[sim_test]
async fn indexed_fullnode_honors_the_floor() {
    const WAIT: Duration = Duration::from_secs(30);
    let (_cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        ..Default::default()
    })
    .await;

    // A floor the node has reached is served. Opted-in responses carry no checkpoint height,
    // epoch or timestamp: they are the live tip's, which can be above what History methods wait
    // on, so a client must not raise its floor from them.
    let response = client
        .get_checkpoint(at_floor(latest_checkpoint(), "0"))
        .await
        .unwrap();
    for header in [
        X_SUI_CHECKPOINT_HEIGHT,
        X_SUI_EPOCH,
        X_SUI_TIMESTAMP,
        X_SUI_TIMESTAMP_MS,
    ] {
        assert!(!response.metadata().contains_key(header), "{header}");
    }
    let latest = sequence_number(response.into_inner());

    // Requests without the header still carry them.
    let response = client.get_checkpoint(latest_checkpoint()).await.unwrap();
    assert!(response.metadata().contains_key(X_SUI_CHECKPOINT_HEIGHT));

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

/// A request whose floor is just above the node waits for it, is woken when the node gets there,
/// and is served at that height rather than at the one it had when the request arrived.
#[sim_test]
async fn request_waits_for_its_floor() {
    const WAIT: Duration = Duration::from_secs(60);
    let (cluster, mut client) = cluster(sui_config::RpcConfig {
        enable_indexing: Some(true),
        monotonic_read_wait_timeout_ms: Some(WAIT.as_millis() as u64),
        // Wait for the floor however far `GetCheckpoint`'s checkpoint is above the indexed one.
        monotonic_read_max_lag_checkpoints: Some(1_000),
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
    let next = latest + 1;

    // The transfer makes sure the next checkpoint comes. A waiter that is never woken would sit
    // out the whole wait before its final check admits it, so the time it took tells the two
    // apart.
    let waiting = async {
        let start = Instant::now();
        let served = client
            .get_checkpoint(at_floor(latest_checkpoint(), &next.to_string()))
            .await;
        (served, start.elapsed())
    };
    let ((served, waited), _) = tokio::join!(waiting, transfer_coin(&cluster.wallet));
    assert!(sequence_number(served.unwrap().into_inner()) >= next);
    assert!(waited < WAIT / 2, "{waited:?}");
}

/// On a halted node, a floor one above it waits out the configured wait and is refused, naming the
/// first checkpoint the node lacks. A client deadline shorter than the wait cuts the wait short,
/// and the client still gets that retryable refusal rather than `DEADLINE_EXCEEDED`.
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

    let mut request = at_floor(latest_checkpoint(), &floor.to_string());
    request.set_timeout(Duration::from_millis(500));
    let start = Instant::now();
    let status = client.get_checkpoint(request).await.unwrap_err();
    let waited = start.elapsed();
    assert_eq!(assert_floor_not_reached(&status, floor), floor);
    assert!(waited < WAIT / 2, "{waited:?}");
}

/// A fullnode without the rpc indexes still honors the floor: point reads wait on its executed
/// checkpoint, and methods that need the indexes refuse opted-in requests as not served here.
#[sim_test]
async fn fullnode_without_indexes_honors_the_floor() {
    const WAIT: Duration = Duration::from_secs(30);
    let (_cluster, mut client) = cluster(sui_config::RpcConfig {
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
    let next = latest + 1;
    let start = Instant::now();
    let served = client
        .get_checkpoint(at_floor(latest_checkpoint(), &next.to_string()))
        .await
        .unwrap();
    assert!(sequence_number(served.into_inner()) >= next);
    assert!(start.elapsed() < WAIT / 2, "{:?}", start.elapsed());

    let unreachable = latest + 1_000;
    let status = client
        .get_checkpoint(at_floor(latest_checkpoint(), &unreachable.to_string()))
        .await
        .unwrap_err();
    assert_floor_not_reached(&status, unreachable);

    let status = client
        .list_transactions(at_floor(ListTransactionsRequest::default(), "0"))
        .await
        .unwrap_err();
    let status = status.rpc_status();
    assert_eq!(status.code, tonic::Code::Unimplemented as i32, "{status:?}");
    let error_info = error_info(&status);
    assert_eq!(error_info.reason, ErrorReason::NotServedHere.as_str_name());
    assert_eq!(error_info.metadata["cause"], "no_rpc_indexes");
}
