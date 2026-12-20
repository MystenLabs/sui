// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::ops::Bound::{Excluded, Included};
use std::time::Duration;

use futures::TryStreamExt;
use tokio::time::timeout;

#[path = "scan_tests/overlap.rs"]
mod overlap;

use super::*;
use crate::bigtable::client::{ReadRowsRetryConfig, row_range};
use crate::bigtable::mock_server::{MockBigtableServer, ReadRowsFault, ReadRowsInterruption};

const TABLE: &str = "sparse";
const WAIT: Duration = Duration::from_secs(5);

fn key(k: u8) -> Bytes {
    Bytes::copy_from_slice(&[k])
}

struct Fixture {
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
    async fn new(keys: impl IntoIterator<Item = u8>) -> Self {
        let mock = MockBigtableServer::new();
        for k in keys {
            mock.insert_row_at(TABLE, key(k), [("v", key(k))], k as i64 * 1000)
                .await;
        }
        let (addr, server) = mock.start().await.unwrap();
        let client = BigTableClient::new_local(addr.to_string(), "cache".into())
            .await
            .unwrap()
            .with_read_rows_retry(ReadRowsRetryConfig {
                gap_timeout: WAIT,
                max_attempts: 1,
            })
            .with_read_cache(1 << 20);
        Self {
            mock,
            client,
            server,
        }
    }

    fn cache(&self) -> &Arc<Cache> {
        self.client.cache.as_ref().unwrap()
    }

    fn evict(&self, lo: u8, hi: u8) {
        self.cache().shards[0]
            .lock()
            .resident
            .evict_rows(TABLE, &key(lo), &key(hi));
    }

    fn request(&self, lo: u8, hi: u8, reverse: bool, limit: i64) -> ReadRowsRequest {
        self.client.range_scan_request(
            TABLE,
            Included(key(lo)),
            Included(key(hi)),
            limit,
            reverse,
            None,
        )
    }

    fn open(&self, lo: u8, hi: u8, reverse: bool, limit: i64) -> Rows {
        self.scan(self.request(lo, hi, reverse, limit))
    }

    fn scan(&self, request: ReadRowsRequest) -> Rows {
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(2);
        self.cache().read(&self.client, TABLE, request, policy)
    }

    fn after_two(&self, hi: u8) -> Rows {
        let mut request = self.request(2, hi, false, 0);
        request.rows.as_mut().unwrap().row_ranges[0] =
            row_range(Excluded(key(2)), Included(key(hi)));
        self.scan(request)
    }

    fn open_active(&self, lo: u8, observed: u64, required: u64) -> Rows {
        self.active_scan(lo, observed, required, false)
    }

    fn active_policy(observed: u64, required: u64) -> Policy {
        let mut policy = Policy::immutable(Projection::All);
        let stamp = Stamp::Bounded { observed, required };
        policy.overrides.insert(
            key(100),
            Facts {
                row: stamp,
                gap: stamp,
            },
        );
        policy
    }

    fn active_scan(&self, lo: u8, observed: u64, required: u64, reverse: bool) -> Rows {
        let mut policy = Self::active_policy(observed, required);
        policy.retention = Some(2);
        policy.adjacent = Some(|a, b| a == [99] && b == [100]);
        self.cache().read(
            &self.client,
            TABLE,
            self.request(lo, 100, reverse, 0),
            policy,
        )
    }

    async fn read(&self, lo: u8, hi: u8, reverse: bool, limit: i64) -> Vec<u8> {
        collect(self.open(lo, hi, reverse, limit)).await
    }

    async fn plain(&self, lo: u8, hi: u8, reverse: bool, limit: i64) -> Vec<u8> {
        let rows = self
            .client
            .clone()
            .timestamped_read_rows_stream(self.request(lo, hi, reverse, limit), TABLE)
            .await
            .unwrap();
        let values = collect(rows.boxed()).await;
        self.mock.clear_read_rows_calls().await;
        values
    }
}

fn value((k, cells, ts): TimestampedRow) -> u8 {
    assert_eq!(cells, [(Bytes::from_static(b"v"), k.clone())]);
    assert_eq!(ts, i64::from(k[0]) * 1000);
    k[0]
}

async fn next(rows: &mut Rows) -> u8 {
    value(timeout(WAIT, rows.next()).await.unwrap().unwrap().unwrap())
}

async fn next_error(rows: &mut Rows) -> Status {
    timeout(WAIT, rows.try_next())
        .await
        .unwrap()
        .unwrap_err()
        .downcast::<Status>()
        .unwrap()
}

async fn collect(rows: Rows) -> Vec<u8> {
    timeout(WAIT, rows.map_ok(value).try_collect())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_certified_page_bypasses_registration_but_a_warm_continuation_is_joinable() {
    for reverse in [false, true] {
        let f = Fixture::new(1..=120).await;
        let (lo, hi, expected) = if reverse {
            (117, 120, [120, 119, 118])
        } else {
            (1, 4, [1, 2, 3])
        };
        f.read(lo, hi, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        let mut page = f.open(1, 120, reverse, 3);
        assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 0);
        assert_eq!(next(&mut page).await, expected[0]);
        f.evict(lo, hi);
        assert_eq!(collect(page).await, expected[1..]);
        assert!(f.mock.read_rows_calls().await.is_empty());

        f.read(1, 120, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        let mut wide = f.open(1, 120, reverse, 0);
        let mut peer = f.open(1, 120, reverse, 0);
        assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 1);
        assert_eq!(next(&mut wide).await, expected[0]);
        assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 0);
        assert_eq!(next(&mut peer).await, expected[0]);
        assert!(f.mock.read_rows_calls().await.is_empty());
    }
}

#[tokio::test]
async fn a_certified_active_row_or_gap_bypasses_registration_until_refresh_or_seal() {
    for present in [false, true] {
        let f = Fixture::new(present.then_some(100)).await;
        let expected = if present { vec![100] } else { vec![] };
        assert_eq!(collect(f.open_active(100, 90, 90)).await, expected);
        f.mock.clear_read_rows_calls().await;

        let covered = f.open_active(100, 100, 90);
        assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 0);
        assert_eq!(f.cache().registrations(), (0, 0));
        assert_eq!(collect(covered).await, expected);
        assert!(f.mock.read_rows_calls().await.is_empty());

        let gate = f.mock.pause_next_read_rows(None).await;
        let refresh = f.open_active(100, 100, 100);
        gate.wait_for_arrival().await;
        let peer = f.active_scan(100, 100, 100, true);
        gate.release();
        assert_eq!(collect(peer).await, expected);
        assert_eq!(collect(refresh).await, expected);
        assert_eq!(f.mock.read_rows_calls().await.len(), 1);

        assert_eq!(f.read(100, 100, false, 0).await, expected);
        let sealed = f.open(100, 100, true, 0);
        assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 0);
        assert_eq!(collect(sealed).await, expected);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn only_a_ready_row_after_a_leading_proof_defers_the_wire() {
    for ready in [false, true] {
        let f = Fixture::new([2, 3]).await;
        assert_eq!(f.read(1, 2, false, 0).await, [2]);
        // Evicting row 2 leaves the same certified gap [1, 2) in both cases.
        let start = if ready {
            Excluded(key(2))
        } else {
            f.evict(2, 2);
            Included(key(2))
        };
        f.mock.clear_read_rows_calls().await;
        let gate = f.mock.pause_next_read_rows(None).await;
        let starts = f.cache().started_scans();
        let mut rows = f.open(1, 3, false, 0);
        if ready {
            assert_eq!(f.cache().started_scans(), starts);
            assert_eq!(next(&mut rows).await, 2);
            assert_eq!(f.cache().started_scans(), starts);
            assert!(futures::poll!(rows.next()).is_pending());
        }
        assert_eq!(f.cache().started_scans(), starts + 1);
        gate.wait_for_arrival().await;
        gate.release();
        let expected: &[u8] = if ready { &[3] } else { &[2, 3] };
        assert_eq!(collect(rows).await, expected);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].row_ranges, [row_range(start, Included(key(3)))]);
    }
}

#[tokio::test]
async fn a_leading_proof_allows_the_wire_to_open_while_a_joined_point_is_pending() {
    let f = Fixture::new([2, 3]).await;
    assert_eq!(f.read(1, 2, false, 0).await, [2]);
    f.evict(2, 2);
    f.mock.clear_read_rows_calls().await;
    let mut policy = Policy::immutable(Projection::All);
    policy.retention = Some(2);
    policy.overrides.insert(key(2), policy.facts.clone());
    let open = |lo, hi| {
        f.cache().read(
            &f.client,
            TABLE,
            f.request(lo, hi, false, 0),
            policy.clone(),
        )
    };
    let point = f.mock.pause_next_read_rows(None).await;
    let narrow = open(2, 2);
    point.wait_for_arrival().await;
    let suffix = f.mock.pause_next_read_rows(None).await;
    let starts = f.cache().started_scans();
    let wide = open(1, 3);
    assert_eq!(f.cache().started_scans(), starts + 1);
    suffix.wait_for_arrival().await;
    drop(narrow);
    suffix.release();
    point.release();
    assert_eq!(collect(wide).await, [2, 3]);
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1].row_ranges,
        [row_range(Excluded(key(2)), Included(key(3)))]
    );
}

#[tokio::test]
async fn a_ready_wire_result_does_not_walk_the_suffix() {
    let end = u8::try_from(PREFIX_FACTS + 8).unwrap();
    let f = Fixture::new(1..=end).await;
    let mut policy = Policy::immutable(Projection::All);
    policy.overrides.insert(key(1), policy.facts.clone());
    policy.retention = Some(2);
    policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
    let open = |lo, hi| {
        f.cache().read(
            &f.client,
            TABLE,
            f.request(lo, hi, false, 0),
            policy.clone(),
        )
    };
    collect(open(2, end)).await;
    f.mock.clear_read_rows_calls().await;
    let mut wide = open(1, end);
    // The narrow subscriber drives the first wire before the wide scan polls.
    assert_eq!(collect(open(1, 1)).await, [1]);
    assert_eq!(next(&mut wide).await, 1);
    f.evict(end, end);
    assert_eq!(collect(wide).await, (2..=end).collect::<Vec<_>>());
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].row_keys, [key(end)]);
}

#[tokio::test]
async fn explicit_empty_bounds_scan_to_the_ends_of_the_table() {
    let f = Fixture::new([1, 2, 3]).await;
    for reverse in [false, true] {
        let mut request = f.request(1, 3, reverse, 0);
        request.rows.as_mut().unwrap().row_ranges[0] =
            row_range(Excluded(Bytes::new()), Included(Bytes::new()));
        let actual = f.cache().read(
            &f.client,
            TABLE,
            request,
            Policy::immutable(Projection::All),
        );
        assert_eq!(
            collect(actual).await,
            if reverse { [3, 2, 1] } else { [1, 2, 3] }
        );
    }
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

// Two 4,000-byte bounds per hole: 64 holes fit in one request, 65 do not.
fn long(n: u8) -> Bytes {
    Bytes::from(vec![n; 4000])
}

impl Fixture {
    async fn warm_even_keys(&self, end: u8) {
        let mut warm = Vec::new();
        for n in (2..=end).step_by(2) {
            self.mock.insert_row(TABLE, long(n), [("v", key(n))]).await;
            warm.push(long(n).to_vec());
        }
        let points = self.client.build_multi_get_request(TABLE, warm, None);
        let rows = self.cache().read(
            &self.client,
            TABLE,
            points,
            Policy::immutable(Projection::All),
        );
        assert_eq!(
            rows.try_collect::<Vec<_>>().await.unwrap().len(),
            usize::from(end / 2)
        );
        self.mock.clear_read_rows_calls().await;
    }

    fn split_scan(&self, start: u8, tip: u8, policy: &Policy) -> Rows {
        let request = self.client.range_scan_request(
            TABLE,
            Included(long(start)),
            Included(long(tip)),
            0,
            false,
            None,
        );
        self.cache()
            .read(&self.client, TABLE, request, policy.clone())
    }
}

fn split_policy(tip: u8) -> Policy {
    let mut policy = Policy::immutable(Projection::All);
    policy.overrides.insert(long(tip), policy.facts.clone());
    policy.retention = Some(2);
    policy
}

#[tokio::test]
async fn a_split_refreshes_writer_progress_before_reading_the_active_key() {
    let f = Fixture::new([]).await;
    f.warm_even_keys(128).await;
    f.mock.insert_row(TABLE, long(140), [("v", key(140))]).await;
    let mut policy = split_policy(140);
    let stamp = Stamp::Bounded {
        observed: 90,
        required: 90,
    };
    policy.overrides.insert(
        long(140),
        Facts {
            row: stamp,
            gap: stamp,
        },
    );
    let mut warm = f.split_scan(140, 140, &policy);
    assert_eq!(warm.try_next().await.unwrap().unwrap().1[0].1, key(140));
    drop(warm);
    f.mock.clear_read_rows_calls().await;
    let sealed = Arc::new(AtomicBool::new(false));
    let progress = sealed.clone();
    let request = f.client.range_scan_request(
        TABLE,
        Included(long(1)),
        Included(long(140)),
        0,
        false,
        None,
    );
    let mut scan = f.cache().read_with_refresh(
        &f.client,
        TABLE,
        request,
        policy,
        Some(Arc::new(move |_, old| {
            if !progress.load(Ordering::Acquire) {
                return None;
            }
            let mut fresh = old.clone();
            fresh.overrides.clear();
            Some(fresh)
        })),
    );
    for n in (2..=128).step_by(2) {
        assert_eq!(scan.try_next().await.unwrap().unwrap().0, long(n));
    }
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
    f.mock.insert_row(TABLE, long(140), [("v", key(141))]).await;
    sealed.store(true, Ordering::Release);
    let final_row = scan.try_next().await.unwrap().unwrap();
    assert_eq!(final_row.0, long(140));
    assert_eq!(final_row.1[0].1, key(141));
    let mut tip = f.split_scan(140, 140, &Policy::immutable(Projection::All));
    assert_eq!(tip.try_next().await.unwrap().unwrap(), final_row);
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
}

#[tokio::test]
async fn a_scan_owns_a_pending_point_only_if_the_current_chunk_reaches_it() {
    for last_hit in [126, 128] {
        let f = Fixture::new([]).await;
        f.warm_even_keys(last_hit).await;
        f.mock.insert_row(TABLE, long(140), [("v", key(140))]).await;
        let policy = split_policy(140);
        let blocked = f.mock.pause_next_read_rows(None).await;
        let mut tip = f.split_scan(140, 140, &policy);
        blocked.wait_for_arrival().await;
        let mut wide = f.split_scan(1, 140, &policy);
        blocked.fail(Status::permission_denied("original tip"));
        assert_eq!(next_error(&mut tip).await.message(), "original tip");
        let mut fresh = f.split_scan(140, 140, &policy);
        assert_eq!(fresh.try_next().await.unwrap().unwrap().0, long(140));
        for n in (2..=last_hit).step_by(2) {
            assert_eq!(wide.try_next().await.unwrap().unwrap().0, long(n));
        }
        if last_hit == 126 {
            // The gap before 140 fits, so the scan already joined the failed read.
            assert_eq!(next_error(&mut wide).await.message(), "original tip");
            assert_eq!(f.mock.read_rows_calls().await.len(), 3);
        } else {
            assert_eq!(wide.try_next().await.unwrap().unwrap().0, long(140));
            assert!(wide.next().await.is_none());
            let calls = f.mock.read_rows_calls().await;
            assert_eq!(calls.len(), 4);
            assert_eq!(
                calls[3].row_ranges,
                [row_range(Excluded(long(128)), Excluded(long(140)))]
            );
        }
    }
}

#[tokio::test]
async fn a_chunk_with_no_matches_advances_over_interleaved_projection_gaps() {
    for reversed in [false, true] {
        let mut f = Fixture::new([]).await;
        f.client.cache = Some(Arc::new(Cache::with_limits(8 << 20, 128, 1024, 0)));
        let target = if reversed { 5 } else { 129 };
        f.mock
            .insert_row(TABLE, long(target), [("v", key(target))])
            .await;
        let projection = Projection::Columns(vec!["v".into()]);
        {
            let mut state = f.cache().shards[0].lock();
            for n in (2..=132).step_by(2) {
                let have = if n % 4 == 0 {
                    Projection::All
                } else {
                    projection.clone()
                };
                let scope = Scope {
                    table: TABLE.into(),
                    policy: Policy::immutable(have),
                    retry: Default::default(),
                    stats: Stats::default(),
                };
                state.resident.gap(&scope, Interval::point(long(n)));
            }
        }
        let request = f.client.range_scan_request(
            TABLE,
            Included(long(1)),
            Included(long(133)),
            1,
            reversed,
            None,
        );
        let policy = Policy::immutable(projection);
        let open = || {
            f.cache()
                .read(&f.client, TABLE, request.clone(), policy.clone())
        };
        f.mock.pause_next_read_rows(None).await.release();
        let second = f.mock.pause_next_read_rows(None).await;
        let mut rows = Box::pin(open().try_collect::<Vec<_>>());
        tokio::select! {
            _ = second.wait_for_arrival() => {}
            result = &mut rows => panic!("expected a pending second chunk: {result:?}"),
        }
        // No row has been published, so a new reader can still join and
        // finish the second request after the original driver cancels.
        let mut peer = open();
        let other = open();
        drop(rows);
        second.release();
        let actual = timeout(WAIT, other.try_collect::<Vec<_>>())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual.len(), 1);
        assert_eq!(actual[0].0, long(target));
        assert_eq!(peer.try_next().await.unwrap(), Some(actual[0].clone()));
        assert!(peer.next().await.is_none());
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].row_ranges.len(), 64);
        assert_eq!(calls[1].row_ranges.len(), 3);
        assert_eq!(calls[1].rows_limit, 1);
        let seam = if reversed {
            row_range(Excluded(long(4)), Excluded(long(6)))
        } else {
            row_range(Excluded(long(128)), Excluded(long(130)))
        };
        assert_eq!(calls[1].row_ranges[if reversed { 2 } else { 0 }], seam);
    }
}

#[tokio::test]
async fn split_pages_recheck_future_hits_but_keep_each_chunks_planned_rows() {
    for (reversed, gap) in [
        (false, Stamp::Immutable),
        (true, Stamp::Immutable),
        (false, Stamp::Volatile),
        (true, Stamp::Volatile),
    ] {
        let mut f = Fixture::new([]).await;
        f.client.cache = Some(Arc::new(Cache::with_limits(8 << 20, 128, 1024, 0)));
        f.warm_even_keys(132).await;
        let (last, future, boundary) = if reversed { (6, 4, 2) } else { (128, 130, 132) };
        let request = f.client.range_scan_request(
            TABLE,
            Included(long(1)),
            Included(long(133)),
            66,
            reversed,
            None,
        );
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(2);
        policy.facts.gap = gap;
        let mut scan = f.cache().read(&f.client, TABLE, request, policy);
        {
            let mut state = f.cache().shards[0].lock();
            for n in [last, future] {
                state.resident.evict_rows(TABLE, &long(n), &long(n));
            }
        }
        for i in 0..64 {
            let n = if reversed { 132 - i * 2 } else { 2 + i * 2 };
            assert_eq!(scan.try_next().await.unwrap().unwrap().0, long(n));
        }
        assert_eq!(f.mock.read_rows_calls().await.len(), 1);
        assert_eq!(scan.try_next().await.unwrap().unwrap().0, long(future));
        f.cache().shards[0]
            .lock()
            .resident
            .evict_rows(TABLE, &long(boundary), &long(boundary));
        assert_eq!(scan.try_next().await.unwrap().unwrap().0, long(boundary));
        assert!(scan.next().await.is_none());
        let requests = f.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].rows_limit, 2);
        let ranges = &requests[1].rows.as_ref().unwrap().row_ranges;
        assert_eq!(ranges.len(), 2);
        // The second hit alone cannot fill the page until the wire returns a row.
        assert_eq!(
            ranges[usize::from(reversed)],
            row_range(
                Excluded(long(last.min(boundary))),
                Excluded(long(last.max(boundary)))
            )
        );
    }
}

#[tokio::test]
async fn a_bounded_non_replayable_read_keeps_matches_after_eviction() {
    let f = Fixture::new([1, 3, 5]).await;
    f.read(1, 5, false, 0).await;
    f.mock.clear_read_rows_calls().await;
    let mut policy = Policy::immutable(Projection::All);
    policy.retention = Some(2);
    policy.facts.gap = Stamp::Volatile;
    let rows = f
        .cache()
        .read(&f.client, TABLE, f.request(1, 5, false, 3), policy);
    f.evict(5, 5);
    assert_eq!(collect(rows).await, [1, 3, 5]);
    let calls = f.mock.read_rows_calls().await;
    // A different replica may not have row 5. Only the intervening gaps need a read.
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].row_ranges,
        [
            row_range(Excluded(key(1)), Excluded(key(3))),
            row_range(Excluded(key(3)), Excluded(key(5)))
        ]
    );
}

#[tokio::test]
async fn split_scan_opens_and_advertises_the_tip_only_when_demand_reaches_it() {
    for narrow_first in [false, true] {
        let mut f = Fixture::new([]).await;
        f.client.cache = Some(Arc::new(Cache::with_limits(8 << 20, 128, 1024, 0)));
        let metrics = KvMetrics::new(&prometheus::Registry::new());
        f.client.metrics = Some(metrics.clone());
        f.warm_even_keys(128).await;
        f.mock.insert_row(TABLE, long(129), [("v", key(129))]).await;
        let mut policy = split_policy(129);
        policy.adjacent = Some(|a, b| a[0] == 128 && b[0] == 129);
        let open = |start| f.split_scan(start, 129, &policy);
        let mut scan = open(1);
        for expected in (2..=128).step_by(2) {
            assert_eq!(scan.next().await.unwrap().unwrap().0, long(expected));
        }
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].row_ranges.len(), 64);
        let last = f.mock.pause_next_read_rows(None).await;
        let mut next = Box::pin(scan.next());
        let mut narrow = if narrow_first {
            let narrow = open(129);
            last.wait_for_arrival().await;
            assert!(futures::poll!(&mut next).is_pending());
            narrow
        } else {
            tokio::select! {
                _ = last.wait_for_arrival() => (),
                row = &mut next => panic!("tip bypassed the held split: {row:?}"),
            }
            open(129)
        };
        assert!(futures::poll!(narrow.next()).is_pending());
        last.release();
        assert_eq!(narrow.next().await.unwrap().unwrap().0, long(129));
        assert_eq!(next.await.unwrap().unwrap().0, long(129));
        assert!(scan.next().await.is_none());
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
        assert_eq!(
            metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", "sealed", "split_read"])
                .get(),
            u64::from(!narrow_first)
        );
    }
}

#[tokio::test]
async fn overflow_abandons_a_point_joined_by_a_later_wire_split() {
    let mut f = Fixture::new([]).await;
    f.client.cache = Some(Arc::new(Cache::with_limits(8 << 20, 128, 1024, 0)));
    f.warm_even_keys(128).await;
    for n in 129..=131 {
        f.mock.insert_row(TABLE, long(n), [("v", key(n))]).await;
    }
    let policy = split_policy(140);
    let open = |start| f.split_scan(start, 140, &policy);
    let mut slow = open(1);
    let mut fast = open(1);
    for n in (2..=128).step_by(2) {
        for reader in [&mut fast, &mut slow] {
            assert_eq!(reader.try_next().await.unwrap().unwrap().0, long(n));
        }
    }
    let tip = f.mock.pause_next_read_rows(None).await;
    let mut narrow = open(140);
    tip.wait_for_arrival().await;
    assert_eq!(fast.try_next().await.unwrap().unwrap().0, long(129));
    for n in 130..=131 {
        assert_eq!(fast.try_next().await.unwrap().unwrap().0, long(n));
    }
    tip.fail(Status::permission_denied("tip denied"));
    for reader in [&mut narrow, &mut fast] {
        assert_eq!(next_error(reader).await.message(), "tip denied");
    }

    f.mock.insert_row(TABLE, long(140), [("v", key(140))]).await;
    assert_eq!(open(140).try_next().await.unwrap().unwrap().0, long(140));
    for n in 129..=130 {
        assert_eq!(slow.try_next().await.unwrap().unwrap().0, long(n));
    }
    f.mock.clear_read_rows_calls().await;
    f.cache().shards[0]
        .lock()
        .resident
        .evict_rows(TABLE, &long(131), &long(131));
    let request = f.client.range_scan_request(
        TABLE,
        Excluded(long(130)),
        Included(long(140)),
        0,
        false,
        None,
    );
    let mut peer = f.cache().read(&f.client, TABLE, request, policy);
    for reader in [&mut slow, &mut peer] {
        for n in [131, 140] {
            assert_eq!(reader.try_next().await.unwrap().unwrap().0, long(n));
        }
        assert!(reader.next().await.is_none());
    }
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn warm_continuations_preserve_the_first_read_event_across_overflow_and_wire_splits() {
    let mut f = Fixture::new([]).await;
    f.client.cache = Some(Arc::new(Cache::with_limits(8 << 20, 128, 1024, 0)));
    // Alternating rows and gaps fill a prefix. The next 66 holes require two wires.
    let prefix_end = u8::try_from(PREFIX_FACTS + 2).unwrap();
    let tip = prefix_end + 132;
    let policy = split_policy(tip);
    f.warm_even_keys(tip).await;
    let mut warm = f.split_scan(2, prefix_end, &policy);
    for n in (2..=prefix_end).step_by(2) {
        assert_eq!(warm.try_next().await.unwrap().unwrap().0, long(n));
    }
    assert!(warm.next().await.is_none());
    f.mock.clear_read_rows_calls().await;

    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let event = |name| {
        metrics
            .cache_events
            .with_label_values(&[TABLE, "scan", "sealed", name])
            .get()
    };
    let mut fast = f.split_scan(2, tip, &policy);
    let mut slow = f.split_scan(2, tip, &policy);
    for n in (2..=tip).step_by(2) {
        assert_eq!(fast.try_next().await.unwrap().unwrap().0, long(n));
    }
    assert!(fast.next().await.is_none());
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .flat_map(|call| &call.row_ranges)
            .cloned()
            .eq((prefix_end..tip)
                .step_by(2)
                .map(|n| row_range(Excluded(long(n)), Excluded(long(n + 2)))))
    );
    assert_eq!(event("hit"), u64::from(tip / 2));
    assert_eq!(event("overflow"), 1);
    assert_eq!(event("scan_read"), 1);
    assert_eq!(event("split_read"), 1);

    // The detached reader crosses several warm prefixes before its first miss.
    f.cache().shards[0]
        .lock()
        .resident
        .evict_rows(TABLE, &long(tip), &long(tip));
    for n in (2..=tip).step_by(2) {
        assert_eq!(slow.try_next().await.unwrap().unwrap().0, long(n));
    }
    assert!(slow.next().await.is_none());
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].row_keys, [long(tip)]);
    assert_eq!(event("resume_read"), 1);
    assert_eq!(event("scan_read"), 1);
    assert_eq!(event("split_read"), 1);
}

#[tokio::test]
async fn a_stale_only_burst_reads_through_the_first_unexamined_boundary() {
    for reversed in [false, true] {
        let (stale, live, cached) = if reversed { (9, 6, 3) } else { (1, 4, 7) };
        let f = Fixture::new([live, cached]).await;
        let expected = f.plain(1, 9, reversed, 1).await;
        f.read(cached, cached, false, 0).await;
        f.mock.clear_read_rows_calls().await;

        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(2);
        let mut scope = Scope {
            table: TABLE.into(),
            retry: Default::default(),
            policy,
            stats: Stats::default(),
        };
        // Both projection indexes start at the same stale boundary.
        scope.policy.facts.gap = Stamp::Through(1, 0);
        for projection in [Projection::All, Projection::Columns(vec!["v".into()])] {
            scope.policy.projection = projection;
            f.cache().shards[0]
                .lock()
                .resident
                .gap(&scope, Interval::point(key(stale)));
        }
        scope.policy.facts.gap = Stamp::Immutable;
        let mut request = f.request(1, 9, reversed, 0);
        request.filter = Some(BigTableClient::column_filter(&["v"]));
        let bounds = request
            .rows
            .take()
            .unwrap()
            .row_ranges
            .pop()
            .unwrap()
            .into();
        let query = Arc::new(Query {
            client: f.client.clone(),
            refresh: None,
            shard: 0,
            scope: Arc::new(scope),
            request,
        });
        let cursor = Cursor {
            bounds,
            left: Some(1),
        };
        let chunk = Chunk::read(&query, &cursor, "scan_read", 1);
        let mut plan = Plan::commit(query, cursor, None, "scan_read", false, chunk);
        let row = plan.pull(&Weak::new()).await.unwrap().unwrap();
        assert_eq!(row.key, key(expected[0]));
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].rows_limit, 1);
        assert_eq!(
            calls[0].row_ranges,
            [if reversed {
                row_range(Excluded(key(cached)), Included(key(stale)))
            } else {
                row_range(Included(key(stale)), Excluded(key(cached)))
            }]
        );
    }
}

#[tokio::test]
async fn empty_bursts_of_projected_omissions_reach_the_first_match_without_io() {
    for reversed in [false, true] {
        let end = u8::try_from(PREFIX_FACTS * 2 + 1).unwrap();
        let target = if reversed { 1 } else { end };
        let f = Fixture::new([target]).await;
        for k in (1..=end).filter(|k| *k != target) {
            f.mock.insert_row(TABLE, key(k), [("other", key(k))]).await;
        }
        let mut policy = Policy::immutable(Projection::All);
        policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
        let warm = f.cache().read(
            &f.client,
            TABLE,
            f.request(1, end, false, 0),
            policy.clone(),
        );
        assert_eq!(
            warm.try_collect::<Vec<_>>().await.unwrap().len(),
            usize::from(end)
        );
        f.mock.clear_read_rows_calls().await;
        policy.retention = Some(2);
        policy.projection = Projection::Columns(vec!["v".into()]);
        let mut request = f.request(1, end, reversed, 1);
        request.filter = Some(BigTableClient::column_filter(&["v"]));
        let rows = f.cache().read(&f.client, TABLE, request, policy);
        assert_eq!(collect(rows).await, [target]);
        assert!(f.mock.read_rows_calls().await.is_empty());
    }
}

#[tokio::test]
async fn lazy_pages_resume_at_the_gap_frontier_with_only_the_remaining_limit() {
    // A row and the gap following it each count as a fact.
    let prefix_rows = PREFIX_FACTS / 2;
    let end = u8::try_from(prefix_rows + 4).unwrap();
    let limit = i64::from(end) - 2;
    for reverse in [false, true] {
        let f = Fixture::new(1..=end).await;
        let expected = f.plain(1, end, reverse, limit).await;
        f.read(1, end, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        let last = expected[prefix_rows - 1];
        let hole = expected[prefix_rows];
        let suffix = expected[prefix_rows + 1];
        f.evict(hole, hole);
        let mut rows = f.open(1, end, reverse, limit);

        // The prefix owns its last row and the gap up to the hole, but not the
        // row beyond it. Evicting all three must leave exactly two point misses.
        f.evict(last.min(hole), last.max(hole));
        f.evict(suffix, suffix);
        for &k in &expected[..prefix_rows] {
            assert_eq!(next(&mut rows).await, k);
        }
        assert_eq!(f.cache().live_wires(), 0);
        assert_eq!(collect(rows).await, expected[prefix_rows..]);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].rows_limit, 2);
        assert_eq!(calls[0].reversed, reverse);
        assert_eq!(
            calls[0].row_ranges,
            [hole.min(suffix), hole.max(suffix)]
                .map(|k| row_range(Included(key(k)), Included(key(k))))
        );
    }
}

#[tokio::test]
async fn a_filtered_last_fact_keeps_a_cancelled_tip_out_of_the_warm_prefix() {
    let first = 100 - u8::try_from(PREFIX_FACTS).unwrap();
    let f = Fixture::new(first..99).await;
    f.mock
        .insert_row(TABLE, key(99), [("other", key(99))])
        .await;
    let mut policy = Fixture::active_policy(100, 100);
    policy.retention = Some(2);
    policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
    let warm = f.cache().read(
        &f.client,
        TABLE,
        f.request(first, 99, false, 0),
        policy.clone(),
    );
    assert_eq!(
        warm.map_ok(|(k, _, _)| k[0])
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
        (first..=99).collect::<Vec<_>>()
    );
    f.mock.clear_read_rows_calls().await;

    let gate = f.mock.pause_next_read_rows(None).await;
    let narrow = f.open_active(100, 100, 100);
    gate.wait_for_arrival().await;
    policy.projection = Projection::Columns(vec!["v".into()]);
    let mut wide = f
        .cache()
        .read(&f.client, TABLE, f.request(first, 100, false, 0), policy);
    drop(narrow);
    gate.wait_for_drop().await;
    for k in first..99 {
        assert_eq!(next(&mut wide).await, k);
    }
    drop(wide);
    assert_eq!(f.cache().live_wires(), 0);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn only_guaranteed_prefix_hits_reduce_the_wire_limit() {
    for reversed in [false, true] {
        let f = Fixture::new(1..=8).await;
        let expected = f.plain(1, 8, reversed, 4).await;
        let (lo, hi) = if reversed { (7, 8) } else { (1, 2) };
        f.read(lo, hi, false, 0).await;
        f.read(4, 4, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        assert_eq!(f.read(1, 8, reversed, 4).await, expected);
        let requests = f.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].rows_limit, 2);
    }
}

#[tokio::test]
async fn a_pending_interior_point_splits_the_hole_without_spending_the_limit() {
    for reversed in [false, true] {
        let f = Fixture::new([1, 3]).await;
        let gate = f.mock.pause_next_read_rows(None).await;
        let mut policy = Policy::immutable(Projection::All);
        policy.overrides.insert(key(2), policy.facts.clone());
        let narrow = f
            .cache()
            .read(&f.client, TABLE, f.request(2, 2, false, 0), policy.clone());
        gate.wait_for_arrival().await;
        let mut wide = f
            .cache()
            .read(&f.client, TABLE, f.request(1, 3, reversed, 2), policy);
        assert_eq!(next(&mut wide).await, if reversed { 3 } else { 1 });
        assert!(futures::poll!(wide.next()).is_pending());
        gate.release();
        assert!(collect(narrow).await.is_empty());
        assert_eq!(collect(wide).await, [if reversed { 1 } else { 3 }]);
        let requests = f.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].rows_limit, 2);
        assert_eq!(
            requests[1].rows.as_ref().unwrap().row_ranges,
            [
                row_range(Included(key(1)), Excluded(key(2))),
                row_range(Excluded(key(2)), Included(key(3))),
            ]
        );
    }
}

#[tokio::test]
async fn bitmap_intersection_keeps_planned_hits_when_the_other_leaf_evicts_them() {
    use crate::bigtable::client::bitmap_query::{BigTableBitmapSource, BitmapIndexSpec};
    use crate::tables::{BitmapSchema, transaction_bitmap_index};
    use roaring::RoaringBitmap;
    use sui_indexer_alt_framework_store_traits::CommitterWatermark;
    use sui_inverted_index::{
        BitmapBucketSource, BitmapLiteral, BitmapQuery, BitmapTerm, IndexDimension,
        ScanDirection::Ascending, SkipPolicy, WatermarkPacing, Watermarked, encode_dimension_key,
    };

    let f = Fixture::new([]).await;
    let spec = BitmapIndexSpec::tx(BitmapSchema::V2);
    let range = spec.bucket_size..6 * spec.bucket_size;
    let sender = encode_dimension_key(IndexDimension::Sender, &[0x11; 32]);
    let object = encode_dimension_key(IndexDimension::AffectedObject, &[0x22; 32]);
    let key = |dimension: &[u8], bucket| {
        Bytes::from(transaction_bitmap_index::encode_row_key(
            BitmapSchema::V2,
            dimension,
            bucket,
        ))
    };
    for (dimension, bit) in [(&sender, 1), (&object, 2)] {
        let mut value = Vec::new();
        RoaringBitmap::from_iter([bit])
            .serialize_into(&mut value)
            .unwrap();
        let value = Bytes::from(value);
        for bucket in 1..=5 {
            f.mock
                .insert_row(
                    spec.table_name,
                    key(dimension, bucket),
                    [(spec.bitmap_column, value.clone())],
                )
                .await;
        }
    }
    let query = BitmapQuery::new(vec![
        BitmapTerm::new(vec![
            BitmapLiteral::include(sender.clone()).unwrap(),
            BitmapLiteral::include(object.clone()).unwrap(),
        ])
        .unwrap(),
    ])
    .unwrap();
    let evaluate = |source: BigTableBitmapSource| {
        source
            .eval_bitmap_query_stream(
                query.clone(),
                range.clone(),
                Ascending,
                20,
                SkipPolicy::DRAIN_ONLY,
                WatermarkPacing {
                    min_buckets: 0,
                    emit_held_at_end: true,
                },
                |_| {},
            )
            .try_collect::<Vec<_>>()
    };
    let mut client = f.client.clone().with_cache_progress(move |_| {
        Some(CommitterWatermark {
            tx_hi: 7 * spec.bucket_size,
            checkpoint_hi_inclusive: 0,
            epoch_hi_inclusive: 0,
            timestamp_ms_hi_inclusive: 0,
        })
    });
    client.cache = None;
    let expected = evaluate(BigTableBitmapSource::new(client.clone(), spec))
        .await
        .unwrap();
    assert!(
        expected
            .iter()
            .all(|item| matches!(item, Watermarked::Watermark(_)))
    );
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);

    let cache = Arc::new(Cache::sharded(1 << 20, 1));
    client.cache = Some(cache.clone());
    let source = BigTableBitmapSource::new(client, spec);
    let warm = source
        .scan_bucket_stream(sender.clone(), range.clone(), Ascending)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert!(warm.iter().map(|(bucket, _)| *bucket).eq(1..=5));
    cache.shards[0].lock().resident.limit_to_current_weight();
    f.mock.clear_read_rows_calls().await;
    assert_eq!(evaluate(source).await.unwrap(), expected);
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .row_keys
            .iter()
            .cloned()
            .eq((1..=5).map(|bucket| key(&object, bucket)))
    );
}

#[tokio::test]
async fn a_full_shard_admits_misses_without_rereading_planned_hits() {
    for reverse in [false, true] {
        for alternating in [false, true] {
            let end = if alternating { 10 } else { 6 };
            let f = Fixture::new(1..=end).await;
            let request = f.request(1, end, reverse, 0);
            let plain = f
                .client
                .clone()
                .timestamped_read_rows_stream(request.clone(), TABLE)
                .await
                .unwrap();
            let expected = collect(plain.boxed()).await;
            assert_eq!(f.mock.read_rows_requests().await.len(), 1);

            // The oldest row is the first planned hit, directly after the first miss.
            let mut policy = Policy::immutable(Projection::All);
            policy.retention = Some(2);
            policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
            for &k in expected
                .iter()
                .skip(1)
                .step_by(if alternating { 2 } else { 1 })
            {
                assert_eq!(f.read(k, k, reverse, 0).await, [k]);
            }
            f.cache().shards[0]
                .lock()
                .resident
                .limit_to_current_weight();
            f.mock.clear_read_rows_calls().await;
            let scan = f.cache().read(&f.client, TABLE, request, policy);
            assert_eq!(collect(scan).await, expected);
            let calls = f.mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            let misses =
                expected
                    .iter()
                    .copied()
                    .step_by(if alternating { 2 } else { expected.len() });
            assert_eq!(
                calls[0].row_keys,
                misses.clone().map(key).collect::<Vec<_>>()
            );

            // The misses fit together only if publication can evict planned hits.
            for k in misses {
                assert_eq!(f.read(k, k, reverse, 0).await, [k]);
            }
            assert_eq!(f.mock.read_rows_calls().await.len(), 1);
        }
    }
}

#[tokio::test]
async fn mixed_scans_can_replace_unrelated_rows_on_a_full_shard() {
    for reverse in [false, true] {
        for unrelated_oldest in [true, false] {
            let f = Fixture::new(1..=6).await;
            let tip = if reverse { 6 } else { 2 };
            let history = if reverse { 2..=5 } else { 3..=6 };
            if unrelated_oldest {
                f.read(1, 1, false, 0).await;
            }
            for k in history {
                f.read(k, k, false, 0).await;
            }
            if !unrelated_oldest {
                f.read(1, 1, false, 0).await;
            }
            f.cache().shards[0]
                .lock()
                .resident
                .limit_to_current_weight();
            let mut policy = Policy::immutable(Projection::All);
            policy.retention = Some(2);
            policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
            let active = Stamp::Bounded {
                observed: 100,
                required: 100,
            };
            policy.overrides.insert(
                key(tip),
                Facts {
                    row: active,
                    gap: active,
                },
            );
            let mut expected = vec![2, 3, 4, 5, 6];
            if reverse {
                expected.reverse();
            }
            // The leading miss can evict an unread hit. The current drain owns
            // that row, but the next drain has to fetch it again.
            let scan = || {
                f.cache().read(
                    &f.client,
                    TABLE,
                    f.request(2, 6, reverse, 0),
                    policy.clone(),
                )
            };
            f.mock.clear_read_rows_calls().await;
            assert_eq!(collect(scan()).await, expected);
            let calls = f.mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].row_keys, [key(tip)]);

            f.mock.clear_read_rows_calls().await;
            assert_eq!(collect(scan()).await, expected);
            let calls = f.mock.read_rows_calls().await;
            if unrelated_oldest {
                assert!(calls.is_empty());
            } else {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].row_keys, [key(if reverse { 2 } else { 3 })]);
            }
        }
    }
}

#[tokio::test]
async fn second_chances_protect_consumed_rows_but_not_an_abandoned_suffix() {
    for reverse in [false, true] {
        for drain in [false, true] {
            let f = Fixture::new(1..=5).await;
            let (first, last) = if reverse { (3, 1) } else { (1, 3) };
            // The two ends of the scan are the oldest eviction candidates.
            for k in [first, last, 2, 4] {
                f.read(k, k, false, 0).await;
            }
            f.cache().shards[0]
                .lock()
                .resident
                .limit_to_current_weight();
            let mut policy = Policy::immutable(Projection::All);
            policy.retention = Some(2);
            policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
            let mut rows = f
                .cache()
                .read(&f.client, TABLE, f.request(1, 3, reverse, 0), policy);
            assert_eq!(next(&mut rows).await, first);
            if drain {
                assert_eq!(collect(rows).await, [2, last]);
            } else {
                drop(rows);
            }
            f.read(5, 5, false, 0).await;
            f.mock.clear_read_rows_calls().await;
            assert_eq!(f.read(first, first, false, 0).await, [first]);
            assert_eq!(f.read(last, last, false, 0).await, [last]);
            let calls = f.mock.read_rows_calls().await;
            if drain {
                assert!(calls.is_empty());
            } else {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].row_keys, [key(last)]);
            }
        }
    }
}

#[tokio::test]
async fn a_gap_or_projected_omission_gets_a_second_chance_only_when_consumed() {
    for omission in [false, true] {
        for consume in [false, true] {
            let f = Fixture::new(if omission { 1..=4 } else { 2..=4 }).await;
            for k in 1..=3 {
                f.read(k, k, false, 0).await;
            }
            f.cache().shards[0]
                .lock()
                .resident
                .limit_to_current_weight();
            let proof = if omission {
                let mut request = f.request(1, 1, false, 0);
                request.filter = Some(BigTableClient::column_filter(&["absent"]));
                let mut policy = Policy::immutable(Projection::Columns(vec!["absent".into()]));
                policy.retention = Some(2);
                f.cache().read(&f.client, TABLE, request, policy)
            } else {
                f.open(1, 1, false, 0)
            };
            if consume {
                assert!(collect(proof).await.is_empty());
            } else {
                drop(proof);
            }
            f.read(4, 4, false, 0).await;
            f.mock.clear_read_rows_calls().await;
            let expected = if omission { vec![1] } else { vec![] };
            assert_eq!(f.read(1, 1, false, 0).await, expected);
            assert_eq!(f.mock.read_rows_calls().await.len(), usize::from(!consume));
        }
    }
}

#[tokio::test]
async fn planned_hits_survive_gap_publication_and_unrelated_reads_on_a_full_shard() {
    for read_unrelated in [false, true] {
        let f = Fixture::new(2..=7).await;
        for k in 2..=6 {
            assert_eq!(f.read(k, k, false, 0).await, [k]);
        }
        f.cache().shards[0]
            .lock()
            .resident
            .limit_to_current_weight();
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(2);
        policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
        f.mock.clear_read_rows_calls().await;
        let start = if read_unrelated { 2 } else { 1 };
        let scan = f
            .cache()
            .read(&f.client, TABLE, f.request(start, 6, false, 0), policy);
        if read_unrelated {
            assert_eq!(f.read(7, 7, false, 0).await, [7]);
        }
        assert_eq!(collect(scan).await, [2, 3, 4, 5, 6]);
        if read_unrelated {
            assert_eq!(f.read(7, 7, false, 0).await, [7]);
        } else {
            assert!(f.read(1, 1, false, 0).await.is_empty());
        }
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        if read_unrelated {
            assert_eq!(calls[0].row_keys, [key(7)]);
        } else {
            assert!(calls[0].row_keys.is_empty());
        }
    }
}

#[tokio::test]
async fn dense_scans_spend_their_resident_budget_only_on_rows() {
    let f = Fixture::new(1..=5).await;
    for k in 1..=5 {
        f.read(k, k, false, 0).await;
    }
    let weight = || f.cache().shards[0].lock().resident.weight();
    let rows_only = weight();
    f.cache().shards[0].lock().resident.clear();
    let mut policy = Policy::immutable(Projection::All);
    policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
    let rows = f
        .cache()
        .read(&f.client, TABLE, f.request(1, 5, false, 0), policy);
    assert_eq!(collect(rows).await, [1, 2, 3, 4, 5]);
    assert_eq!(weight(), rows_only);
}

#[tokio::test]
async fn a_closed_hole_delivers_the_following_hit_before_a_later_failure() {
    for reversed in [false, true] {
        let f = Fixture::new(1..=5).await;
        f.read(1, 5, false, 0).await;
        f.evict(3, 3);
        f.evict(5, 5);
        let gate = f.mock.pause_next_read_rows(Some(1)).await;
        let mut rows = f.cache().read(
            &f.client,
            TABLE,
            f.request(1, 5, reversed, 0),
            Policy::immutable(Projection::All),
        );
        f.evict(4, 4);
        gate.wait_for_arrival().await;
        gate.fail(Status::permission_denied("later interval"));
        let expected: &[u8] = if reversed { &[5, 4] } else { &[1, 2, 3, 4] };
        for &k in expected {
            assert_eq!(next(&mut rows).await, k);
        }
        assert_eq!(next_error(&mut rows).await.message(), "later interval");
    }
}

#[tokio::test]
async fn adjacent_hit_finishes_a_page_without_waiting_for_another_wire_row() {
    for reverse in [false, true] {
        let f = Fixture::new(1..=5).await;
        for k in [1, 3, 5] {
            f.read(k, k, false, 0).await;
        }
        let gate = f.mock.pause_next_read_rows(Some(1)).await;
        let mut policy = Policy::immutable(Projection::All);
        policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
        let mut rows = f
            .cache()
            .read(&f.client, TABLE, f.request(1, 5, reverse, 3), policy);
        assert_eq!(next(&mut rows).await, if reverse { 5 } else { 1 });
        assert_eq!(next(&mut rows).await, if reverse { 4 } else { 2 });
        gate.wait_for_arrival().await;
        gate.fail(Status::permission_denied("unneeded tail"));
        assert_eq!(next(&mut rows).await, 3);
        assert!(rows.next().await.is_none());
    }
}

#[tokio::test]
async fn idle_opener_keeps_its_prefix_but_not_the_overflowed_source() {
    let f = Fixture::new(1..=5).await;
    let gate = f.mock.pause_next_read_rows(None).await;
    let mut slow = f.open(1, 5, false, 0);
    gate.wait_for_arrival().await;
    let mut active = f.open(1, 5, false, 0);
    assert!(futures::poll!(active.next()).is_pending());
    gate.release();
    for k in 1..=3 {
        assert_eq!(next(&mut active).await, k);
    }
    drop(active);
    assert_eq!(f.cache().live_wires(), 0);
    f.cache().shards[0].lock().resident.clear();
    assert_eq!(next(&mut slow).await, 1);
    assert_eq!(next(&mut slow).await, 2);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
    assert_eq!(collect(slow).await, [3, 4, 5]);
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
}

#[tokio::test]
async fn a_limit_one_scan_certifies_the_missing_tip_only_if_it_crossed_it() {
    for reverse in [false, true] {
        let f = Fixture::new([95]).await;
        let page = f.cache().read(
            &f.client,
            TABLE,
            f.request(90, 100, reverse, 1),
            Fixture::active_policy(90, 80),
        );
        assert_eq!(collect(page).await, [95]);
        f.mock
            .insert_row_at(TABLE, key(100), [("v", key(100))], 100_000)
            .await;

        // Descending saw past the tip at 90. Ascending truncated before it.
        let historical = collect(f.open_active(100, 100, 90)).await;
        if reverse {
            assert!(historical.is_empty());
        } else {
            assert_eq!(historical, [100]);
        }
        assert_eq!(collect(f.open_active(100, 100, 91)).await, [100]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn cancellation_and_error_before_the_tip_leave_its_absence_unproven() {
    for cancel in [false, true] {
        let f = Fixture::new([95]).await;
        let gate = f.mock.pause_next_read_rows(Some(1)).await;
        let mut rows = f.open_active(90, 90, 90);
        assert_eq!(next(&mut rows).await, 95);
        gate.wait_for_arrival().await;
        if cancel {
            drop(rows);
            gate.wait_for_drop().await;
        } else {
            gate.fail(Status::permission_denied("incomplete scan"));
            assert_eq!(next_error(&mut rows).await.message(), "incomplete scan");
        }
        f.mock
            .insert_row_at(TABLE, key(100), [("v", key(100))], 100_000)
            .await;
        assert_eq!(collect(f.open_active(100, 100, 90)).await, [100]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn an_absent_tip_releases_the_exhausted_wire_before_the_wide_reader_resumes() {
    let f = Fixture::new([95]).await;
    let body = f.mock.pause_next_read_rows(Some(1)).await;
    let wide = f.active_scan(95, 100, 100, true);
    body.wait_for_arrival().await;
    assert!(collect(f.open_active(100, 100, 100)).await.is_empty());
    body.wait_for_drop().await;
    assert_eq!(collect(wide).await, [95]);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn incompatible_scans_do_not_join_a_pending_first_item() {
    for (reverse, limit, projected) in [(true, 2, false), (false, 3, false), (false, 2, true)] {
        let f = Fixture::new(1..=4).await;
        let expected = f.plain(1, 4, reverse, limit).await;
        let gate = f.mock.pause_next_read_rows(None).await;
        let held = if projected {
            let request = f.client.range_scan_request(
                TABLE,
                Included(key(1)),
                Included(key(4)),
                2,
                false,
                Some(BigTableClient::column_filter(&["absent"])),
            );
            let mut policy = Policy::immutable(Projection::Columns(vec!["absent".into()]));
            policy.retention = Some(2);
            f.cache().read(&f.client, TABLE, request, policy)
        } else {
            f.open(1, 4, false, 2)
        };
        gate.wait_for_arrival().await;
        assert_eq!(
            timeout(WAIT, f.read(1, 4, reverse, limit)).await.unwrap(),
            expected
        );
        gate.release();
        assert_eq!(
            collect(held).await,
            if projected { vec![] } else { vec![1, 2] }
        );
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn identical_scans_join_a_pending_first_item() {
    let f = Fixture::new(1..=5).await;
    let body = f.mock.pause_next_read_rows(Some(0)).await;
    let mut slow = f.open(1, 5, false, 0);
    body.wait_for_arrival().await;
    assert!(futures::poll!(slow.next()).is_pending());
    let mut fast = f.open(1, 5, false, 0);
    body.release();
    assert_eq!(next(&mut fast).await, 1);
    assert_eq!(next(&mut slow).await, 1);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn stronger_scan_cannot_inherit_a_historical_hot_hit() {
    let f = Fixture::new([1, 100]).await;
    assert_eq!(collect(f.open_active(100, 90, 90)).await, [100]);
    f.mock
        .insert_row_at(TABLE, key(100), [("v", key(95))], 101_000)
        .await;
    f.mock.clear_read_rows_calls().await;

    let history = f.mock.pause_next_read_rows(None).await;
    let historical = f.open_active(1, 100, 90);
    history.wait_for_arrival().await;
    assert_eq!(
        f.mock.read_rows_calls().await[0].row_ranges,
        [row_range(Included(key(1)), Excluded(key(100)))]
    );
    let mut current = f.open_active(1, 100, 100);
    history.release();
    assert_eq!(collect(historical).await, [1, 100]);
    assert_eq!(next(&mut current).await, 1);
    assert_eq!(
        current.try_next().await.unwrap().unwrap(),
        (key(100), vec![(Bytes::from_static(b"v"), key(95))], 101_000)
    );
    assert!(current.next().await.is_none());
}

#[tokio::test]
async fn history_opens_while_a_joined_tip_is_pending() {
    let mut f = Fixture::new(99..=100).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let received = metrics
        .cache_wire_bytes
        .with_label_values(&[TABLE, "scan", "sealed", "response"]);
    let tip = f.mock.pause_next_read_rows(None).await;
    let narrow = f.active_scan(100, 100, 100, true);
    tip.wait_for_arrival().await;

    let history = f.mock.pause_next_read_rows(Some(1)).await;
    let mut wide = f.active_scan(99, 100, 100, true);
    drop(narrow);
    assert!(futures::poll!(wide.next()).is_pending());
    history.wait_for_arrival().await;
    history.release();
    assert!(futures::poll!(wide.next()).is_pending());
    tip.release();
    assert_eq!(next(&mut wide).await, 100);
    assert_eq!(received.get(), 0);
    assert_eq!(next(&mut wide).await, 99);
    assert!(received.get() > 0);
    assert!(wide.next().await.is_none());
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[1].reversed);
    assert_eq!(
        requests[1].rows.as_ref().unwrap().row_ranges,
        [row_range(Included(key(99)), Excluded(key(100)))]
    );
}

#[tokio::test]
async fn leading_refresh_failure_preempts_stalled_history_headers() {
    let f = Fixture::new(95..=100).await;
    let tip = f.mock.pause_next_read_rows(None).await;
    let narrow = f.open_active(100, 100, 100);
    tip.wait_for_arrival().await;
    let history = f.mock.pause_next_read_rows(None).await;
    let policy = Fixture::active_policy(100, 100);
    let mut wide = f
        .cache()
        .read(&f.client, TABLE, f.request(95, 100, true, 0), policy);
    history.wait_for_arrival().await;
    drop(narrow);
    tip.fail(Status::permission_denied("tip denied"));
    let error = next_error(&mut wide).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert_eq!(error.message(), "tip denied");
    history.wait_for_drop().await;
}

#[tokio::test]
async fn retry_configuration_limits_pending_joins_but_not_resident_hits() {
    for points in [false, true] {
        let f = Fixture::new([1, 2]).await;
        let other = f.client.clone().with_read_rows_retry(ReadRowsRetryConfig {
            gap_timeout: WAIT,
            max_attempts: 2,
        });
        let open = |client: &BigTableClient| {
            let request = if points {
                client.build_multi_get_request(TABLE, vec![vec![1], vec![2]], None)
            } else {
                f.request(1, 2, false, 0)
            };
            f.cache()
                .read(client, TABLE, request, Policy::immutable(Projection::All))
        };
        let held = f.mock.pause_next_read_rows(None).await;
        let first = open(&f.client);
        held.wait_for_arrival().await;
        let second = open(&other);
        assert_eq!(collect(second).await, [1, 2]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
        held.release();
        assert_eq!(collect(first).await, [1, 2]);
        assert_eq!(collect(open(&other)).await, [1, 2]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn cached_prefix_precedes_a_joined_hot_header_failure() {
    let f = Fixture::new(95..=100).await;
    assert_eq!(f.read(95, 99, false, 0).await, [95, 96, 97, 98, 99]);
    f.mock.clear_read_rows_calls().await;

    let headers = f.mock.pause_next_read_rows(None).await;
    let narrow = f.open_active(100, 100, 100);
    headers.wait_for_arrival().await;
    let mut wide = f.open_active(95, 100, 100);
    for k in 95..=99 {
        assert_eq!(next(&mut wide).await, k);
    }
    assert!(futures::poll!(wide.next()).is_pending());
    drop(narrow);
    headers.fail(Status::permission_denied("hot headers failed"));
    let error = next_error(&mut wide).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert_eq!(error.message(), "hot headers failed");
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn a_shared_scan_does_not_inherit_a_later_failure_for_an_evicted_hit() {
    for point in [false, true] {
        let f = Fixture::new([3]).await;
        f.read(3, 3, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(2);
        policy.share_singletons = true;
        let open = || {
            f.cache()
                .read(&f.client, TABLE, f.request(1, 3, false, 0), policy.clone())
        };

        let prefix = f.mock.pause_next_read_rows(None).await;
        let first = open();
        prefix.wait_for_arrival().await;
        f.evict(3, 3);
        let gate = f.mock.pause_next_read_rows(None).await;
        let mut narrow = if point {
            let request = f
                .client
                .build_multi_get_request(TABLE, vec![key(3).to_vec()], None);
            f.cache().read(
                &f.client,
                TABLE,
                request,
                Policy::immutable(Projection::All),
            )
        } else {
            f.open(3, 3, false, 0)
        };
        gate.wait_for_arrival().await;
        let peer = open();
        gate.fail(Status::permission_denied("later read denied"));
        prefix.release();
        assert_eq!(collect(peer).await, [3]);
        assert_eq!(next_error(&mut narrow).await.message(), "later read denied");
        assert_eq!(collect(first).await, [3]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
        assert_eq!(f.cache().registrations(), (0, 0));
    }
}

#[tokio::test]
async fn physical_freshness_tracks_uncovered_intervals_not_the_logical_scan() {
    for warm_tip in [true, false] {
        let mut f = Fixture::new(95..=100).await;
        let metrics = KvMetrics::new(&prometheus::Registry::new());
        f.client.metrics = Some(metrics.clone());
        if warm_tip {
            assert_eq!(collect(f.open_active(100, 100, 100)).await, [100]);
        } else {
            f.read(95, 99, false, 0).await;
        }
        assert_eq!(
            collect(f.open_active(95, 100, 100)).await,
            [95, 96, 97, 98, 99, 100]
        );
        let hits = |freshness| {
            metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", freshness, "hit"])
                .get()
        };
        assert_eq!(
            (hits("active"), hits("sealed")),
            if warm_tip { (1, 0) } else { (0, 5) }
        );
        for freshness in ["active", "sealed"] {
            let physical = metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", freshness, "physical"]);
            assert_eq!(physical.get(), 1, "{freshness} with warm_tip={warm_tip}");
            assert!(
                metrics
                    .cache_bytes
                    .with_label_values(&[TABLE, "scan", freshness, "resident"])
                    .get()
                    > 0.0
            );
        }
    }
}

#[tokio::test]
async fn a_mixed_scan_attributes_oversized_rows_and_evicted_hits_to_history() {
    let mut f = Fixture::new(99..=100).await;
    f.mock
        .insert_row_at(
            TABLE,
            key(98),
            [("v", Bytes::from(vec![0; 1 << 20]))],
            98_000,
        )
        .await;
    f.read(99, 99, false, 0).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let scan = f.open_active(98, 100, 100);
    f.evict(99, 99);
    assert_eq!(
        scan.map_ok(|(key, _, _)| key[0])
            .try_collect::<Vec<_>>()
            .await
            .unwrap(),
        [98, 99, 100]
    );
    let counts = |freshness| {
        ["oversized", "hit"].map(|event| {
            metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", freshness, event])
                .get()
        })
    };
    assert_eq!(counts("sealed"), [1, 1]);
    assert_eq!(counts("active"), [0, 0]);
}

#[tokio::test]
async fn a_retry_past_the_active_key_counts_only_sealed_traffic() {
    let mut f = Fixture::new(95..=100).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    f.client = f.client.clone().with_read_rows_retry(ReadRowsRetryConfig {
        gap_timeout: WAIT,
        max_attempts: 2,
    });
    f.mock
        .interrupt_next_read_rows(ReadRowsInterruption {
            after_rows: 1,
            fault: ReadRowsFault::Fail(Status::unavailable("tip delivered")),
        })
        .await;
    assert_eq!(
        collect(f.active_scan(95, 100, 100, true)).await,
        [100, 99, 98, 97, 96, 95]
    );
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 2);
    for (i, freshness) in ["active", "sealed"].into_iter().enumerate() {
        assert_eq!(
            metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", freshness, "physical"])
                .get(),
            1
        );
        let bytes = |direction| {
            metrics
                .cache_wire_bytes
                .with_label_values(&[TABLE, "scan", freshness, direction])
                .get()
        };
        assert_eq!(
            bytes("request"),
            prost::Message::encoded_len(&requests[i]) as u64
        );
        assert!(bytes("response") > 0);
    }
}

// The slow reader's next poll must resume at (2, hi]. Only hi is cold.
async fn detached_after_two(f: &Fixture, hi: u8) -> Rows {
    assert_eq!(
        f.read(1, hi - 1, false, 0).await,
        (1..hi).collect::<Vec<_>>()
    );
    let starts = f.cache().started_scans();
    let mut slow = f.open(1, hi, false, 0);
    let mut fast = f.open(1, hi, false, 0);
    for k in 1..=3 {
        assert_eq!(next(&mut fast).await, k);
    }
    drop(fast);
    assert_eq!(f.cache().live_wires(), 0);
    assert_eq!(f.cache().started_scans(), starts);
    assert_eq!(next(&mut slow).await, 1);
    assert_eq!(next(&mut slow).await, 2);
    f.mock.clear_read_rows_calls().await;
    slow
}

#[tokio::test]
async fn a_fully_covered_resume_needs_no_registration_even_under_pressure() {
    let mut f = Fixture::new(1..=6).await;
    f.client.cache = Some(Arc::new(Cache::with_limits(1 << 20, 1, 1, 0)));
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let slow = detached_after_two(&f, 5).await;
    assert_eq!(f.read(4, 5, false, 0).await, [4, 5]);
    let gate = f.mock.pause_next_read_rows(None).await;
    let _held = f.open(6, 6, false, 0);
    gate.wait_for_arrival().await;
    assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 1);
    assert_eq!(collect(slow).await, [3, 4, 5]);
    let event = |name| {
        metrics
            .cache_events
            .with_label_values(&[TABLE, "scan", "sealed", name])
            .get()
    };
    assert_eq!(event("resume"), 1);
    assert_eq!(event("unregistered"), 0);
    assert_eq!(event("resume_read"), 0);
    gate.release();
}

#[tokio::test]
async fn overflowed_replay_does_not_keep_a_stalled_suffix_open() {
    let f = Fixture::new(1..=7).await;
    let mut slow = detached_after_two(&f, 7).await;
    let headers = f.mock.pause_next_read_rows(None).await;
    let mut fast = f.after_two(7);
    assert_eq!(next(&mut slow).await, 3);
    for k in 3..=6 {
        assert_eq!(next(&mut fast).await, k);
    }
    assert!(futures::poll!(fast.next()).is_pending());
    headers.wait_for_arrival().await;
    drop(fast);
    headers.wait_for_drop().await;
    assert_eq!(f.cache().live_wires(), 0);
    for k in 4..=5 {
        assert_eq!(next(&mut slow).await, k);
    }
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);

    let resumed = f.mock.pause_next_read_rows(None).await;
    assert_eq!(next(&mut slow).await, 6);
    assert!(futures::poll!(slow.next()).is_pending());
    resumed.wait_for_arrival().await;
    resumed.release();
    assert_eq!(collect(slow).await, [7]);
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
}

#[tokio::test]
async fn initial_and_resumed_readers_share_a_ready_prefix_and_a_suffix_failure() {
    for resume in [false, true] {
        let f = Fixture::new(1..=5).await;
        let driver = if resume {
            Some(detached_after_two(&f, 5).await)
        } else {
            assert_eq!(f.read(3, 4, false, 0).await, [3, 4]);
            f.mock.clear_read_rows_calls().await;
            None
        };
        let headers = f.mock.pause_next_read_rows(None).await;
        let mut initial = if resume {
            f.after_two(5)
        } else {
            f.open(3, 5, false, 0)
        };
        let mut driver = driver.unwrap_or_else(|| f.open(3, 5, false, 0));
        f.evict(4, 4);
        let starts = f.cache().started_scans();
        for k in 3..=4 {
            assert_eq!(next(&mut driver).await, k);
        }
        assert_eq!(f.cache().started_scans(), starts);
        assert!(futures::poll!(driver.next()).is_pending());
        headers.wait_for_arrival().await;
        headers.fail(Status::permission_denied("suffix denied"));
        let error = next_error(&mut driver).await;
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        assert_eq!(error.message(), "suffix denied");

        // The full buffer is entitled to the terminal status, even after eviction.
        f.cache().shards[0].lock().resident.clear();
        for k in 3..=4 {
            assert_eq!(next(&mut initial).await, k);
        }
        let error = next_error(&mut initial).await;
        assert_eq!(error.code(), tonic::Code::PermissionDenied);
        assert_eq!(error.message(), "suffix denied");
        assert_eq!(f.mock.read_rows_calls().await.len(), 1);
    }
}

#[tokio::test]
async fn detached_initial_reader_releases_held_suffix_when_the_resumed_driver_cancels() {
    let f = Fixture::new(1..=6).await;
    let mut driver = detached_after_two(&f, 6).await;
    let headers = f.mock.pause_next_read_rows(None).await;
    let mut initial = f.after_two(6);
    for k in 3..=5 {
        assert_eq!(next(&mut driver).await, k);
    }
    assert!(futures::poll!(driver.next()).is_pending());
    headers.wait_for_arrival().await;
    drop(driver);
    assert_eq!(f.cache().live_wires(), 0);
    headers.wait_for_drop().await;
    f.cache().shards[0].lock().resident.clear();
    assert_eq!(next(&mut initial).await, 3);
    assert_eq!(next(&mut initial).await, 4);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
    assert_eq!(collect(initial).await, [5, 6]);
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1].row_ranges,
        [row_range(Excluded(key(4)), Included(key(6)))]
    );
}

#[tokio::test]
async fn failed_headers_release_scan_capacity_while_an_opener_is_parked() {
    let mut f = Fixture::new(1..=4).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let headers = f.mock.pause_next_read_rows(None).await;
    let mut parked = f.open(1, 4, false, 0);
    headers.wait_for_arrival().await;
    let mut other = f.open(1, 4, false, 0);
    assert!(futures::poll!(other.next()).is_pending());
    headers.fail(Status::permission_denied("denied"));
    let error = next_error(&mut other).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert_eq!(f.cache().scans.used.load(Ordering::Relaxed), 0);
    assert_eq!(f.cache().live_wires(), 0);
    assert_eq!(f.read(1, 4, false, 0).await, [1, 2, 3, 4]);
    let error = next_error(&mut parked).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    assert_eq!(
        metrics
            .cache_events
            .with_label_values(&[TABLE, "scan", "sealed", "physical_error"])
            .get(),
        1
    );
}

#[tokio::test]
async fn failed_prefix_releases_the_pending_hot_slot_for_a_slow_reader() {
    let mut f = Fixture::new([1, 2, 100]).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let hot = f.mock.pause_next_read_rows(Some(0)).await;
    let narrow = f.open_active(100, 100, 100);
    hot.wait_for_arrival().await;

    let prefix = f.mock.pause_next_read_rows(Some(1)).await;
    let mut slow = f.open_active(1, 100, 100);
    let mut fast = f.open_active(1, 100, 100);
    assert_eq!(next(&mut fast).await, 1);
    prefix.wait_for_arrival().await;
    drop(narrow);
    assert_eq!(f.cache().live_wires(), 2);
    assert_eq!(f.cache().registrations(), (1, 1));

    prefix.fail(Status::permission_denied("prefix failed"));
    let error = next_error(&mut fast).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    drop(fast);
    assert_eq!(f.cache().registrations(), (0, 0));
    hot.wait_for_drop().await;
    assert_eq!(
        metrics
            .cache_events
            .with_label_values(&[TABLE, "scan", "sealed", "physical_error"])
            .get(),
        1
    );

    assert_eq!(next(&mut slow).await, 1);
    let error = next_error(&mut slow).await;
    assert_eq!(error.message(), "prefix failed");
}

#[tokio::test]
async fn a_failed_advertised_tip_excludes_its_scan_before_prefix_publication() {
    let mut f = Fixture::new(95..=100).await;
    f.client.cache = Some(Arc::new(Cache::with_limits(1 << 20, 1, 1, 0)));
    assert_eq!(f.read(95, 99, false, 0).await, [95, 96, 97, 98, 99]);
    f.mock.clear_read_rows_calls().await;
    let headers = f.mock.pause_next_read_rows(None).await;
    let mut wide = f.open_active(95, 100, 100);
    let mut narrow = f.open_active(100, 100, 100);
    assert!(futures::poll!(narrow.next()).is_pending());
    headers.wait_for_arrival().await;
    headers.fail(Status::permission_denied("tip denied"));
    assert_eq!(next_error(&mut narrow).await.message(), "tip denied");

    // The parked scan still owes its error but must not monopolize the registry.
    let first = f.open(90, 94, false, 0);
    let peer = f.open(90, 94, false, 0);
    assert!(collect(first).await.is_empty());
    assert!(collect(peer).await.is_empty());
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);

    let fresh = f.open_active(95, 100, 100);
    assert_eq!(collect(fresh).await, [95, 96, 97, 98, 99, 100]);
    for k in 95..=99 {
        assert_eq!(next(&mut wide).await, k);
    }
    assert_eq!(next_error(&mut wide).await.message(), "tip denied");
    assert_eq!(f.mock.read_rows_calls().await.len(), 3);
}

#[tokio::test]
async fn an_absent_tip_and_evicted_hits_do_not_block_a_resume_join() {
    let f = Fixture::new(95..=99).await;
    f.read(95, 99, false, 0).await;
    f.mock.clear_read_rows_calls().await;
    let mut slow = f.active_scan(95, 100, 100, true);
    let mut fast = f.active_scan(95, 100, 100, true);
    f.evict(97, 99);
    for k in (97..=99).rev() {
        assert_eq!(next(&mut fast).await, k);
    }
    drop(fast);
    assert_eq!(next(&mut slow).await, 99);
    assert_eq!(next(&mut slow).await, 98);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
    f.evict(95, 97);
    f.mock.clear_read_rows_calls().await;

    let mut request = f.request(95, 98, true, 0);
    request.rows.as_mut().unwrap().row_ranges[0] = row_range(Included(key(95)), Excluded(key(98)));
    let peer = f.scan(request);
    assert_eq!(collect(slow).await, [97, 96, 95]);
    assert_eq!(collect(peer).await, [97, 96, 95]);
    assert_eq!(f.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn failed_hot_subscription_excludes_an_unpublished_wide_scan_from_joins() {
    let f = Fixture::new([1, 100]).await;
    let hot = f.mock.pause_next_read_rows(Some(0)).await;
    let mut narrow = f.open_active(100, 100, 100);
    hot.wait_for_arrival().await;
    let prefix = f.mock.pause_next_read_rows(Some(0)).await;
    let mut wide = f.open_active(1, 100, 100);
    prefix.wait_for_arrival().await;
    hot.fail(Status::permission_denied("hot read failed"));
    let error = next_error(&mut narrow).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);

    let fresh = f.open_active(1, 100, 100);
    assert_eq!(collect(fresh).await, [1, 100]);
    prefix.release();
    assert_eq!(next(&mut wide).await, 1);
    let error = next_error(&mut wide).await;
    assert_eq!(error.code(), tonic::Code::PermissionDenied);
    assert_eq!(f.mock.read_rows_calls().await.len(), 3);
}

#[tokio::test]
async fn unshareable_scan_leaves_registration_capacity_for_other_scans() {
    let mut f = Fixture::new(1..=4).await;
    f.client.cache = Some(Arc::new(Cache::with_limits(1 << 20, 1, 1, 0)));
    let mut policy = Policy::immutable(Projection::All);
    policy.facts.gap = Stamp::Volatile;
    let unshareable = f
        .cache()
        .read(&f.client, TABLE, f.request(1, 2, false, 0), policy);

    let first = f.open(3, 4, false, 0);
    let second = f.open(3, 4, false, 0);
    assert_eq!(collect(first).await, [3, 4]);
    assert_eq!(collect(second).await, [3, 4]);
    assert_eq!(collect(unshareable).await, [1, 2]);
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
}

#[tokio::test]
async fn small_page_after_a_hole_omits_the_resident_tail_from_the_wire() {
    for reverse in [false, true] {
        let f = Fixture::new(1..=128).await;
        f.read(2, 127, false, 0).await;
        f.mock.clear_read_rows_calls().await;

        let mut policy = Policy::immutable(Projection::All);
        policy.facts.gap = Stamp::Volatile;
        policy.retention = Some(2);
        let mut request = f.request(1, 128, reverse, 2);
        let rows = f.cache().read(&f.client, TABLE, request.clone(), policy);
        assert_eq!(
            collect(rows).await,
            if reverse { [128, 127] } else { [1, 2] }
        );

        request.rows.as_mut().unwrap().row_ranges = if reverse {
            vec![
                row_range(Excluded(key(126)), Excluded(key(127))),
                row_range(Excluded(key(127)), Included(key(128))),
            ]
        } else {
            vec![
                row_range(Included(key(1)), Excluded(key(2))),
                row_range(Excluded(key(2)), Excluded(key(3))),
            ]
        };
        assert_eq!(f.mock.read_rows_requests().await, [request]);
    }
}

#[tokio::test]
async fn overflow_at_the_page_limit_releases_a_pending_point_beyond_the_page() {
    let f = Fixture::new([1, 2, 3, 100]).await;
    let gate = f.mock.pause_next_read_rows(Some(0)).await;
    let narrow = f.open_active(100, 100, 100);
    gate.wait_for_arrival().await;
    let mut policy = Fixture::active_policy(100, 100);
    policy.retention = Some(2);
    let open = || {
        f.cache().read(
            &f.client,
            TABLE,
            f.request(1, 100, false, 3),
            policy.clone(),
        )
    };
    let slow = open();
    let fast = open();
    assert_eq!(collect(fast).await, [1, 2, 3]);
    drop(narrow);
    gate.wait_for_drop().await;
    assert_eq!(collect(slow).await, [1, 2, 3]);
}

#[tokio::test]
async fn a_page_before_the_tip_does_not_keep_an_unrelated_pending_read_alive() {
    let f = Fixture::new([1, 2, 100]).await;
    assert_eq!(f.read(1, 2, false, 0).await, [1, 2]);
    let pending = f.open_active(100, 100, 100);
    let policy = Fixture::active_policy(100, 100);
    let page = f
        .cache()
        .read(&f.client, TABLE, f.request(1, 100, false, 2), policy);
    drop(pending);
    assert_eq!(f.cache().registrations(), (0, 0));
    assert_eq!(collect(page).await, [1, 2]);
}

#[tokio::test]
async fn scan_metrics_distinguish_rows_from_an_empty_coverage_hit() {
    let mut f = Fixture::new([3]).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    assert_eq!(f.read(1, 4, false, 0).await, [3]);
    assert_eq!(f.read(1, 4, false, 0).await, [3]);
    assert!(f.read(1, 2, false, 0).await.is_empty());
    assert_eq!(f.mock.read_rows_requests().await.len(), 1);
    for event in ["miss", "hit", "empty_hit"] {
        assert_eq!(
            metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", "sealed", event])
                .get(),
            1,
            "{event}"
        );
    }
}

#[tokio::test]
async fn scan_hits_count_only_when_the_merge_reaches_them() {
    let mut f = Fixture::new(1..=4).await;
    f.read(3, 4, false, 0).await;
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let hits = metrics
        .cache_events
        .with_label_values(&[TABLE, "scan", "sealed", "hit"]);
    let rows = f.cache().read(
        &f.client,
        TABLE,
        f.request(1, 4, false, 2),
        Policy::immutable(Projection::All),
    );
    assert_eq!(collect(rows).await, [1, 2]);
    assert_eq!(hits.get(), 0);
    let mut cached = f.open(3, 4, false, 2);
    assert_eq!(hits.get(), 0);
    assert_eq!(next(&mut cached).await, 3);
    assert_eq!(hits.get(), 1);
}

#[tokio::test]
async fn bounded_drainer_opens_eagerly_without_consuming_the_body_behind_a_cached_prefix() {
    let mut f = Fixture::new(1..=4).await;
    assert_eq!(f.read(1, 2, false, 0).await, [1, 2]);
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let received = metrics
        .cache_wire_bytes
        .with_label_values(&[TABLE, "scan", "sealed", "response"]);
    let body = f.mock.pause_next_read_rows(Some(1)).await;
    let mut scan = f.cache().read(
        &f.client,
        TABLE,
        f.request(1, 4, false, 0),
        Policy::immutable(Projection::All),
    );
    body.wait_for_arrival().await;
    for k in 1..=2 {
        assert_eq!(next(&mut scan).await, k);
        assert_eq!(received.get(), 0);
    }
    assert_eq!(next(&mut scan).await, 3);
    assert!(received.get() > 0);
    drop(scan);
    body.wait_for_drop().await;
}

#[tokio::test]
async fn a_scan_without_an_advertised_key_leaves_capacity_for_an_unrelated_batch() {
    for cached_first in [false, true] {
        let mut f = Fixture::new(1..=4).await;
        f.client.cache = Some(Arc::new(Cache::with_limits(1 << 20, 1, 4, 0)));
        if cached_first {
            f.read(1, 1, false, 0).await;
        }
        let gate = f.mock.pause_next_read_rows(None).await;
        let mut scan = f.open(1, 2, false, 0);
        if cached_first {
            assert_eq!(next(&mut scan).await, 1);
            assert!(futures::poll!(scan.next()).is_pending());
        }
        gate.wait_for_arrival().await;
        f.mock.clear_read_rows_calls().await;
        let batch = || {
            f.cache().read(
                &f.client,
                TABLE,
                f.client
                    .build_multi_get_request(TABLE, vec![vec![3], vec![4]], None),
                Policy::immutable(Projection::All),
            )
        };
        let first = batch();
        assert_eq!(collect(batch()).await, [3, 4]);
        assert_eq!(collect(first).await, [3, 4]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 1);
        gate.release();
        assert_eq!(collect(scan).await, [1, 2][usize::from(cached_first)..]);
    }
}

#[tokio::test]
async fn limit_in_a_hole_never_proves_the_rest_of_it_empty() {
    for reverse in [false, true] {
        let f = Fixture::new([1, 2, 3, 4, 5]).await;
        f.read(3, 3, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        let expected = if reverse {
            [5, 4, 3, 2, 1]
        } else {
            [1, 2, 3, 4, 5]
        };
        assert_eq!(f.read(1, 5, reverse, 1).await, expected[..1]);
        assert_eq!(f.read(1, 5, reverse, 0).await, expected);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn sparse_page_ends_at_the_guaranteed_match_and_only_proves_the_prefix() {
    for reverse in [false, true] {
        let f = Fixture::new(if reverse { [10, 20, 25] } else { [25, 30, 40] }).await;
        let expected = f.plain(1, 50, reverse, 1).await;
        assert_eq!(f.read(25, 25, reverse, 0).await, [25]);
        f.mock.clear_read_rows_calls().await;
        assert_eq!(f.read(1, 50, reverse, 1).await, expected);
        let mut req = f.request(1, 50, reverse, 1);
        req.rows.as_mut().unwrap().row_ranges = vec![if reverse {
            row_range(Excluded(key(25)), Included(key(50)))
        } else {
            row_range(Included(key(1)), Excluded(key(25)))
        }];
        assert_eq!(f.mock.read_rows_requests().await, [req]);
        let (lo, hi) = if reverse { (25, 50) } else { (1, 25) };
        assert_eq!(f.read(lo, hi, reverse, 0).await, expected);
        assert_eq!(f.mock.read_rows_calls().await.len(), 1);
        assert_eq!(
            f.read(1, 50, reverse, 0).await,
            if reverse { [25, 20, 10] } else { [25, 30, 40] }
        );
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
        assert_eq!(
            f.read(1, 50, !reverse, 0).await,
            if reverse { [10, 20, 25] } else { [40, 30, 25] }
        );
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn a_page_keeps_its_evicted_boundary_without_searching_past_it() {
    for reverse in [false, true] {
        let f = Fixture::new(if reverse { [10, 25] } else { [25, 40] }).await;
        f.read(25, 25, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        let rows = f.open(1, 50, reverse, 1);
        f.evict(25, 25);
        assert_eq!(collect(rows).await, [25]);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].row_ranges,
            [if reverse {
                row_range(Excluded(key(25)), Included(key(50)))
            } else {
                row_range(Included(key(1)), Excluded(key(25)))
            }]
        );
    }
}

#[tokio::test]
async fn one_wire_row_crosses_multiple_holes_and_releases_the_last_wire() {
    for reversed in [false, true] {
        let f = Fixture::new([2, 4, 6, if reversed { 1 } else { 7 }]).await;
        for n in [2, 4, 6] {
            f.read(n, n, false, 0).await;
        }
        f.mock.clear_read_rows_calls().await;
        let gate = f.mock.pause_next_read_rows(Some(1)).await;
        let mut rows = f.open(1, 7, reversed, 0);
        for n in if reversed { [6, 4, 2, 1] } else { [2, 4, 6, 7] } {
            assert_eq!(next(&mut rows).await, n);
        }
        assert_eq!(f.cache().live_wires(), 0);
        assert!(rows.next().await.is_none());
        assert_eq!(f.mock.read_rows_calls().await.len(), 1);
        gate.release();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_scan_readers_handle_eviction_and_overflow_after_cancellation() {
    let f = Fixture::new(1..=12).await;
    for reversed in [false, true] {
        f.cache().shards[0].lock().resident.clear();
        f.read(3, 10, false, 0).await;
        let gate = f.mock.pause_next_read_rows(None).await;
        let opener = f.open(1, 12, reversed, 0);
        gate.wait_for_arrival().await;
        let slow = f.open(1, 12, reversed, 0);
        let mut readers = tokio::task::JoinSet::new();
        for _ in 0..16 {
            readers.spawn(collect(f.open(1, 12, reversed, 0)));
        }
        f.evict(4, 9);
        drop(opener);
        gate.release();
        let mut expected = (1..=12).collect::<Vec<_>>();
        if reversed {
            expected.reverse();
        }
        for result in timeout(WAIT, readers.join_all()).await.unwrap() {
            assert_eq!(result, expected);
        }
        f.evict(1, 12);
        assert_eq!(collect(slow).await, expected);
        assert_eq!(f.cache().live_wires(), 0);
    }
}

#[tokio::test]
async fn a_later_wire_row_proves_earlier_holes_empty_without_another_poll() {
    for reverse in [false, true] {
        let f = Fixture::new(if reverse { [10, 20, 25] } else { [25, 30, 40] }).await;
        let expected = f.plain(1, 50, reverse, 2).await;
        f.read(25, 25, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        f.mock
            .interrupt_next_read_rows(ReadRowsInterruption {
                after_rows: 1,
                fault: ReadRowsFault::Stall,
            })
            .await;
        assert_eq!(f.read(1, 50, reverse, 2).await, expected);
        assert_eq!(
            f.mock.read_rows_calls().await[0].row_ranges,
            [
                row_range(Included(key(1)), Excluded(key(25))),
                row_range(Excluded(key(25)), Included(key(50))),
            ]
        );
    }
}

#[tokio::test]
async fn shared_open_and_first_publication_define_the_join_window() {
    for hit_first in [false, true] {
        let f = Fixture::new(1..=5).await;
        if hit_first {
            assert_eq!(f.read(1, 1, false, 0).await, [1]);
        }
        f.mock.clear_read_rows_calls().await;
        let gate = f.mock.pause_next_read_rows(None).await;
        let starts = f.cache().started_scans();
        let first = f.open(1, 5, false, 0);
        let mut second = f.open(1, 5, false, 0);
        drop(first);
        let mut third = f.open(1, 5, false, 0);
        if hit_first {
            assert_eq!(next(&mut second).await, 1);
            assert_eq!(next(&mut third).await, 1);
            assert_eq!(f.cache().started_scans(), starts);
        }
        assert!(futures::poll!(second.next()).is_pending());
        gate.wait_for_arrival().await;
        gate.release();
        if !hit_first {
            assert_eq!(next(&mut second).await, 1);
            assert_eq!(next(&mut third).await, 1);
        }
        let late = f.open(1, 5, false, 0);
        assert_eq!(collect(late).await, [1, 2, 3, 4, 5]);
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);
        assert_eq!(collect(third).await, [2, 3, 4, 5]);
        assert_eq!(collect(second).await, [2, 3, 4, 5]);
    }
}

#[tokio::test]
async fn saturated_history_only_miss_counts_as_sealed_even_when_the_tip_is_requested() {
    let mut f = Fixture::new([1, 99, 100]).await;
    f.client.cache = Some(Arc::new(Cache::with_limits(1 << 20, 1, 1, 0)));
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    assert_eq!(collect(f.open_active(100, 100, 100)).await, [100]);
    let _pending = f.open(1, 1, false, 0);
    assert_eq!(collect(f.open_active(99, 100, 100)).await, [99, 100]);
    assert_eq!(
        metrics
            .cache_events
            .with_label_values(&[TABLE, "scan", "sealed", "unregistered"])
            .get(),
        1
    );
}

#[tokio::test]
async fn saturated_scan_counts_one_fallback_and_still_advertises_a_leading_key_if_possible() {
    for cached in [true, false] {
        let mut f = Fixture::new([1, 100]).await;
        f.client.cache = Some(Arc::new(Cache::with_limits(1 << 20, 1, 1, 0)));
        let metrics = KvMetrics::new(&prometheus::Registry::new());
        f.client.metrics = Some(metrics.clone());
        if cached {
            assert_eq!(f.read(1, 1, false, 1).await, [1]);
        }
        // Only a cold scan occupies the scan permit. Neither needs a point permit.
        let gate = f.mock.pause_next_read_rows(None).await;
        let _other = f.open(1, 1, false, 1);
        assert_eq!(
            f.cache().scans.used.load(Ordering::Relaxed),
            usize::from(!cached)
        );
        let gate = if cached {
            gate
        } else {
            gate.wait_for_arrival().await;
            gate.release();
            f.mock.pause_next_read_rows(None).await
        };
        let _leading = f.open_active(100, 100, 100);
        let fallback =
            metrics
                .cache_events
                .with_label_values(&[TABLE, "scan", "active", "unregistered"]);
        assert_eq!(fallback.get(), u64::from(!cached));
        gate.wait_for_arrival().await;
        // Different directions can share only the advertised point.
        let mut peer = f.active_scan(100, 100, 100, true);
        gate.release();
        assert_eq!(next(&mut peer).await, 100);
        assert_eq!(f.mock.read_rows_requests().await.len(), 2);
    }
}

#[tokio::test]
async fn resumed_leading_key_reclaims_cancelled_capacity_on_another_shard() {
    let mut f = Fixture::new([1, 2, 99, 100]).await;
    f.client.cache = Some(Arc::new(Cache::build(256 << 20, 256, 4, 1, 0)));
    let metrics = KvMetrics::new(&prometheus::Registry::new());
    f.client.metrics = Some(metrics.clone());
    let resumes = metrics
        .cache_events
        .with_label_values(&[TABLE, "scan", "active", "resume_read"]);
    let mut slow = f.open_active(1, 100, 100);
    let mut fast = f.open_active(1, 100, 100);
    for n in [1, 2, 99] {
        assert_eq!(next(&mut fast).await, n);
    }
    drop(fast);
    assert_eq!(next(&mut slow).await, 1);
    assert_eq!(next(&mut slow).await, 2);

    let scope = Scope {
        table: TABLE.into(),
        retry: f.client.read_rows_retry,
        policy: Policy::immutable(Projection::All),
        stats: Stats::default(),
    };
    let shard = f.cache().shard_index(&scope, &[]);
    let mut other = Scope {
        table: "other".into(),
        ..scope
    };
    other.policy.partition = Partition::Key;
    let n = (1..=255)
        .find(|&n| f.cache().shard_index(&other, &key(n)) != shard)
        .unwrap();
    let request = f
        .client
        .build_multi_get_request(&other.table, vec![vec![n]], None);
    let held = f.mock.pause_next_read_rows(None).await;
    let cancelled = f
        .cache()
        .read(&f.client, &other.table, request, other.policy);
    held.wait_for_arrival().await;
    drop(cancelled);
    held.wait_for_drop().await;

    // The resumed scan has a cached prefix through 99, so 100 leads the next wire.
    assert_eq!(resumes.get(), 0);
    let gate = f.mock.pause_next_read_rows(None).await;
    assert_eq!(next(&mut slow).await, 99);
    assert_eq!(resumes.get(), 0);
    let mut narrow = f.open_active(100, 100, 100);
    assert!(futures::poll!(narrow.next()).is_pending());
    gate.wait_for_arrival().await;
    assert_eq!(resumes.get(), 1);
    gate.release();
    assert_eq!(next(&mut narrow).await, 100);
    assert_eq!(next(&mut slow).await, 100);
    assert_eq!(f.mock.read_rows_requests().await.len(), 3);
    assert_eq!(resumes.get(), 1);
}

#[tokio::test]
async fn interleaved_readers_match_uncached_pages_under_eviction_and_cancellation() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    let f = Fixture::new([1, 2, 4, 7, 8, 10, 12]).await;
    for seed in 0..32 {
        let mut rng = StdRng::seed_from_u64(seed);
        let reversed = rng.gen_bool(0.5);
        let limit = rng.gen_range(0..=7);
        let expected = f.plain(1, 12, reversed, limit).await;
        f.cache().shards[0].lock().resident.clear();
        for key in 1..=12 {
            if rng.gen_bool(0.5) {
                f.read(key, key, false, 0).await;
            }
        }
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(rng.gen_range(1..=3));
        let mut readers = Vec::new();
        for _ in 0..4 {
            let request = f.request(1, 12, reversed, limit);
            let rows = f.cache().read(&f.client, TABLE, request, policy.clone());
            readers.push((rows, expected.iter().copied()));
        }
        // Keep one survivor. Every other reader must see an exact prefix
        // regardless of which subscriber drives the scan or cancels first.
        while !readers.is_empty() {
            let i = rng.gen_range(0..readers.len());
            if readers.len() > 1 && rng.gen_bool(0.15) {
                drop(readers.swap_remove(i));
                continue;
            }
            let start = rng.gen_range(1..=12);
            f.evict(start, rng.gen_range(start..=12));
            let (rows, remaining) = &mut readers[i];
            let row = timeout(WAIT, rows.try_next())
                .await
                .unwrap()
                .unwrap()
                .map(value);
            assert_eq!(row, remaining.next(), "seed {seed}, reader {i}");
            if row.is_none() {
                drop(readers.swap_remove(i));
            }
        }
    }
}

#[tokio::test]
async fn overflow_on_the_final_row_resumes_in_both_directions() {
    for reverse in [false, true] {
        let f = Fixture::new(1..=3).await;
        let expected = f.plain(1, 3, reverse, 3).await;
        let slow = f.open(1, 3, reverse, 3);
        let fast = f.open(1, 3, reverse, 3);
        assert_eq!(collect(fast).await, expected);
        f.cache().shards[0].lock().resident.clear();
        f.mock.clear_read_rows_calls().await;
        assert_eq!(collect(slow).await, expected);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].rows_limit, 1);
        assert_eq!(calls[0].reversed, reverse);
    }
}

#[tokio::test]
async fn overflow_keeps_the_first_two_merged_rows_and_resumes_from_the_subscriber_cursor() {
    for reverse in [false, true] {
        for cold in [false, true] {
            let mut f = Fixture::new(1..=5).await;
            let metrics = KvMetrics::new(&prometheus::Registry::new());
            f.client.metrics = Some(metrics.clone());
            let expected = f.plain(1, 5, reverse, 0).await;
            for k in [2, 4] {
                assert_eq!(f.read(k, k, false, 0).await, [k]);
            }
            f.mock.clear_read_rows_calls().await;
            // Force three equal-size messages. Make all of them available
            // before polling a subscriber, so a speculative pull would succeed.
            let sent = f.mock.pause_next_read_rows(Some(3)).await;
            let received = metrics
                .cache_wire_bytes
                .with_label_values(&[TABLE, "scan", "sealed", "response"]);
            let before = received.get();
            let mut slow = f.open(1, 5, reverse, 0);
            let mut fast = f.open(1, 5, reverse, 0);
            sent.wait_for_arrival().await;
            let bytes = f.mock.read_rows_bytes().await as u64;
            assert!(bytes > 0);
            assert_eq!(received.get(), before);
            assert_eq!(next(&mut slow).await, expected[0]);
            assert_eq!(next(&mut fast).await, expected[0]);
            assert_eq!(3 * (received.get() - before), bytes);
            sent.release();
            for k in &expected[1..4] {
                assert_eq!(next(&mut fast).await, *k);
            }
            if cold {
                drop(fast);
                assert_eq!(f.cache().live_wires(), 0);
                f.cache().shards[0].lock().resident.clear();
            } else {
                assert_eq!(collect(fast).await, expected[4..]);
            }
            assert_eq!(next(&mut slow).await, expected[1]);
            assert_eq!(next(&mut slow).await, expected[2]);
            assert_eq!(f.mock.read_rows_calls().await.len(), 1);
            assert_eq!(collect(slow).await, expected[3..]);
            let calls = f.mock.read_rows_calls().await;
            assert_eq!(calls.len(), if cold { 2 } else { 1 });
            let event = |name| {
                metrics
                    .cache_events
                    .with_label_values(&[TABLE, "scan", "sealed", name])
                    .get()
            };
            assert_eq!(event("scan_join"), 1);
            assert_eq!(event("overflow"), 1);
            assert_eq!(event("resume"), 1);
            assert_eq!(event("resume_read"), u64::from(cold));
            if cold {
                let tail = if reverse {
                    row_range(Included(key(1)), Excluded(key(3)))
                } else {
                    row_range(Excluded(key(3)), Included(key(5)))
                };
                assert_eq!(calls[1].row_ranges, [tail]);
                assert_eq!(calls[1].reversed, reverse);
            }
        }
    }
}

#[tokio::test]
async fn error_immediately_after_a_full_buffer_reaches_every_reader_in_order() {
    let f = Fixture::new(1..=5).await;
    let fail = || ReadRowsInterruption {
        after_rows: 2,
        fault: ReadRowsFault::Fail(Status::invalid_argument("broken prefix")),
    };
    f.mock.interrupt_next_read_rows(fail()).await;
    let plain = f
        .client
        .clone()
        .timestamped_read_rows_stream(f.request(1, 5, false, 0), TABLE)
        .await
        .unwrap()
        .boxed();
    f.mock.interrupt_next_read_rows(fail()).await;
    let a = f.open(1, 5, false, 0);
    let b = f.open(1, 5, false, 0);
    for mut reader in [plain, b, a] {
        assert_eq!(next(&mut reader).await, 1);
        assert_eq!(next(&mut reader).await, 2);
        let error = next_error(&mut reader).await;
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert_eq!(error.message(), "broken prefix");
    }
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
    assert_eq!(f.read(1, 5, false, 0).await, [1, 2, 3, 4, 5]);
    assert_eq!(f.mock.read_rows_calls().await.len(), 3);
}

#[tokio::test]
async fn shared_scans_keep_evicted_interior_hits_and_the_open_suffix() {
    for reverse in [false, true] {
        for limit in [0, 70] {
            let f = Fixture::new(1..=74).await;
            let expected = f.plain(1, 74, reverse, limit).await;
            // Both holes and all intervening row and gap proofs fit one burst.
            f.read(23, 52, false, 0).await;
            f.mock.clear_read_rows_calls().await;
            let mut opener = f.open(1, 74, reverse, limit);
            f.evict(30, 34);
            f.evict(36, 40);
            let mut peer = f.open(1, 74, reverse, limit);

            // Both subscribers cross the evicted interior before the opener
            // cancels. The peer still needs the other end of the same wire.
            for &k in &expected[..45] {
                assert_eq!(next(&mut opener).await, k);
                assert_eq!(next(&mut peer).await, k);
                if k == if reverse { 40 } else { 30 } {
                    f.evict(35, 35);
                }
            }
            drop(opener);
            assert_eq!(f.cache().live_wires(), 1);
            assert_eq!(collect(peer).await, expected[45..]);
            let calls = f.mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].rows_limit, limit);
            assert_eq!(
                calls[0].row_ranges,
                [
                    row_range(Included(key(1)), Excluded(key(23))),
                    row_range(Excluded(key(52)), Included(key(74)))
                ]
            );
            assert_eq!(f.cache().registrations(), (0, 0));
        }
    }
}

#[tokio::test]
async fn direct_and_shared_scans_deliver_planned_hits_while_the_shard_is_busy() {
    fn drain(rows: Rows) -> Vec<u8> {
        rows.map_ok(value)
            .try_collect()
            .now_or_never()
            .expect("the scan holds all planned hits")
            .unwrap()
    }

    let f = Fixture::new(1..=3).await;
    assert_eq!(f.read(1, 3, false, 0).await, [1, 2, 3]);
    for retention in [None, Some(3)] {
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = retention;
        let open = || {
            f.cache()
                .read(&f.client, TABLE, f.request(1, 3, false, 3), policy.clone())
        };
        let mut fast = open();
        let slow = open();
        assert_eq!(next(&mut fast).await, 1);

        // The drainer's first publication closes registration. Direct readers
        // hold their own plans. Neither delivery path needs the shard here.
        let (send, receive) = std::sync::mpsc::channel();
        let result = std::thread::scope(|scope| {
            let shard = f.cache().shards[0].lock();
            scope.spawn(move || send.send((drain(fast), drain(slow))).unwrap());
            let result = receive.recv_timeout(WAIT);
            drop(shard);
            result
        });
        let (fast, slow) = result.expect("scan delivery blocked on the shard");
        assert_eq!(fast, [2, 3]);
        assert_eq!(slow, [1, 2, 3]);
    }
}
