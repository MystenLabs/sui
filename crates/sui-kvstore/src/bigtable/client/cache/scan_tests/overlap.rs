// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::bigtable::mock_server::ReadRowsGate;

// Twenty-one hits precede the gated wire. They earn enough planning work
// to reach the explicit key at 100, including the intervening gaps.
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
async fn demand_rechecks_an_ordinary_hole_but_keeps_the_neighboring_hit() {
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
        f.evict(hit, hit);
        assert_eq!(f.read(hole, hole, false, 0).await, [hole]);
        first.release();
        let mut expected = (2..=99).collect::<Vec<_>>();
        if reversed {
            expected.reverse();
        }
        assert_eq!(collect(rows).await, expected[21..]);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].row_keys, [key(hole)]);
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

    // Only the lookahead can still supply these hits without another read.
    f.evict(60, 98);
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
async fn a_point_started_after_lookahead_is_joined_and_fails_in_order() {
    let f = warm_history().await;
    let mut wide = f.open_active(1, 90, 90);
    let mut slow = f.open_active(1, 90, 90);
    let history = stall_first_wire(&f, &mut wide, Some(&mut slow)).await;
    f.evict(60, 98);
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
    f.evict(60, 98);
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
async fn lookahead_does_not_keep_a_cancelled_point_or_scan_alive() {
    let f = warm_history().await;
    let tip = f.mock.pause_next_read_rows(None).await;
    let narrow = f.open_active(100, 90, 90);
    tip.wait_for_arrival().await;
    let mut wide = f.open_active(1, 90, 90);
    let history = stall_first_wire(&f, &mut wide, None).await;
    let retained = {
        let scope = Scope {
            table: TABLE.into(),
            policy: Policy::immutable(Projection::All),
            retry: Default::default(),
            stats: Stats::default(),
        };
        let mut state = f.cache().shards[0].lock();
        let row = state.resident.lookup(&scope, &key(98)).unwrap().unwrap();
        Arc::downgrade(&row)
    };
    f.evict(98, 98);
    drop(narrow);
    tip.wait_for_drop().await;
    assert!(retained.upgrade().is_some());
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
        let (lo, hi) = if reverse { (81, 84) } else { (45, 48) };
        f.evict(lo, hi);
        first.release();
        assert_eq!(collect(rows).await, expected[8..]);
        let calls = f.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].row_keys,
            expected[8..11].iter().copied().map(key).collect::<Vec<_>>()
        );
        assert_eq!(calls[1].reversed, reverse);
        assert_eq!(calls[1].rows_limit, 10);
        assert_eq!(calls[1].row_ranges, [singleton(needed)]);
    }
}
