// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::ops::Bound::Included;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use prometheus::Registry;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use tokio::sync::Barrier;
use tokio::time::timeout;
use tonic::Code;
use tonic::Status;

use super::BigTableClient;
use super::Cache;
use super::KvMetrics;
use super::Partition;
use super::Policy;
use super::Projection;
use super::ReadRowsRequest;
use super::Rows;
use super::TimestampedRow;
use crate::CHECKPOINTS_PIPELINE;
use crate::bigtable::client::ReadRowsRetryConfig;
use crate::bigtable::mock_server::MockBigtableServer;
use crate::bigtable::mock_server::ReadRowsFault;
use crate::bigtable::mock_server::ReadRowsGate;
use crate::bigtable::mock_server::ReadRowsInterruption;
use crate::tables::checkpoints;

const TABLE: &str = "points";
const WAIT: Duration = Duration::from_secs(5);
const CAPACITY: usize = 64 * 1024;

fn key(n: u8) -> Bytes {
    Bytes::copy_from_slice(&[n])
}

fn row(n: u8) -> TimestampedRow {
    (
        key(n),
        vec![(Bytes::from_static(b"v"), key(n))],
        i64::from(n) * 1000,
    )
}

fn rows(keys: &[u8]) -> Vec<TimestampedRow> {
    keys.iter().copied().map(row).collect()
}

struct Fixture {
    partition: Partition,
    mock: MockBigtableServer,
    client: BigTableClient,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new() -> Self {
        let mock = MockBigtableServer::new();
        for n in 1..=9 {
            mock.insert_row_at(TABLE, key(n), [("v", key(n))], i64::from(n) * 1000)
                .await;
        }
        let (addr, server) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".into(), "test", false)
                .await
                .unwrap()
                .with_read_cache(256 << 20);
        client.metrics = Some(KvMetrics::new(&Registry::new()));
        Self {
            mock,
            client,
            server,
            partition: Partition::Key,
        }
    }

    fn cache(&self) -> &Arc<Cache> {
        self.client.cache.as_ref().unwrap()
    }

    fn request(&self, keys: &[u8]) -> ReadRowsRequest {
        self.client
            .build_multi_get_request(TABLE, keys.iter().map(|&n| vec![n]).collect(), None)
    }

    fn open(&self, keys: &[u8]) -> Rows {
        let mut policy = Policy::immutable(Projection::All);
        policy.partition = self.partition.clone();
        self.cache()
            .read(&self.client, TABLE, self.request(keys), policy)
    }

    fn shard(&self, n: u8) -> usize {
        let mut policy = Policy::immutable(Projection::All);
        policy.partition = self.partition.clone();
        self.cache().shard_index(
            &super::Scope {
                table: TABLE.into(),
                retry: self.client.read_rows_retry,
                policy,
                stats: Default::default(),
            },
            &key(n),
        )
    }

    // Pick populated keys in strictly increasing order on distinct shards.
    fn distinct(&self) -> [u8; 3] {
        let mut seen = std::collections::HashSet::new();
        let mut keys = (1..=9).filter(|&n| seen.insert(self.shard(n)));
        std::array::from_fn(|_| keys.next().unwrap())
    }

    async fn block(&self, n: u8) -> std::sync::mpsc::Sender<()> {
        let cache = self.cache().clone();
        let index = self.shard(n);
        let (held, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        tokio::task::spawn_blocking(move || {
            let _lock = cache.shards[index].lock();
            held.send(()).unwrap();
            let _ = wait.recv_timeout(WAIT * 2);
        });
        ready.await.unwrap();
        release
    }

    async fn pending(&self, n: u8, subscribers: usize) {
        timeout(WAIT, async {
            loop {
                if self.cache().shards[self.shard(n)]
                    .lock()
                    .points
                    .get(TABLE)
                    .and_then(|keys| keys.get(&key(n)))
                    .is_some_and(|slots| slots.iter().any(|s| s.slot.strong_count() == subscribers))
                {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    async fn batch(&self, keys: &[u8]) -> Result<Vec<TimestampedRow>> {
        self.open(keys).try_collect().await
    }

    async fn uncached(&self, keys: &[u8]) -> Result<Vec<TimestampedRow>> {
        self.client
            .clone()
            .timestamped_read_rows_stream(self.request(keys), TABLE)
            .await?
            .try_collect()
            .await
    }

    async fn assert_requests(&self, batches: &[&[u8]]) {
        let expected: Vec<_> = batches.iter().map(|keys| self.request(keys)).collect();
        assert_eq!(self.mock.read_rows_requests().await, expected);
    }
}

/// Drive the subscriber only until Bigtable stops at the requested boundary.
async fn arrive<F: Future>(gate: &ReadRowsGate, future: Pin<&mut F>) {
    tokio::select! {
        _ = gate.wait_for_arrival() => (),
        _ = future => panic!("subscriber finished before Bigtable released its response"),
    }
}

async fn next(stream: &mut Rows) -> TimestampedRow {
    timeout(WAIT, stream.try_next())
        .await
        .expect("waiting for an unrelated key")
        .unwrap()
        .unwrap()
}

fn status(err: anyhow::Error) -> Status {
    err.downcast().unwrap()
}

async fn terminal_error(mut stream: Rows) -> Status {
    let error = timeout(WAIT, stream.try_next())
        .await
        .expect("the failed key waited for unrelated work")
        .unwrap_err();
    assert!(timeout(WAIT, stream.next()).await.unwrap().is_none());
    status(error)
}

#[tokio::test]
async fn range_scan_metrics_count_open_and_body_failures_once() {
    let mut f = Fixture::new().await;
    let table = checkpoints::NAME;
    let first = Bytes::from(checkpoints::encode_key(1));
    f.mock
        .insert_row(table, first.clone(), [("v", key(1))])
        .await;
    let metrics = f.client.metrics.clone().unwrap();
    let labels = [f.client.client_name.as_str(), table];
    let errors = metrics.kv_scan_error.with_label_values(&labels);
    let successes = metrics.kv_scan_success.with_label_values(&labels);
    let attempts = metrics
        .cache_events
        .with_label_values(&[table, "scan", "mutable", "physical"]);
    for (after_rows, expected) in [(None, 1), (Some(1), 2)] {
        let gate = f.mock.pause_next_read_rows(after_rows).await;
        let mut scan = Box::pin(f.client.range_scan(
            table,
            Included(first.clone()),
            Included(Bytes::from(checkpoints::encode_key(3))),
            3,
            false,
            None,
            Some(3),
        ));
        arrive(&gate, scan.as_mut()).await;
        gate.fail(Status::permission_denied("denied"));
        assert_eq!(
            status(scan.await.unwrap_err()).code(),
            Code::PermissionDenied
        );
        assert_eq!(attempts.get(), expected);
        assert_eq!(errors.get(), expected);
        assert_eq!(successes.get(), 0);
    }
}

#[tokio::test]
async fn point_batches_split_only_at_the_encoded_byte_limit() {
    use prost::Message;

    for (count, expected_calls) in [(8_000u32, 1), (8_300, 2)] {
        let f = Fixture::new().await;
        let keys = (0..count)
            .map(|n| {
                let mut key = vec![0; 61];
                key[..4].copy_from_slice(&n.to_be_bytes());
                key
            })
            .collect();
        let request = f.client.build_multi_get_request(TABLE, keys, None);
        let rows = f.cache().read(
            &f.client,
            TABLE,
            request.clone(),
            Policy::immutable(Projection::All),
        );
        assert!(rows.try_collect::<Vec<_>>().await.unwrap().is_empty());
        let calls = f.mock.read_rows_requests().await;
        assert_eq!(calls.len(), expected_calls);
        assert!(calls.iter().all(|call| call.encoded_len() <= 512 * 1024));
        assert!(
            calls
                .into_iter()
                .flat_map(|call| call.rows.unwrap().row_keys)
                .eq(request.rows.unwrap().row_keys)
        );
    }
}

#[tokio::test]
async fn shutting_down_the_openers_runtime_fails_the_shared_read_without_panicking() {
    let f = Arc::new(Fixture::new().await);
    let gate = f.mock.pause_next_read_rows(None).await;
    let other = f.clone();
    let (send, receive) = tokio::sync::oneshot::channel();
    let opener = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let rows = other.open(&[1]);
            receive.await.unwrap();
            rows
        })
    });
    gate.wait_for_arrival().await;
    let peer = f.open(&[1]);
    send.send(()).unwrap();
    let first = opener.await.unwrap();
    for reader in [peer, first] {
        assert_eq!(terminal_error(reader).await.code(), Code::Cancelled);
    }
    assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
    f.assert_requests(&[&[1], &[1]]).await;
}

#[tokio::test]
async fn large_key_batches_split_only_at_the_wire_limit() {
    let f = Fixture::new().await;
    let request = f.client.build_multi_get_request(
        TABLE,
        (0..=10_001u32).map(|n| n.to_be_bytes().to_vec()).collect(),
        None,
    );
    let gate = f.mock.pause_next_read_rows(None).await;
    let rows = f.cache().read(
        &f.client,
        TABLE,
        request,
        Policy::immutable(Projection::All),
    );
    gate.wait_for_arrival().await;
    let physical = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_events
        .with_label_values(&[TABLE, "batch", "sealed", "physical"]);
    assert_eq!(physical.get(), 1);

    // A point subscriber can drive the second wire while the first is held.
    let request =
        f.client
            .build_multi_get_request(TABLE, vec![10_000u32.to_be_bytes().to_vec()], None);
    let mut narrow = f.cache().read(
        &f.client,
        TABLE,
        request,
        Policy::immutable(Projection::All),
    );
    assert!(
        timeout(WAIT, narrow.try_next())
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert_eq!(physical.get(), 2);
    gate.release();
    assert!(rows.try_collect::<Vec<_>>().await.unwrap().is_empty());
    assert_eq!(physical.get(), 2);
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].rows.as_ref().unwrap().row_keys.len(), 10_000);
    assert_eq!(
        requests[1].rows.as_ref().unwrap().row_keys,
        [10_000u32, 10_001].map(|n| Bytes::copy_from_slice(&n.to_be_bytes()))
    );
}

#[tokio::test]
async fn point_and_range_reads_apply_latest_cell_limit_after_the_selector() {
    use crate::bigtable::client::{Chain, Filter, RowFilter};

    let mut f = Fixture::new().await;
    let latest = RowFilter {
        filter: Some(Filter::CellsPerColumnLimitFilter(1)),
    };
    let selector = BigTableClient::column_filter(&["v"]);
    let selected = RowFilter {
        filter: Some(Filter::Chain(Chain {
            filters: vec![selector.clone(), latest.clone()],
        })),
    };
    for filter in [None, Some(selector)] {
        f.client
            .multi_get(TABLE, vec![vec![1]], filter.clone())
            .await
            .unwrap();
        f.client
            .range_scan(
                TABLE,
                Included(key(1)),
                Included(key(3)),
                3,
                false,
                filter,
                None,
            )
            .await
            .unwrap();
    }
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(
        requests
            .iter()
            .map(|r| r.filter.as_ref())
            .collect::<Vec<_>>(),
        [
            Some(&latest),
            Some(&latest),
            Some(&selected),
            Some(&selected)
        ]
    );
}

#[tokio::test]
async fn physical_metrics_include_resumed_requests_and_routing_fields() {
    let mut f = Fixture::new().await;
    let registry = Registry::new();
    f.client.client_name = "reader".into();
    f.client.metrics = Some(KvMetrics::for_client(&registry, &f.client.client_name));
    f.client.app_profile_id = Some("test-profile".into());
    f.client = f.client.clone().with_read_rows_retry(ReadRowsRetryConfig {
        max_attempts: 2,
        gap_timeout: WAIT,
    });
    f.mock
        .interrupt_next_read_rows(ReadRowsInterruption {
            after_rows: 1,
            fault: ReadRowsFault::Fail(Status::unavailable("retry")),
        })
        .await;
    assert_eq!(f.batch(&[1, 2, 3]).await.unwrap(), rows(&[1, 2, 3]));
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 2);
    let metrics = f.client.metrics.as_ref().unwrap();
    let starts = metrics
        .kv_bt_read_rows_started_total
        .with_label_values(&[&f.client.client_name, TABLE]);
    let retries = metrics.kv_bt_read_rows_retries_total.with_label_values(&[
        &f.client.client_name,
        TABLE,
        "other",
    ]);
    let physical = || {
        let attempts = metrics
            .cache_events
            .with_label_values(&[TABLE, "batch", "sealed", "physical"]);
        let [request, response] = ["request", "response"].map(|direction| {
            metrics
                .cache_wire_bytes
                .with_label_values(&[TABLE, "batch", "sealed", direction])
                .get()
        });
        [attempts.get(), request, response]
    };
    // The first attempt also sent an uncommitted chunk of row 2.
    let expected = [
        2,
        requests
            .iter()
            .map(|r| prost::Message::encoded_len(r) as u64)
            .sum(),
        f.mock.read_rows_bytes().await as u64,
    ];
    assert_eq!(physical(), expected);
    assert_eq!((starts.get(), retries.get()), (1, 1));
    let families = registry.gather();
    for name in [
        "kv_bt_cache_events_total",
        "kv_bt_cache_bytes",
        "kv_bt_cache_wire_bytes_total",
        "kv_bt_cache_logical_read_seconds",
    ] {
        let family = families.iter().find(|f| f.name() == name).unwrap();
        for metric in family.get_metric() {
            assert!(
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.name() == "client" && label.value() == "reader"),
                "{name}"
            );
        }
    }

    assert_eq!(f.uncached(&[1, 2, 3]).await.unwrap(), rows(&[1, 2, 3]));
    assert_eq!((starts.get(), retries.get()), (2, 1));
    assert_eq!(physical(), expected);
}

#[tokio::test]
async fn cached_only_scans_do_not_take_read_capacity_from_misses() {
    let mut f = Fixture::new().await;
    f.partition = Partition::Table;
    f.client.cache = Some(Arc::new(Cache::with_limits(CAPACITY, 1, 16, 0)));
    assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
    let request =
        f.client
            .range_scan_request(TABLE, Included(key(1)), Included(key(1)), 1, false, None);
    let cached = f.cache().read(
        &f.client,
        TABLE,
        request,
        Policy::immutable(Projection::All),
    );
    let paused = f.open(&[2]);
    assert_eq!(f.batch(&[2]).await.unwrap(), rows(&[2]));
    assert_eq!(paused.try_collect::<Vec<_>>().await.unwrap(), rows(&[2]));
    assert_eq!(cached.try_collect::<Vec<_>>().await.unwrap(), rows(&[1]));
    f.assert_requests(&[&[1], &[2]]).await;
}

#[tokio::test]
async fn overlapping_batches_fetch_unpublished_tail_keys_independently() {
    let f = Fixture::new().await;
    let gate = f.mock.pause_next_read_rows(None).await;
    let a = f.open(&[1, 2, 3, 4, 5]);
    gate.wait_for_arrival().await;
    assert_eq!(
        timeout(WAIT, f.batch(&[3, 4, 5, 6, 7]))
            .await
            .unwrap()
            .unwrap(),
        rows(&[3, 4, 5, 6, 7])
    );
    gate.release();
    assert_eq!(
        a.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4, 5])
    );
    f.assert_requests(&[&[1, 2, 3, 4, 5], &[3, 4, 5, 6, 7]])
        .await;
    assert_eq!(f.cache().registrations(), (0, 0));
}

#[tokio::test]
async fn overlapping_batches_reuse_published_rows_without_joining_the_remaining_tail() {
    let f = Fixture::new().await;
    let gate = f.mock.pause_next_read_rows(Some(3)).await;
    let mut a = f.open(&[1, 2, 3, 4, 5]);
    for n in 1..=3 {
        assert_eq!(next(&mut a).await, row(n));
    }
    gate.wait_for_arrival().await;
    let suffix = f.mock.pause_next_read_rows(None).await;
    let mut b = f.open(&[3, 4, 5, 6, 7]);
    suffix.wait_for_arrival().await;
    assert_eq!(next(&mut b).await, row(3));
    assert!(futures::poll!(b.next()).is_pending());
    suffix.release();
    for n in 4..=7 {
        assert_eq!(next(&mut b).await, row(n));
    }
    assert!(b.next().await.is_none());
    gate.release();
    assert_eq!(a.try_collect::<Vec<_>>().await.unwrap(), rows(&[4, 5]));
    f.assert_requests(&[&[1, 2, 3, 4, 5], &[4, 5, 6, 7]]).await;
}

#[tokio::test]
async fn a_resident_hit_and_a_join_leave_only_the_first_wire_miss_independently_joinable() {
    let f = Fixture::new().await;
    assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
    let prefix = f.mock.pause_next_read_rows(None).await;
    let pending = f.open(&[2]);
    prefix.wait_for_arrival().await;
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let batch = f.open(&[1, 2, 3, 4]);
    gate.wait_for_arrival().await;

    // The same physical misses do not make these logical batches identical.
    assert_eq!(
        timeout(WAIT, f.batch(&[3, 4])).await.unwrap().unwrap(),
        rows(&[3, 4])
    );
    f.assert_requests(&[&[1], &[2], &[3, 4], &[4]]).await;
    prefix.release();
    gate.release();
    assert_eq!(pending.try_collect::<Vec<_>>().await.unwrap(), rows(&[2]));
    assert_eq!(
        batch.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4])
    );
}

#[tokio::test]
async fn a_volatile_leader_does_not_make_the_next_key_independently_joinable() {
    let f = Fixture::new().await;
    let mut policy = Policy::immutable(Projection::All);
    policy.partition = f.partition.clone();
    let mut leader = policy.facts.clone();
    leader.gap = super::Stamp::Volatile;
    policy.overrides.insert(key(1), leader);

    let gate = f.mock.pause_next_read_rows(None).await;
    let batch = f.cache().read(&f.client, TABLE, f.request(&[1, 2]), policy);
    gate.wait_for_arrival().await;
    assert_eq!(
        timeout(WAIT, f.batch(&[2])).await.unwrap().unwrap(),
        rows(&[2])
    );
    gate.release();
    assert_eq!(batch.try_collect::<Vec<_>>().await.unwrap(), rows(&[1, 2]));
    f.assert_requests(&[&[1, 2], &[2]]).await;
}

#[tokio::test]
async fn a_reordered_duplicate_can_drive_a_body_step_left_pending_by_an_idle_reader() {
    let f = Fixture::new().await;
    let start = f.mock.pause_next_read_rows(Some(1)).await;
    f.mock
        .interrupt_next_read_rows(ReadRowsInterruption {
            after_rows: 3,
            fault: ReadRowsFault::Stall,
        })
        .await;
    let mut a = f.open(&[1, 2, 3, 4, 5]);
    assert_eq!(next(&mut a).await, row(1));
    start.wait_for_arrival().await;
    let mut pending = Box::pin(a.try_next());
    assert!(futures::poll!(pending.as_mut()).is_pending());
    let mut b = f.open(&[5, 1, 2, 4, 3, 2]);
    assert_eq!(next(&mut b).await, row(1));
    start.release();
    assert_eq!(next(&mut b).await, row(2));
    assert_eq!(next(&mut b).await, row(3));
    assert!(futures::poll!(b.next()).is_pending());
    drop(b);
    for shard in &f.cache().shards {
        shard.lock().resident.clear();
    }
    assert_eq!(pending.await.unwrap(), Some(row(2)));
    assert_eq!(next(&mut a).await, row(3));
    drop(a);
    assert_eq!(f.cache().registrations(), (0, 0));
    f.assert_requests(&[&[1, 2, 3, 4, 5]]).await;
    let metrics = f.client.metrics.as_ref().unwrap();
    assert_eq!(
        metrics
            .cache_events
            .with_label_values(&[TABLE, "batch", "sealed", "join"])
            .get(),
        4
    );
    assert_eq!(
        metrics
            .cache_latency
            .with_label_values(&[TABLE, "batch", "sealed"])
            .get_sample_count(),
        2
    );
}

#[tokio::test]
async fn cancelling_either_batch_leaves_only_the_other_subscribers_demand() {
    for cancel_first in [true, false] {
        let f = Fixture::new().await;
        let gate = f.mock.pause_next_read_rows(Some(1)).await;
        let a = f.open(&[1, 2, 3, 4, 5]);
        gate.wait_for_arrival().await;
        let suffix = f.mock.pause_next_read_rows(None).await;
        let mut b = f.open(&[1, 6, 7]);
        suffix.wait_for_arrival().await;
        if cancel_first {
            drop(a);
            assert_eq!(next(&mut b).await, row(1));
            gate.wait_for_drop().await;
            suffix.release();
            assert_eq!(b.try_collect::<Vec<_>>().await.unwrap(), rows(&[6, 7]));
        } else {
            assert_eq!(next(&mut b).await, row(1));
            drop(b);
            suffix.wait_for_drop().await;
            gate.release();
            assert_eq!(
                a.try_collect::<Vec<_>>().await.unwrap(),
                rows(&[1, 2, 3, 4, 5])
            );
        }
        f.assert_requests(&[&[1, 2, 3, 4, 5], &[6, 7]]).await;
        assert_eq!(f.cache().registrations(), (0, 0));
    }
}

#[tokio::test]
async fn abandoning_both_batches_cancels_both_wire_streams() {
    let f = Fixture::new().await;
    let first = f.mock.pause_next_read_rows(Some(1)).await;
    let a = f.open(&[1, 2, 3, 4, 5]);
    first.wait_for_arrival().await;
    let second = f.mock.pause_next_read_rows(Some(0)).await;
    let mut b = f.open(&[1, 6, 7]);
    assert_eq!(next(&mut b).await, row(1));
    second.wait_for_arrival().await;
    assert!(futures::poll!(b.next()).is_pending());
    drop(a);
    drop(b);
    first.wait_for_drop().await;
    second.wait_for_drop().await;
    assert_eq!(f.cache().registrations(), (0, 0));
    assert_eq!(f.batch(&[2, 6]).await.unwrap(), rows(&[2, 6]));
    f.assert_requests(&[&[1, 2, 3, 4, 5], &[6, 7], &[2, 6]])
        .await;
}

#[tokio::test]
async fn publishing_the_last_requested_key_releases_the_wire_before_the_row_is_dropped() {
    let f = Fixture::new().await;
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let a = f.open(&[1, 2, 3, 4, 5]);
    let mut b = f.open(&[1]);
    drop(a);
    let delivered = next(&mut b).await;
    gate.wait_for_arrival().await;
    gate.wait_for_drop().await;
    assert_eq!(f.cache().registrations(), (0, 0));
    assert_eq!(delivered, row(1));
    assert!(b.next().await.is_none());
    f.assert_requests(&[&[1, 2, 3, 4, 5]]).await;
}

#[tokio::test]
async fn eof_inside_a_row_never_certifies_a_trailing_gap() {
    let f = Fixture::new().await;
    let request =
        f.client
            .range_scan_request(TABLE, Included(key(1)), Included(key(3)), 0, false, None);
    for cached in [false, true] {
        f.mock
            .interrupt_next_read_rows(ReadRowsInterruption {
                after_rows: 1,
                fault: ReadRowsFault::Incomplete,
            })
            .await;
        let mut stream = if cached {
            f.cache().read(
                &f.client,
                TABLE,
                request.clone(),
                Policy::immutable(Projection::All),
            )
        } else {
            f.client
                .clone()
                .timestamped_read_rows_stream(request.clone(), TABLE)
                .await
                .unwrap()
                .boxed()
        };
        assert_eq!(next(&mut stream).await, row(1));
        assert_eq!(
            status(stream.next().await.unwrap().unwrap_err()).code(),
            Code::DataLoss
        );
    }
    let fresh = f.cache().read(
        &f.client,
        TABLE,
        request,
        Policy::immutable(Projection::All),
    );
    assert_eq!(
        fresh.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3])
    );
    assert_eq!(f.mock.read_rows_requests().await.len(), 3);
}

#[tokio::test]
async fn an_empty_projection_does_not_hide_a_leading_header_failure() {
    let f = Fixture::new().await;
    assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
    let gate = f.mock.pause_next_read_rows(None).await;
    let pending = f.open(&[2]);
    gate.wait_for_arrival().await;
    let request = f.client.build_multi_get_request(
        TABLE,
        vec![vec![1], vec![2]],
        Some(BigTableClient::column_filter(&["missing"])),
    );
    let mut policy = Policy::immutable(Projection::Columns(vec![Bytes::from_static(b"missing")]));
    policy.partition = f.partition.clone();
    let mut joined = f.cache().read(&f.client, TABLE, request, policy);
    assert!(futures::poll!(joined.next()).is_pending());
    gate.fail(Status::permission_denied("denied"));
    for stream in [joined, pending] {
        assert_eq!(terminal_error(stream).await.code(), Code::PermissionDenied);
    }
    f.assert_requests(&[&[1], &[2]]).await;
}

#[tokio::test]
async fn cached_rows_precede_held_and_failed_headers_for_own_and_joined_misses() {
    for join in [false, true] {
        let f = Fixture::new().await;
        assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
        let gate = f.mock.pause_next_read_rows(None).await;
        let pending = join.then(|| f.open(&[2]));
        let mut both = f.open(&[1, 2]);
        gate.wait_for_arrival().await;
        assert_eq!(next(&mut both).await, row(1));
        assert!(futures::poll!(both.next()).is_pending());
        gate.fail(Status::permission_denied("denied"));
        assert_eq!(terminal_error(both).await.code(), Code::PermissionDenied);
        if let Some(pending) = pending {
            assert_eq!(terminal_error(pending).await.code(), Code::PermissionDenied);
        }
        f.assert_requests(&[&[1], &[2]]).await;
    }
}

#[tokio::test]
async fn an_eager_miss_does_not_read_the_body_until_the_subscriber_needs_it() {
    let f = Fixture::new().await;
    assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
    f.mock.clear_read_rows_calls().await;
    let responses = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_wire_bytes
        .with_label_values(&[TABLE, "batch", "sealed", "response"]);
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let mut reader = f.open(&[1, 2, 3]);
    gate.wait_for_arrival().await;
    f.assert_requests(&[&[2, 3]]).await;
    let sent = f.mock.read_rows_bytes().await as u64;
    assert!(sent > 0);
    assert_eq!(responses.get(), 0);
    assert_eq!(next(&mut reader).await, row(1));
    assert_eq!(responses.get(), 0);
    assert_eq!(next(&mut reader).await, row(2));
    assert_eq!(responses.get(), sent);
    drop(reader);
    gate.wait_for_drop().await;
    assert_eq!(f.cache().registrations(), (0, 0));
}

#[tokio::test]
async fn joined_and_independent_header_failures_follow_logical_key_order() {
    for join_prefix in [false, true] {
        for fail_suffix_first in [false, true] {
            let f = Fixture::new().await;
            let joined = f.mock.pause_next_read_rows(None).await;
            let parked = f.open(&[if join_prefix { 1 } else { 2 }]);
            joined.wait_for_arrival().await;
            let independent = f.mock.pause_next_read_rows(None).await;
            let mut mixed = f.open(&[1, 2]);
            independent.wait_for_arrival().await;
            let (prefix, suffix) = if join_prefix {
                f.assert_requests(&[&[1], &[2]]).await;
                (joined, independent)
            } else {
                f.assert_requests(&[&[2], &[1]]).await;
                (independent, joined)
            };
            drop(parked);
            if fail_suffix_first {
                // Publish the failure through another reader while key 1 is still pending.
                let observer = f.open(&[2]);
                suffix.fail(Status::permission_denied("suffix"));
                assert_eq!(
                    terminal_error(observer).await.code(),
                    Code::PermissionDenied
                );
                assert!(futures::poll!(mixed.next()).is_pending());
                prefix.release();
                assert_eq!(next(&mut mixed).await, row(1));
                assert_eq!(terminal_error(mixed).await.code(), Code::PermissionDenied);
            } else {
                prefix.fail(Status::permission_denied("prefix"));
                let error = timeout(WAIT, mixed.try_next()).await.unwrap().unwrap_err();
                assert_eq!(status(error).code(), Code::PermissionDenied);
                // No caller needs to poll for EOF to release the suffix.
                assert_eq!(f.cache().registrations(), (0, 0));
                suffix.wait_for_drop().await;
                assert!(mixed.next().await.is_none());
            }
            assert_eq!(f.cache().registrations(), (0, 0));
        }
    }
}

#[tokio::test]
async fn a_pending_opener_does_not_block_other_misses_or_own_the_shared_open() {
    for cancel in [false, true] {
        let f = Fixture::new().await;
        let first = f.mock.pause_next_read_rows(None).await;
        let mut a = Box::pin(f.open(&[1, 2, 3, 4, 5]).try_collect::<Vec<_>>());
        first.wait_for_arrival().await;
        assert!(futures::poll!(a.as_mut()).is_pending());
        let second = f.mock.pause_next_read_rows(None).await;
        let mut b = f.open(&[1, 6, 7]);
        second.wait_for_arrival().await;
        f.assert_requests(&[&[1, 2, 3, 4, 5], &[6, 7]]).await;
        let a = (!cancel).then_some(a);
        first.release();
        assert_eq!(next(&mut b).await, row(1));
        second.release();
        assert_eq!(
            timeout(WAIT, b.try_collect::<Vec<_>>())
                .await
                .unwrap()
                .unwrap(),
            rows(&[6, 7])
        );
        if let Some(a) = a {
            assert_eq!(a.await.unwrap(), rows(&[1, 2, 3, 4, 5]));
        }
        f.assert_requests(&[&[1, 2, 3, 4, 5], &[6, 7]]).await;
        assert_eq!(f.cache().registrations(), (0, 0));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn racing_identical_batches_register_each_miss_once_across_shards() {
    let f = Arc::new(Fixture::new().await);
    let barrier = Arc::new(Barrier::new(64));
    let mut readers = Vec::new();
    for _ in 0..64 {
        let f = f.clone();
        let barrier = barrier.clone();
        readers.push(tokio::spawn(async move {
            let keys = [1, 2, 3, 4, 5, 6, 7, 8, 9];
            barrier.wait().await;
            let reader = f.open(&keys);
            // No reader may publish a resident hit until all have subscribed.
            barrier.wait().await;
            assert_eq!(reader.try_collect::<Vec<_>>().await.unwrap(), rows(&keys));
        }));
    }
    for reader in readers {
        timeout(WAIT, reader).await.unwrap().unwrap();
    }
    let mut requested: Vec<_> = f
        .mock
        .read_rows_requests()
        .await
        .into_iter()
        .flat_map(|request| request.rows.unwrap().row_keys)
        .collect();
    requested.sort();
    assert_eq!(requested, (1..=9).map(key).collect::<Vec<_>>());
    assert_eq!(f.cache().registrations(), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_shard_does_not_block_a_different_point_read() {
    let f = Arc::new(Fixture::new().await);
    let [a, b, _] = f.distinct();
    let _release = f.block(a).await;
    timeout(
        WAIT,
        tokio::spawn(async move {
            for _ in 0..2 {
                assert_eq!(f.batch(&[b]).await.unwrap(), rows(&[b]));
            }
            f.assert_requests(&[&[b]]).await;
        }),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joining_during_assembly_never_dispatches_a_partial_batch() {
    let f = Arc::new(Fixture::new().await);
    let [a, b, _] = f.distinct();
    let release = f.block(b).await;
    let other = f.clone();
    let runtime = tokio::runtime::Handle::current();
    let batch =
        tokio::task::spawn_blocking(move || runtime.block_on(other.batch(&[a, b])).unwrap());
    f.pending(a, 1).await;
    // A subscriber can poll the first slot and lose its runtime before
    // the assembling thread has registered the remaining keys.
    let mut join = f.open(&[a]);
    let mut join = tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                assert!(futures::poll!(join.next()).is_pending());
                join
            })
    })
    .await
    .unwrap();
    assert!(futures::poll!(join.next()).is_pending());
    f.assert_requests(&[]).await;
    drop(release);
    assert_eq!(join.try_collect::<Vec<_>>().await.unwrap(), rows(&[a]));
    assert_eq!(batch.await.unwrap(), rows(&[a, b]));
    f.assert_requests(&[&[a, b]]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_joined_header_failure_during_planning_reaches_the_first_slot() {
    let f = Arc::new(Fixture::new().await);
    let [a, b, _] = f.distinct();
    f.batch(&[b]).await.unwrap();
    let gate = f.mock.pause_next_read_rows(None).await;
    let first = f.open(&[a]);
    gate.wait_for_arrival().await;
    let release = f.block(b).await;
    let other = f.clone();
    let joined = tokio::task::spawn_blocking(move || other.open(&[a, b]));
    f.pending(a, 2).await;
    gate.fail(Status::permission_denied("denied"));
    assert_eq!(terminal_error(first).await.code(), Code::PermissionDenied);
    drop(release);
    assert_eq!(
        terminal_error(joined.await.unwrap()).await.code(),
        Code::PermissionDenied
    );
    f.assert_requests(&[&[b], &[a]]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failure_releases_read_capacity_before_per_shard_delivery() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::build(256 << 20, 256, 1, 4, 0)));
    let f = Arc::new(f);
    let [a, b, c] = f.distinct();
    let gate = f.mock.pause_next_read_rows(None).await;
    let other = f.clone();
    // The publisher deliberately blocks on a synchronous lock. Keep it off
    // the executor that also has to drive the mock and the HTTP/2 connection.
    let first = tokio::task::spawn_blocking(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(other.batch(&[a, b, c]))
    });
    gate.wait_for_arrival().await;
    let release = f.block(b).await;
    let slot = f.cache().shards[f.shard(c)].lock().points[TABLE][&key(c)][0]
        .slot
        .upgrade()
        .unwrap();
    gate.fail(Status::permission_denied("denied"));
    timeout(WAIT, async {
        while !slot.failed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // The failed wire is still delivering to b. A fresh read of c must
    // already be able to claim the only read permit and accept a subscriber.
    let fresh = f.open(&[c]);
    assert_eq!(
        timeout(WAIT, f.batch(&[c])).await.unwrap().unwrap(),
        rows(&[c])
    );
    assert_eq!(fresh.try_collect::<Vec<_>>().await.unwrap(), rows(&[c]));
    drop(release);
    assert_eq!(
        status(first.await.unwrap().unwrap_err()).code(),
        Code::PermissionDenied
    );
    f.assert_requests(&[&[a, b, c], &[c]]).await;
}

#[tokio::test]
async fn repeated_cancellation_does_not_grow_a_hot_keys_registry() {
    let f = Fixture::new().await;
    for _ in 0..8 {
        drop(f.open(&[1]));
    }
    let _live = f.open(&[1]);
    let state = f.cache().shards[f.shard(1)].lock();
    assert_eq!(state.points[TABLE][&key(1)].len(), 1);
}

#[tokio::test]
async fn cancelled_keys_free_admission_for_other_keys_under_pressure() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::build(256 << 20, 256, 4, 1, 0)));
    let [a, b, _] = f.distinct();
    let gate = f.mock.pause_next_read_rows(None).await;
    let cancelled = f.open(&[a]);
    gate.wait_for_arrival().await;
    drop(cancelled);
    gate.wait_for_drop().await;
    let _pending = f.open(&[b]);
    assert_eq!(f.batch(&[b]).await.unwrap(), rows(&[b]));
    f.assert_requests(&[&[a], &[b]]).await;
}

#[tokio::test]
async fn cancelled_scan_entries_are_bounded_across_shards() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::build(256 << 20, 256, 1, 4, 0)));
    f.partition = Partition::Prefix(1);
    let [a, b, _] = f.distinct();
    let open = |n| {
        let request =
            f.client
                .range_scan_request(TABLE, Included(key(n)), Included(key(n)), 1, false, None);
        let mut policy = Policy::immutable(Projection::All);
        policy.partition = f.partition.clone();
        f.cache().read(&f.client, TABLE, request, policy)
    };
    let gate = f.mock.pause_next_read_rows(None).await;
    let cancelled = open(a);
    gate.wait_for_arrival().await;
    drop(cancelled);
    gate.wait_for_drop().await;
    let other = open(b);
    let peer = open(b);
    let entries: usize = f.cache().shards.iter().map(|s| s.lock().scans.len()).sum();
    assert_eq!(entries, 1);
    assert_eq!(peer.try_collect::<Vec<_>>().await.unwrap(), rows(&[b]));
    assert_eq!(other.try_collect::<Vec<_>>().await.unwrap(), rows(&[b]));
    assert_eq!(f.mock.read_rows_requests().await.len(), 2);
}

#[tokio::test]
async fn shard_local_oversize_bypasses_even_with_idle_capacity() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::sharded(8193, 2)));
    f.mock
        .insert_row(TABLE, key(1), [("v", Bytes::from(vec![7; 4096]))])
        .await;
    for _ in 0..2 {
        assert_eq!(f.batch(&[1]).await.unwrap()[0].1[0].1.len(), 4096);
    }
    f.assert_requests(&[&[1], &[1]]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscriber_racing_publication_owns_its_answer_even_after_eviction() {
    let f = Arc::new(Fixture::new().await);
    let [a, b, _] = f.distinct();
    let target = if f.shard(a) == f.shard(0) { b } else { a };

    // Publishing target resolves missing key 0 before locking target's shard.
    let mut driver = f.open(&[0, target]);
    let missing = f.cache().shards[f.shard(0)].lock().points[TABLE][&key(0)][0]
        .slot
        .upgrade()
        .unwrap();
    let release = f.block(target).await;
    let runtime = tokio::runtime::Handle::current();
    let publication = tokio::task::spawn_blocking(move || runtime.block_on(next(&mut driver)));
    timeout(WAIT, async {
        while missing.pending().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    // Hold the duplicate at key 0 on delivery. During registration it can
    // either join the original target slot or take the resident row.
    let gate = f.mock.pause_next_read_rows(None).await;
    let prefix = f.open(&[0]);
    gate.wait_for_arrival().await;
    let other = f.clone();
    let registration = tokio::task::spawn_blocking(move || other.open(&[0, target]));
    f.pending(0, 2).await;
    release.send(()).unwrap();

    let subscriber = timeout(WAIT, registration).await.unwrap().unwrap();
    assert_eq!(
        timeout(WAIT, publication).await.unwrap().unwrap(),
        row(target)
    );
    drop(prefix);
    f.cache().shards[f.shard(target)].lock().resident.clear();
    gate.release();
    assert_eq!(
        subscriber.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[target])
    );
    f.assert_requests(&[&[0, target], &[0]]).await;
    assert_eq!(f.cache().registrations(), (0, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_the_last_pending_subscriber_during_publication_releases_the_wire() {
    let f = Fixture::new().await;
    let [a, b, tail] = f.distinct();
    let present = if f.shard(a) == f.shard(0) { b } else { a };
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let batch = f.open(&[0, present, tail]);
    let mut driver = f.open(&[0]);
    let leading = f.cache().shards[f.shard(0)].lock().points[TABLE][&key(0)][0]
        .slot
        .upgrade()
        .unwrap();

    // The same row resolves the absent key 0 and the present key. Block the
    // latter so the driver has released its interest but is still publishing.
    let release = f.block(present).await;
    let runtime = tokio::runtime::Handle::current();
    let publication = tokio::task::spawn_blocking(move || runtime.block_on(driver.try_next()));
    gate.wait_for_arrival().await;
    timeout(WAIT, async {
        while leading.pending().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(batch);
    release.send(()).unwrap();
    assert_eq!(
        timeout(WAIT, publication).await.unwrap().unwrap().unwrap(),
        None
    );
    gate.wait_for_drop().await;
    assert_eq!(f.cache().registrations(), (0, 0));
    assert_eq!(f.batch(&[tail]).await.unwrap(), rows(&[tail]));
    f.assert_requests(&[&[0, present, tail], &[tail]]).await;
}

#[tokio::test]
async fn traversal_and_clean_eof_resolve_absent_points_only_for_existing_subscribers() {
    let f = Fixture::new().await;
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let a = f.open(&[0, 1, 10]);
    let mut peer = f.open(&[0, 1, 10]);
    assert!(
        timeout(WAIT, f.batch(&[0]))
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
    gate.wait_for_arrival().await;
    assert_eq!(next(&mut peer).await, row(1));
    assert!(futures::poll!(peer.next()).is_pending());
    gate.release();
    assert!(peer.next().await.is_none());
    assert_eq!(a.try_collect::<Vec<_>>().await.unwrap(), rows(&[1]));
    f.mock
        .insert_row_at(TABLE, key(10), [("v", key(10))], 10_000)
        .await;
    assert_eq!(f.batch(&[0, 1, 10]).await.unwrap(), rows(&[1, 10]));
    f.assert_requests(&[&[0, 1, 10], &[0, 10]]).await;
}

#[tokio::test]
async fn a_shared_open_failure_is_not_an_empty_stream_or_a_cached_answer() {
    let f = Fixture::new().await;
    let gate = f.mock.pause_next_read_rows(None).await;
    let a = f.open(&[1, 2]);
    gate.wait_for_arrival().await;
    let mut b = f.open(&[1, 2]);
    assert!(futures::poll!(b.next()).is_pending());
    let baseline = f.mock.pause_next_read_rows(None).await;
    let mut direct = Box::pin(f.uncached(&[1, 2]));
    arrive(&baseline, direct.as_mut()).await;
    baseline.fail(Status::permission_denied("not authorized"));
    let expected = status(direct.await.unwrap_err());
    gate.fail(Status::permission_denied("not authorized"));
    for stream in [b, a] {
        let err = terminal_error(stream).await;
        assert_eq!(err.code(), expected.code());
        assert_eq!(err.message(), expected.message());
    }
    assert_eq!(f.cache().registrations(), (0, 0));
    assert_eq!(f.batch(&[2]).await.unwrap(), rows(&[2]));
    f.assert_requests(&[&[1, 2], &[1, 2], &[2]]).await;
}

#[tokio::test]
async fn a_terminal_body_stall_fails_every_outstanding_slot_after_its_prefix() {
    let mut f = Fixture::new().await;
    f.client = f.client.clone().with_read_rows_retry(ReadRowsRetryConfig {
        gap_timeout: Duration::from_secs(1),
        max_attempts: 2,
    });
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let mut slow = f.open(&[1, 2, 3, 4]);
    let mut fast = f.open(&[1, 2, 3, 4]);
    assert_eq!(next(&mut fast).await, row(1));
    gate.wait_for_arrival().await;
    f.mock
        .interrupt_next_read_rows(ReadRowsInterruption {
            after_rows: 1,
            fault: ReadRowsFault::Stall,
        })
        .await;
    gate.fail(Status::unavailable("retry this attempt"));
    assert_eq!(next(&mut fast).await, row(2));
    let err = status(timeout(WAIT, fast.try_next()).await.unwrap().unwrap_err());
    assert_eq!(err.code(), Code::DeadlineExceeded);
    assert_eq!(f.cache().registrations(), (0, 0));
    assert_eq!(f.batch(&[1, 2, 3, 4]).await.unwrap(), rows(&[1, 2, 3, 4]));
    assert_eq!(next(&mut slow).await, row(1));
    assert_eq!(next(&mut slow).await, row(2));
    let delayed = status(slow.try_next().await.unwrap_err());
    assert_eq!(delayed.code(), err.code());
    assert_eq!(delayed.message(), err.message());
    assert!(slow.next().await.is_none());
    f.assert_requests(&[&[1, 2, 3, 4], &[2, 3, 4], &[3, 4]])
        .await;
}

#[tokio::test]
async fn failed_resume_headers_retry_the_same_shared_suffix() {
    let f = Fixture::new().await;
    let body = f.mock.pause_next_read_rows(Some(2)).await;
    f.mock
        .pause_next_read_rows(None)
        .await
        .fail(Status::unavailable("headers"));
    let batch = f.open(&[1, 2, 3, 4]);
    let peer = f.open(&[1, 2, 3, 4]);
    body.fail(Status::unavailable("body"));

    assert_eq!(
        peer.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4])
    );
    assert_eq!(
        batch.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4])
    );
    f.assert_requests(&[&[1, 2, 3, 4], &[3, 4], &[3, 4]]).await;
}

#[tokio::test]
async fn open_body_and_reopen_errors_preserve_status_details_and_metadata() {
    let mut denied = Status::with_details(
        Code::PermissionDenied,
        "not authorized",
        Bytes::from_static(b"details"),
    );
    denied
        .metadata_mut()
        .insert("x-request-id", "read-42".parse().unwrap());

    for (after_rows, reopen) in [(None, false), (Some(1), false), (None, true)] {
        let f = Fixture::new().await;
        let terminal_gate = || async {
            if reopen {
                f.mock
                    .pause_next_read_rows(Some(1))
                    .await
                    .fail(Status::unavailable("retry"));
            }
            f.mock.pause_next_read_rows(after_rows).await
        };

        terminal_gate().await.fail(denied.clone());
        let direct = status(f.uncached(&[1, 2]).await.unwrap_err());

        let gate = terminal_gate().await;
        let batch = f.open(&[1, 2]);
        let mut peer = f.open(&[1, 2]);
        gate.fail(denied.clone());
        let shared = status(batch.try_collect::<Vec<_>>().await.unwrap_err());
        if after_rows.is_some() || reopen {
            assert_eq!(next(&mut peer).await, row(1));
        }
        for error in [direct, shared, terminal_error(peer).await] {
            assert_eq!(error.code(), denied.code());
            assert_eq!(error.message(), denied.message());
            assert_eq!(error.details(), denied.details());
            assert_eq!(error.metadata().get("x-request-id").unwrap(), "read-42");
        }
    }
}

#[tokio::test]
async fn cancelling_at_the_retry_boundary_still_counts_the_body_timeout() {
    let mut f = Fixture::new().await;
    f.client.read_rows_retry = ReadRowsRetryConfig {
        gap_timeout: Duration::from_secs(1),
        max_attempts: 2,
    };
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let mut attempt = f
        .client
        .open_read_rows(f.request(&[1, 2]), TABLE, Default::default())
        .await
        .unwrap();
    assert!(matches!(
        attempt.next().await,
        Some(Ok(crate::bigtable::client::ReadRowsItem::Row(_)))
    ));
    gate.wait_for_arrival().await;
    let retry = timeout(WAIT, attempt.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        retry,
        crate::bigtable::client::ReadRowsItem::Reopen(_)
    ));
    drop(retry);
    drop(attempt);
    let metrics = f.client.metrics.as_ref().unwrap();
    assert_eq!(
        metrics
            .kv_bt_read_rows_gap_timeouts_total
            .with_label_values(&[&f.client.client_name, TABLE, "body"])
            .get(),
        1
    );
    f.assert_requests(&[&[1, 2]]).await;
}

#[tokio::test]
async fn failed_reopen_stops_accepting_joins_while_subscribers_are_idle() {
    let mut f = Fixture::new().await;
    f.client.read_rows_retry = ReadRowsRetryConfig {
        gap_timeout: WAIT,
        max_attempts: 2,
    };
    let failures = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_events
        .with_label_values(&[TABLE, "batch", "sealed", "physical_error"]);
    let body = f.mock.pause_next_read_rows(Some(1)).await;
    let mut idle = f.open(&[1, 2]);
    let mut peer = f.open(&[1, 2]);
    assert_eq!(next(&mut idle).await, row(1));
    assert_eq!(next(&mut peer).await, row(1));
    body.wait_for_arrival().await;
    let retry = f.mock.pause_next_read_rows(None).await;
    body.fail(Status::unavailable("retry"));
    tokio::select! {
        result = idle.next() => panic!("retry headers are held: {result:?}"),
        () = retry.wait_for_arrival() => {}
    }
    retry.fail(Status::permission_denied("retry denied"));
    timeout(WAIT, async {
        while failures.get() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    assert_eq!(f.batch(&[1, 2]).await.unwrap(), rows(&[1, 2]));
    for reader in [&mut idle, &mut peer] {
        let error = status(reader.try_next().await.unwrap_err());
        assert_eq!(error.code(), Code::PermissionDenied);
        assert_eq!(error.message(), "retry denied");
    }
    f.assert_requests(&[&[1, 2], &[2], &[2]]).await;
    assert_eq!(failures.get(), 1);
}

#[tokio::test]
async fn a_stalled_final_open_times_out_even_when_the_initiator_is_idle() {
    let mut f = Fixture::new().await;
    f.client = f.client.clone().with_read_rows_retry(ReadRowsRetryConfig {
        gap_timeout: Duration::from_secs(1),
        max_attempts: 1,
    });
    let gate = f.mock.pause_next_read_rows(None).await;
    let idle = f.open(&[1]);
    gate.wait_for_arrival().await;
    let err = terminal_error(f.open(&[1])).await;
    assert_eq!(err.code(), Code::DeadlineExceeded);
    gate.wait_for_drop().await;
    assert_eq!(f.batch(&[1]).await.unwrap(), rows(&[1]));
    let delayed = terminal_error(idle).await;
    assert_eq!(delayed.code(), err.code());
    assert_eq!(delayed.message(), err.message());
    f.assert_requests(&[&[1], &[1]]).await;
}

#[tokio::test]
async fn a_read_through_90_cannot_answer_an_absence_at_100() {
    assert_independent_checkpoint_read(100, Some(100)).await;
}

#[tokio::test]
async fn a_bound_ahead_of_writer_progress_cannot_join_an_absence() {
    assert_independent_checkpoint_read(90, Some(100)).await;
}

#[tokio::test]
async fn an_unbounded_read_cannot_join_an_absence_while_progress_lags() {
    assert_independent_checkpoint_read(90, None).await;
}

async fn assert_independent_checkpoint_read(writer: u64, fresh_bound: Option<u64>) {
    let mut f = Fixture::new().await;
    let height = Arc::new(AtomicU64::new(90));
    let sample = height.clone();
    f.client = f.client.clone().with_cache_progress(move |pipeline| {
        assert_eq!(pipeline, CHECKPOINTS_PIPELINE);
        let checkpoint = sample.load(Ordering::SeqCst);
        Some(CommitterWatermark {
            epoch_hi_inclusive: 0,
            checkpoint_hi_inclusive: checkpoint,
            tx_hi: checkpoint * 10,
            timestamp_ms_hi_inclusive: checkpoint * 1000,
        })
    });
    let bounded = || {
        f.client
            .clone()
            .with_point_read_bound(height.load(Ordering::SeqCst))
    };
    let read = async |mut client: BigTableClient| {
        client
            .timestamped_multi_get_stream(
                checkpoints::NAME,
                vec![checkpoints::encode_key(95)],
                None,
            )
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
    };
    let gate = f.mock.pause_next_read_rows(None).await;
    let mut old = Box::pin(read(bounded()));
    arrive(&gate, old.as_mut()).await;
    let mut peer = Box::pin(read(bounded()));
    assert!(futures::poll!(peer.as_mut()).is_pending());
    let key = Bytes::from(checkpoints::encode_key(95));
    f.mock
        .insert_row_at(
            checkpoints::NAME,
            key.clone(),
            [("v", Bytes::from_static(b"written at 95"))],
            95_000,
        )
        .await;
    height.store(writer, Ordering::SeqCst);
    let client = if let Some(bound) = fresh_bound {
        f.client.clone().with_point_read_bound(bound)
    } else {
        f.client.clone()
    };
    let fresh = timeout(WAIT, read(client.clone()))
        .await
        .expect("fresh subscriber waited for the stale absence");
    assert_eq!(
        fresh,
        vec![(
            key.clone(),
            vec![(
                Bytes::from_static(b"v"),
                Bytes::from_static(b"written at 95")
            )],
            95_000
        )]
    );
    gate.release();
    assert!(old.await.is_empty());
    assert!(peer.await.is_empty());
    assert_eq!(read(client).await, fresh);
    let request = f
        .client
        .build_multi_get_request(checkpoints::NAME, vec![key.to_vec()], None);
    assert_eq!(
        f.mock.read_rows_requests().await,
        [request.clone(), request]
    );
}

#[tokio::test]
async fn yielding_an_oversized_point_releases_its_slot() {
    let mut f = Fixture::new().await;
    f.client = f.client.clone().with_read_cache(1);
    let outstanding = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_bytes
        .with_label_values(&[TABLE, "point", "sealed", "outstanding"]);
    let mut reader = f.open(&[1]);
    assert_eq!(reader.next().await.unwrap().unwrap(), row(1));
    assert_eq!(outstanding.get(), 0.0);
    drop(reader);
}

#[tokio::test]
async fn evicted_lazy_hits_are_released_on_delivery_and_last_reader_cancellation() {
    let mut f = Fixture::new().await;
    f.client = f.client.clone().with_read_cache(1 << 20);
    let open = || {
        let request =
            f.client
                .range_scan_request(TABLE, Included(key(1)), Included(key(9)), 0, false, None);
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(super::LAZY_RETENTION);
        f.cache().read(&f.client, TABLE, request, policy)
    };
    let outstanding = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_bytes
        .with_label_values(&[TABLE, "scan", "sealed", "outstanding"]);
    assert_eq!(
        open().try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4, 5, 6, 7, 8, 9])
    );
    f.mock.clear_read_rows_calls().await;
    let mut a = open();
    let mut b = open();
    f.cache().shards[0].lock().resident.clear();
    let all = outstanding.get();
    assert!(all > 0.0);
    assert_eq!(a.try_next().await.unwrap(), Some(row(1)));
    assert_eq!(outstanding.get(), all, "second reader still owns row 1");
    assert_eq!(b.try_next().await.unwrap(), Some(row(1)));
    let remaining = outstanding.get();
    assert!(remaining > 0.0 && remaining < all);
    drop(a);
    assert_eq!(outstanding.get(), remaining);
    assert_eq!(b.try_next().await.unwrap(), Some(row(2)));
    assert!(outstanding.get() < remaining);
    drop(b);
    assert_eq!(outstanding.get(), 0.0);
    assert!(f.mock.read_rows_calls().await.is_empty());
}

#[tokio::test]
async fn drained_hits_survive_lru_eviction_and_are_charged_once_until_release() {
    let mut f = Fixture::new().await;
    const LIMIT: usize = 4096;
    f.client = f.client.clone().with_read_cache(LIMIT);
    let outstanding = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_bytes
        .with_label_values(&[TABLE, "batch", "sealed", "outstanding"]);
    assert_eq!(f.batch(&[2, 4]).await.unwrap(), rows(&[2, 4]));
    let gate = f.mock.pause_next_read_rows(None).await;
    let a = f.open(&[1, 2, 3, 4]);
    gate.wait_for_arrival().await;
    let b = f.open(&[2, 4]);
    assert_eq!(outstanding.get(), 0.0);
    let weight = || f.cache().shards[0].lock().resident.weight();
    assert!((1..=LIMIT).contains(&weight()));
    for n in 5..=8 {
        let value = Bytes::from(vec![n; 1500]);
        f.mock
            .insert_row(TABLE, key(n), [("v", value.clone())])
            .await;
        assert_eq!(f.batch(&[n]).await.unwrap()[0].1[0].1, value);
        assert!((1..=LIMIT).contains(&weight()));
    }
    let evicted = outstanding.get();
    assert!(evicted > 0.0);
    let evictions = f
        .client
        .metrics
        .as_ref()
        .unwrap()
        .cache_events
        .with_label_values(&[TABLE, "batch", "sealed", "eviction"]);
    assert!(evictions.get() >= 2, "both warm batch rows were evicted");
    assert_eq!(b.try_collect::<Vec<_>>().await.unwrap(), rows(&[2, 4]));
    assert_eq!(outstanding.get(), evicted);
    gate.release();
    assert_eq!(
        a.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4])
    );
    assert_eq!(outstanding.get(), 0.0);
    assert_eq!(f.batch(&[2, 4]).await.unwrap(), rows(&[2, 4]));
    let oversized = Bytes::from(vec![9; LIMIT + 1]);
    f.mock
        .insert_row(TABLE, key(9), [("v", oversized.clone())])
        .await;
    for _ in 0..2 {
        assert_eq!(f.batch(&[9]).await.unwrap()[0].1[0].1, oversized);
        assert!(weight() <= LIMIT);
    }
    f.assert_requests(&[
        &[2, 4],
        &[1, 3],
        &[5],
        &[6],
        &[7],
        &[8],
        &[2, 4],
        &[9],
        &[9],
    ])
    .await;
}

#[tokio::test]
async fn a_single_ordered_table_can_exceed_a_per_shard_read_quota() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::sharded(256 << 20, 256)));
    let open = |keys: &[u8]| {
        f.cache().read(
            &f.client,
            TABLE,
            f.request(keys),
            Policy::immutable(Projection::All),
        )
    };
    let mut cold = Vec::new();
    for n in 1..=6 {
        let gate = f.mock.pause_next_read_rows(None).await;
        cold.push(open(&[n]));
        gate.wait_for_arrival().await;
        gate.release();
    }
    let tip = open(&[9]);
    let mut peer = open(&[9]);
    assert_eq!(next(&mut peer).await, row(9));
    drop(tip);
    drop(cold);
    f.assert_requests(&[&[1], &[2], &[3], &[4], &[5], &[6], &[9]])
        .await;
    assert_eq!(f.cache().registrations(), (0, 0));
}

#[tokio::test]
async fn an_unregistered_tail_releases_read_capacity_after_the_last_shared_key() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::with_limits(CAPACITY, 1, 1, 0)));
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let mut batch = f.open(&[1, 2]);
    assert_eq!(batch.try_next().await.unwrap().unwrap().0, key(1));
    gate.wait_for_arrival().await;
    let other = f.open(&[3]);
    assert_eq!(f.batch(&[3]).await.unwrap(), rows(&[3]));
    assert_eq!(other.try_collect::<Vec<_>>().await.unwrap(), rows(&[3]));
    gate.release();
    assert_eq!(batch.try_collect::<Vec<_>>().await.unwrap(), rows(&[2]));
    f.assert_requests(&[&[1, 2], &[3]]).await;
}

#[tokio::test]
async fn partial_admission_keeps_the_wire_whole_and_shares_registered_keys() {
    let mut f = Fixture::new().await;
    f.client.cache = Some(Arc::new(Cache::build(256 << 20, 256, 4, 2, 0)));
    let gate = f.mock.pause_next_read_rows(None).await;
    let batch = f.open(&[1, 2, 3, 4]);
    gate.wait_for_arrival().await;
    gate.release();
    assert_eq!(f.batch(&[1, 2, 3, 4]).await.unwrap(), rows(&[1, 2, 3, 4]));
    assert_eq!(
        batch.try_collect::<Vec<_>>().await.unwrap(),
        rows(&[1, 2, 3, 4])
    );
    f.assert_requests(&[&[1, 2, 3, 4], &[3, 4]]).await;
}

#[tokio::test]
async fn registration_limits_leave_room_for_the_tip_and_do_not_split_misses() {
    for (reads, keys) in [(2, 16), (8, 4), (2, 4)] {
        let mut f = Fixture::new().await;
        f.client.cache = Some(Arc::new(Cache::with_limits(CAPACITY, reads, keys, 1)));
        assert_eq!(f.batch(&[9]).await.unwrap(), rows(&[9]));
        let gate = f.mock.pause_next_read_rows(None).await;
        let cold = f.open(&[1, 2, 3]);
        gate.wait_for_arrival().await;
        gate.release();
        let stalled = f.mock.pause_next_read_rows(None).await;
        let overflow = f.open(&[4, 5]);
        stalled.wait_for_arrival().await;
        assert_eq!(f.cache().registrations(), (1, 3));
        let gate = f.mock.pause_next_read_rows(None).await;
        let tip = f.open(&[6]);
        gate.wait_for_arrival().await;
        gate.release();
        assert_eq!(f.cache().registrations(), (2, 4));
        let mixed = f.open(&[1, 4, 5, 6, 7, 9]);
        assert_eq!(f.cache().registrations(), (2, 4));
        assert_eq!(
            mixed.try_collect::<Vec<_>>().await.unwrap(),
            rows(&[1, 4, 5, 6, 7, 9])
        );
        assert_eq!(tip.try_collect::<Vec<_>>().await.unwrap(), rows(&[6]));
        assert_eq!(
            cold.try_collect::<Vec<_>>().await.unwrap(),
            rows(&[1, 2, 3])
        );
        drop(overflow);
        stalled.wait_for_drop().await;
        f.assert_requests(&[&[9], &[1, 2, 3], &[4, 5], &[6], &[4, 5, 7]])
            .await;
        assert_eq!(f.cache().registrations(), (0, 0));
    }
}

#[tokio::test]
async fn an_advertised_leading_key_uses_reserved_capacity_without_draining_the_scan() {
    let mut f = Fixture::new().await;
    f.partition = Partition::Table;
    f.client.cache = Some(Arc::new(Cache::with_limits(CAPACITY, 2, 4, 1)));
    let parked = f.mock.pause_next_read_rows(None).await;
    let cold = f.open(&[1, 2, 3]);
    parked.wait_for_arrival().await;
    let gate = f.mock.pause_next_read_rows(Some(1)).await;
    let request =
        f.client
            .range_scan_request(TABLE, Included(key(4)), Included(key(9)), 6, true, None);
    let mut policy = Policy::immutable(Projection::All);
    policy.overrides.insert(key(9), policy.facts.clone());
    policy.retention = Some(2);
    let scan = f.cache().read(&f.client, TABLE, request, policy);
    assert_eq!(f.cache().registrations(), (2, 4));
    let narrow = f.open(&[9]);
    assert_eq!(
        timeout(WAIT, narrow.try_collect::<Vec<_>>())
            .await
            .unwrap()
            .unwrap(),
        rows(&[9])
    );
    gate.wait_for_arrival().await;
    drop(scan);
    gate.wait_for_drop().await;
    drop(cold);
    parked.wait_for_drop().await;
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0], f.request(&[1, 2, 3]));
    assert!(requests[1].reversed);
    assert_eq!(requests[1].rows_limit, 6);
    assert_eq!(requests[1].rows.as_ref().unwrap().row_ranges.len(), 1);
    assert_eq!(f.cache().registrations(), (0, 0));
}
