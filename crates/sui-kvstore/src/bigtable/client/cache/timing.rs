// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::cell::RefCell;
use std::ops::{Deref, DerefMut};
use std::time::Instant;

use super::State;

thread_local! {
    static SAMPLES: RefCell<Option<Vec<(u64, u64)>>> = const { RefCell::new(None) };
}

pub(super) fn start() {
    SAMPLES.set(Some(Vec::new()));
}

pub(super) fn sample_count() -> usize {
    SAMPLES.with_borrow(|samples| samples.as_ref().unwrap().len())
}

/// Returns (wait, hold) in nanoseconds for each shard lock on this worker thread.
pub(super) fn finish() -> Vec<(u64, u64)> {
    SAMPLES.take().unwrap()
}

pub(super) type ShardGuard<'a> = Timed<parking_lot::RwLockWriteGuard<'a, State>>;

pub(super) struct Timed<G> {
    guard: Option<G>,
    times: Option<(Instant, Instant)>,
}

pub(super) fn begin() -> Option<Instant> {
    SAMPLES.with_borrow(|samples| samples.is_some().then(Instant::now))
}

pub(super) fn timed<G>(guard: G, start: Option<Instant>) -> Timed<G> {
    Timed {
        guard: Some(guard),
        times: start.map(|start| (start, Instant::now())),
    }
}

impl<G: Deref> Deref for Timed<G> {
    type Target = G::Target;

    fn deref(&self) -> &Self::Target {
        self.guard.as_deref().unwrap()
    }
}

impl<G: DerefMut> DerefMut for Timed<G> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.guard.as_deref_mut().unwrap()
    }
}

impl<G> Drop for Timed<G> {
    fn drop(&mut self) {
        let Some((start, acquired)) = self.times else {
            return;
        };
        let held = acquired.elapsed();
        drop(self.guard.take());
        let wait = acquired.duration_since(start);
        let sample = (wait.as_nanos() as u64, held.as_nanos() as u64);
        SAMPLES.with_borrow_mut(|samples| samples.as_mut().unwrap().push(sample));
    }
}

#[test]
fn contention_counts_waiters_by_mode() {
    use std::thread;
    use std::time::Duration;

    let metrics = super::KvMetrics::new(&prometheus::Registry::new());
    let cache = super::Cache::new(1 << 20, Some(&metrics));
    let shard = &cache.shards[0];
    let reads = metrics.cache_lock_contentions.with_label_values(&["read"]);
    let writes = metrics.cache_lock_contentions.with_label_values(&["write"]);

    start();
    drop(shard.read());
    drop(shard.lock());
    assert_eq!(finish().len(), 2);
    assert_eq!((reads.get(), writes.get()), (0, 0));

    let wait_for_contention = |counter: &prometheus::IntCounter| {
        let start = Instant::now();
        while counter.get() == 0 {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(1));
        }
    };
    thread::scope(|threads| {
        let _held = shard.lock();
        threads.spawn(|| drop(shard.read()));
        wait_for_contention(&reads);
        assert_eq!(writes.get(), 0);
        threads.spawn(|| drop(shard.lock()));
        wait_for_contention(&writes);
    });
    assert_eq!((reads.get(), writes.get()), (1, 1));
}
