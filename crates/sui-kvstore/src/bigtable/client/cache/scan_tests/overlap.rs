// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use itertools::Itertools;

use super::*;
use crate::bigtable::mock_server::ReadRowsGate;

// Rows and intervening gaps fill the first batch before the explicit key at 100.
async fn warm_history() -> Fixture {
    let f = Fixture::new(1..=100).await;
    f.read(1, 99, false, 0).await;
    f.evict(22, 23);
    f.mock.clear_read_rows_calls().await;
    f
}

fn singleton(k: u8) -> RowRange {
    row_range(Included(key(k)), Included(key(k)))
}

// Offsets count from the start of the scan in either direction.
fn dense_key(offset: u16, reversed: bool) -> Bytes {
    let id = if reversed { !offset } else { offset };
    Bytes::copy_from_slice(&id.to_be_bytes())
}

async fn fragmented_scan(len: u16, reversed: bool, holes: &[u16], limit: i64) -> (Fixture, Rows) {
    let mut f = Fixture::new([]).await;
    f.client.cache = Some(Arc::new(Cache::sharded(16 << 20, 1)));
    let mut policy = Policy::immutable(Projection::All);
    policy.retention = Some(2);
    policy.adjacent = Some(|a, b| {
        u16::from_be_bytes(a.try_into().unwrap()) + 1 == u16::from_be_bytes(b.try_into().unwrap())
    });
    let scope = Scope {
        table: TABLE.into(),
        policy,
        retry: Default::default(),
        stats: Stats::default(),
    };
    // Seed the resident runs directly so only the holes need transport.
    {
        let mut state = f.cache().shards[0].lock();
        let mut missing = holes.iter().copied().peekable();
        for offset in 0..len {
            if missing.next_if_eq(&offset).is_some() {
                continue;
            }
            let k = dense_key(offset, reversed);
            let row = Row::new((k.clone(), vec![("v".into(), k)], 0), &scope.stats);
            state.resident.insert(&scope, row);
        }
    }
    for &offset in holes {
        let k = dense_key(offset, reversed);
        f.mock.insert_row(TABLE, k.clone(), [("v", k)]).await;
    }
    let first = dense_key(0, reversed);
    let last = dense_key(len - 1, reversed);
    let (lo, hi) = if reversed {
        (last, first)
    } else {
        (first, last)
    };
    let request =
        f.client
            .range_scan_request(TABLE, Included(lo), Included(hi), limit, reversed, None);
    let rows = f.cache().read(&f.client, TABLE, request, scope.policy);
    (f, rows)
}

async fn expect_batch(
    f: &Fixture,
    rows: &mut Rows,
    reversed: bool,
    offsets: std::ops::Range<u16>,
    starts: usize,
) {
    timeout(WAIT, async {
        for offset in offsets {
            let (k, cells, _) = rows.try_next().await.unwrap().unwrap();
            assert_eq!(k, dense_key(offset, reversed));
            assert_eq!(cells[0].1, k);
            assert_eq!(f.cache().started_scans(), starts, "offset {offset}");
            assert!(f.cache().live_wires() <= 1);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn mixed_batches_grow_on_demand_up_to_4096_facts_and_obey_the_remaining_page() {
    // Each block contains one wire row and 64 resident hits. Two full batches
    // at the ceiling distinguish a cap from continued growth.
    let blocks = [1, 8, 32, 64, 64];
    let mixed = 65 * blocks.iter().sum::<u16>();
    let holes: Vec<_> = (0..mixed)
        .step_by(65)
        .chain([mixed + 3, mixed + 6])
        .collect();
    let limit = mixed + 4;
    for reversed in [false, true] {
        let (f, mut rows) = fragmented_scan(mixed + 8, reversed, &holes, i64::from(limit)).await;
        let mut start = 0;
        for (i, count) in blocks.into_iter().enumerate() {
            let end = start + 65 * count;
            expect_batch(&f, &mut rows, reversed, start..end, i + 1).await;
            assert_eq!(f.cache().live_wires(), 0);
            start = end;
        }
        // Three more hits precede the last required hole. The next hole
        // cannot affect this page and must not appear in the request.
        expect_batch(&f, &mut rows, reversed, mixed..mixed + 3, blocks.len()).await;
        assert_eq!(
            rows.try_next().await.unwrap().unwrap().0,
            dense_key(mixed + 3, reversed)
        );
        assert!(rows.try_next().await.unwrap().is_none());
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), blocks.len() + 1);
        let mut expected = holes.iter().copied().peekable();
        for (call, count) in calls.iter().zip_eq(blocks.into_iter().chain([1])) {
            assert_eq!(call.reversed, reversed);
            assert_eq!(
                call.rows_limit,
                i64::from(limit - *expected.peek().unwrap())
            );
            assert_eq!(call.row_ranges.len(), usize::from(count));
            assert_eq!(call.row_keys.len(), usize::from(count));
            for k in &call.row_keys {
                assert_eq!(*k, dense_key(expected.next().unwrap(), reversed));
            }
        }
    }
}

#[tokio::test]
async fn a_fully_warm_batch_resets_the_next_batch_to_64_facts() {
    // One mixed batch grows to 512. An uninterrupted warm run then consumes it.
    let restart = 65 + 512;
    let holes = [0, restart, restart + 65];
    for reversed in [false, true] {
        let (f, mut rows) = fragmented_scan(restart + 130, reversed, &holes, 0).await;
        expect_batch(&f, &mut rows, reversed, 0..restart, 1).await;
        expect_batch(&f, &mut rows, reversed, restart..restart + 65, 2).await;
        expect_batch(&f, &mut rows, reversed, restart + 65..restart + 130, 3).await;
        assert!(rows.try_next().await.unwrap().is_none());
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 3);
        for (call, offset) in calls.iter().zip_eq(holes) {
            assert_eq!(call.row_keys, [dense_key(offset, reversed)]);
        }
    }
}

#[tokio::test]
async fn an_empty_wire_does_not_earn_a_larger_batch() {
    let f = Fixture::new(1..=200).await;
    let open = |lo| {
        let mut policy = Policy::immutable(Projection::All);
        policy.retention = Some(2);
        policy.adjacent = Some(|a, b| a[0] + 1 == b[0]);
        f.cache()
            .read(&f.client, TABLE, f.request(lo, 200, false, 0), policy)
    };
    let expected = (1..=200).collect::<Vec<_>>();
    assert_eq!(collect(open(1)).await, expected);
    f.evict(65, 65);
    f.evict(130, 130);
    f.mock.clear_read_rows_calls().await;
    assert_eq!(collect(open(0)).await, expected);
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 3);
    assert!(calls[0].row_keys.is_empty());
    assert_eq!(calls[1].row_keys, [key(65)]);
    assert_eq!(calls[2].row_keys, [key(130)]);
}

async fn drive_pending(rows: &mut Rows) {
    for _ in 0..8 {
        assert!(futures::poll!(rows.next()).is_pending());
        tokio::task::yield_now().await;
    }
}

async fn stall_first_wire(
    f: &Fixture,
    rows: &mut Rows,
    mut peer: Option<&mut Rows>,
) -> ReadRowsGate {
    let gate = f.mock.pause_next_read_rows(None).await;
    for k in 1..=21 {
        assert_eq!(next(rows).await, k);
        if let Some(other) = peer.as_deref_mut() {
            assert_eq!(next(other).await, k);
        }
    }
    drive_pending(rows).await;
    gate.wait_for_arrival().await;
    gate
}

#[tokio::test]
async fn a_stalled_wire_keeps_only_its_batch_and_the_next_batch_sees_concurrent_changes() {
    for reversed in [false, true] {
        let f = Fixture::new(1..=100).await;
        f.read(2, 99, false, 0).await;
        let (hole, hit, first_miss) = if reversed { (12, 13, 78) } else { (89, 88, 23) };
        f.evict(hole, hole);
        f.mock.clear_read_rows_calls().await;
        f.evict(first_miss, first_miss);
        let first = f.mock.pause_next_read_rows(None).await;
        let mut rows = f.open(2, 99, reversed, 0);
        for i in 2..23 {
            assert_eq!(next(&mut rows).await, if reversed { 101 - i } else { i });
        }
        drive_pending(&mut rows).await;
        first.wait_for_arrival().await;
        let retained = if reversed { 71 } else { 30 };
        f.evict(retained, retained);
        f.evict(hit, hit);
        assert_eq!(f.read(hole, hole, false, 0).await, [hole]);
        drive_pending(&mut rows).await;
        assert_eq!(f.cache().live_wires(), 1);
        first.release();
        let mut expected = (2..=99).collect::<Vec<_>>();
        if reversed {
            expected.reverse();
        }
        assert_eq!(collect(rows).await, expected[21..]);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].row_keys, [key(first_miss)]);
        assert_eq!(calls[1].row_keys, [key(hole)]);
        assert_eq!(calls[2].row_keys, [key(hit)]);
    }
}

#[tokio::test]
async fn a_failed_future_tip_is_not_inherited_and_its_replacement_is_reused() {
    let f = warm_history().await;
    let tip = f.mock.pause_next_read_rows(None).await;
    let mut narrow = f.open_active(100, 90, 90);
    tip.wait_for_arrival().await;
    let mut wide = f.open_active(1, 90, 90);
    let history = stall_first_wire(&f, &mut wide, None).await;

    // The current batch owns these hits even after eviction.
    f.evict(30, 31);
    tip.fail(Status::permission_denied("abandoned tip"));
    assert_eq!(next_error(&mut narrow).await.message(), "abandoned tip");
    drop(narrow);
    assert_eq!(collect(f.open_active(100, 100, 100)).await, [100]);
    history.release();
    assert_eq!(collect(wide).await, (22..=100).collect::<Vec<_>>());

    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].row_keys, [key(22), key(23)]);
    assert_eq!(calls[2].row_ranges, [singleton(100)]);
}

#[tokio::test]
async fn a_continuation_joins_a_late_point_and_delivers_its_error_in_order() {
    let f = warm_history().await;
    let mut wide = f.open_active(1, 90, 90);
    let mut slow = f.open_active(1, 90, 90);
    let history = stall_first_wire(&f, &mut wide, Some(&mut slow)).await;
    f.evict(30, 31);
    let tip = f.mock.pause_next_read_rows(None).await;
    let point = f.cache().read(
        &f.client,
        TABLE,
        f.client
            .build_multi_get_request(TABLE, vec![vec![100]], None),
        Fixture::active_policy(100, 100),
    );
    tip.wait_for_arrival().await;
    history.release();
    for k in 22..=99 {
        assert_eq!(next(&mut wide).await, k);
        if k <= 97 {
            assert_eq!(next(&mut slow).await, k);
        }
    }
    drive_pending(&mut wide).await;
    drop(point);
    tip.fail(Status::permission_denied("joined tip"));
    assert_eq!(next_error(&mut wide).await.message(), "joined tip");
    assert_eq!(next(&mut slow).await, 98);
    assert_eq!(next(&mut slow).await, 99);
    assert_eq!(next_error(&mut slow).await.message(), "joined tip");
    let requests = f.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].rows.as_ref().unwrap().row_keys, [key(100)]);
}

#[tokio::test]
async fn a_continuation_certifies_the_tip_at_the_writer_progress_seen_on_demand() {
    for advanced in [false, true] {
        let f = warm_history().await;
        let progress = Arc::new(AtomicBool::new(false));
        let observed = progress.clone();
        let mut policy = Fixture::active_policy(90, 90);
        policy.retention = Some(2);
        policy.adjacent = Some(|a, b| a == [99] && b == [100]);
        let mut wide = f.cache().read_with_refresh(
            &f.client,
            TABLE,
            f.request(1, 100, false, 0),
            policy,
            Some(Arc::new(move |_, old| {
                observed.load(Ordering::Acquire).then(|| {
                    let mut fresh = old.clone();
                    fresh.overrides = Fixture::active_policy(100, 90).overrides;
                    fresh
                })
            })),
        );
        let history = stall_first_wire(&f, &mut wide, None).await;
        progress.store(advanced, Ordering::Release);
        history.release();
        assert_eq!(collect(wide).await, (22..=100).collect::<Vec<_>>());
        assert_eq!(f.mock.read_rows_calls().await.len(), 2);

        // Only the newer sample can certify a subsequent read through 100.
        assert_eq!(collect(f.open_active(100, 100, 100)).await, [100]);
        assert_eq!(
            f.mock.read_rows_calls().await.len(),
            if advanced { 2 } else { 3 }
        );
    }
}

#[tokio::test]
async fn sealing_during_the_first_wire_requires_a_final_read_of_the_bounded_tip() {
    let f = warm_history().await;
    assert_eq!(collect(f.open_active(100, 90, 90)).await, [100]);
    f.mock.clear_read_rows_calls().await;
    let sealed = Arc::new(AtomicBool::new(false));
    let progress = sealed.clone();
    let mut policy = Fixture::active_policy(90, 90);
    policy.retention = Some(2);
    policy.adjacent = Some(|a, b| a == [99] && b == [100]);
    let mut wide = f.cache().read_with_refresh(
        &f.client,
        TABLE,
        f.request(1, 100, false, 0),
        policy,
        Some(Arc::new(move |_, old| {
            progress.load(Ordering::Acquire).then(|| {
                let mut fresh = old.clone();
                fresh.overrides.clear();
                fresh
            })
        })),
    );
    let history = stall_first_wire(&f, &mut wide, None).await;
    f.evict(30, 31);
    f.mock
        .insert_row_at(TABLE, key(100), [("v", key(101))], 101_000)
        .await;
    sealed.store(true, Ordering::Release);
    history.release();
    for k in 22..=99 {
        assert_eq!(next(&mut wide).await, k);
    }
    let final_row = wide.try_next().await.unwrap().unwrap();
    assert_eq!(final_row.1[0].1, key(101));
    assert!(wide.next().await.is_none());
    assert_eq!(
        f.open(100, 100, false, 0).try_next().await.unwrap(),
        Some(final_row)
    );
    let calls = f.mock.read_rows_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].row_ranges, [singleton(100)]);
}

#[tokio::test]
async fn a_stalled_scan_does_not_retain_future_rows_or_a_cancelled_point() {
    let f = warm_history().await;
    let tip = f.mock.pause_next_read_rows(None).await;
    let narrow = f.open_active(100, 90, 90);
    tip.wait_for_arrival().await;
    let mut wide = f.open_active(1, 90, 90);
    let history = stall_first_wire(&f, &mut wide, None).await;
    let [retained, future] = {
        let scope = Scope {
            table: TABLE.into(),
            policy: Policy::immutable(Projection::All),
            retry: Default::default(),
            stats: Stats::default(),
        };
        let mut state = f.cache().shards[0].lock();
        // Evicting 22 and 23 also removes their intervening gap, so row 34
        // is the 64th resident fact. Row 35 belongs to the next batch.
        [34, 35].map(|k| {
            let row = state.resident.lookup(&scope, &key(k)).unwrap().unwrap();
            Arc::downgrade(&row)
        })
    };
    f.evict(34, 35);
    drop(narrow);
    tip.wait_for_drop().await;
    assert!(retained.upgrade().is_some());
    assert!(future.upgrade().is_none());
    drop(wide);
    history.wait_for_drop().await;
    assert!(retained.upgrade().is_none());
    assert_eq!(f.cache().live_wires(), 0);
    assert_eq!(f.mock.read_rows_calls().await.len(), 2);
}

#[tokio::test]
async fn first_wire_rows_trim_later_holes_and_reduce_the_next_wire_limit() {
    for reverse in [false, true] {
        let f = Fixture::new(1..=128).await;
        let expected = f.plain(1, 128, reverse, 50).await;
        f.read(1, 128, false, 0).await;
        f.mock.clear_read_rows_calls().await;
        // Three wire rows after eight hits put the second interior hole beyond the page.
        let (needed, beyond, leading) = if reverse { (88, 77, 118) } else { (41, 52, 9) };
        f.evict(leading, leading + 2);
        f.evict(needed, needed);
        f.evict(beyond, beyond);
        let first = f.mock.pause_next_read_rows(None).await;
        let mut rows = f.open(1, 128, reverse, 50);
        for &k in &expected[..8] {
            assert_eq!(next(&mut rows).await, k);
        }
        drive_pending(&mut rows).await;
        first.wait_for_arrival().await;
        let (lo, hi) = if reverse { (97, 100) } else { (29, 32) };
        f.evict(lo, hi);
        first.release();
        assert_eq!(collect(rows).await, expected[8..]);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].row_keys,
            expected[8..11].iter().copied().map(key).collect::<Vec<_>>()
        );
        assert_eq!(calls[0].rows_limit, 42);
        assert_eq!(calls[1].reversed, reverse);
        assert_eq!(calls[1].rows_limit, 10);
        assert_eq!(calls[1].row_ranges, [singleton(needed)]);
    }
}
