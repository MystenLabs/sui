// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::cell::RefCell;
use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard};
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

pub(super) struct ShardGuard<'a> {
    guard: Option<MutexGuard<'a, State>>,
    times: Option<(Instant, Instant)>,
}

pub(super) fn lock(state: &Mutex<State>) -> ShardGuard<'_> {
    let start = SAMPLES.with_borrow(|samples| samples.is_some().then(Instant::now));
    timed(state.lock().unwrap(), start)
}

pub(super) fn try_lock(state: &Mutex<State>) -> Option<ShardGuard<'_>> {
    let start = SAMPLES.with_borrow(|samples| samples.is_some().then(Instant::now));
    Some(timed(state.try_lock().ok()?, start))
}

fn timed(guard: MutexGuard<'_, State>, start: Option<Instant>) -> ShardGuard<'_> {
    ShardGuard {
        guard: Some(guard),
        times: start.map(|start| (start, Instant::now())),
    }
}

impl Deref for ShardGuard<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        self.guard.as_deref().unwrap()
    }
}

impl DerefMut for ShardGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.guard.as_deref_mut().unwrap()
    }
}

impl Drop for ShardGuard<'_> {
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
