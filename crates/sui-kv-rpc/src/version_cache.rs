// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Simulation version answers, valid from the lookup checkpoint through the last applied
//! version watermark, or until the first batch that may have changed the object.
//!
//! The wire cache below this one shares equal scans. Each miss remembers the generation
//! and checks change history at its own checkpoint before filling. Cancellation leaves
//! nothing to clean up.

use std::collections::BTreeMap;

use anyhow::ensure;
use lru_slab::LruSlab;
use parking_lot::Mutex;
use prometheus::IntCounter;
use prometheus::IntCounterVec;
use prometheus::IntGauge;
use prometheus::Registry;
use prometheus::register_int_counter_vec_with_registry;
use sui_kvstore::ObjectStatus;
use sui_kvstore::tables::objects::{ObjectRow, ObjectTombstone};
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;

pub(crate) const MIN_CAPACITY_BYTES: usize = 4096;
const MAX_HISTORY_BYTES: usize = 16 << 20;

/// A removal is a versioned row, distinct from an empty scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Version {
    Live(SequenceNumber),
    Removed(SequenceNumber, ObjectTombstone),
}

type VersionAtCheckpoint = Option<Version>;

/// A miss never holds the cache lock across the scan. A scan outside coverage
/// uses ordinary checkpoint caching and cannot publish a mapping.
pub(crate) struct Miss<'a> {
    cache: &'a VersionCache,
    id: ObjectID,
    checkpoint: u64,
    generation: Option<u64>,
    outcome: &'static str,
}

impl Miss<'_> {
    pub(crate) fn covered(&self) -> bool {
        self.generation.is_some()
    }

    pub(crate) fn fill(self, row: Option<&(SequenceNumber, ObjectRow)>) {
        let version = row.map(|(v, row)| match row {
            ObjectRow::Live(_) => Version::Live(*v),
            ObjectRow::Tombstone(removal) => Version::Removed(*v, *removal),
        });
        self.complete(version);
    }

    fn complete(self, answer: VersionAtCheckpoint) {
        self.cache.metrics.lookup(self.outcome, answer);
        if let Some(generation) = self.generation {
            self.cache
                .commit(self.id, self.checkpoint, answer, generation);
        }
    }
}

pub(crate) struct VersionCache {
    state: Mutex<State>,
    metrics: Metrics,
}

struct State {
    generation: u64,
    through: Option<u64>,
    residents: Index<Interval>,
    /// Every change in (floor, through] has evidence in `changes`. Only the last batch
    /// naming each ID matters: we reject a fill rather than infer an interval from it.
    floor: u64,
    changes: Index<u64>,
}

struct Interval {
    generation: u64,
    valid_from: u64,
    valid_until_exclusive: Option<u64>,
    answer: VersionAtCheckpoint,
}

impl Interval {
    fn contains(&self, generation: u64, checkpoint: u64) -> bool {
        self.generation == generation
            && self.valid_from <= checkpoint
            && self
                .valid_until_exclusive
                .is_none_or(|end| checkpoint < end)
    }
}

/// Each map entry owns one slot. Only reads touch resident recency; in the history
/// index only writes touch recency, so eviction discards the oldest evidence first.
struct Index<T> {
    slots: LruSlab<(ObjectID, T)>,
    by_id: BTreeMap<ObjectID, u32>,
}

impl<T> Index<T> {
    // Allow a root node even for a single ID. Non-root std B-tree nodes hold at least
    // five keys, with space for eleven pairs and twelve child pointers. Charge three
    // pairs and four pointers per key in addition to the slab value and its two links.
    const ROOT_BYTES: usize = 512;
    const SLOT_BYTES: usize = size_of::<Option<(ObjectID, T)>>()
        + 2 * size_of::<u32>()
        + 3 * size_of::<(ObjectID, u32)>()
        + 4 * size_of::<usize>();

    fn new(bytes: usize) -> Self {
        let capacity = ((bytes - Self::ROOT_BYTES) / Self::SLOT_BYTES).min((u32::MAX - 1) as usize);
        Self {
            slots: LruSlab::with_capacity(capacity as u32),
            by_id: BTreeMap::new(),
        }
    }

    fn peek(&self, id: &ObjectID) -> Option<&T> {
        let slot = *self.by_id.get(id)?;
        Some(&self.slots.peek(slot).1)
    }

    fn insert(&mut self, id: ObjectID, value: T) -> Option<T> {
        if let Some(&slot) = self.by_id.get(&id) {
            self.slots.get_mut(slot).1 = value;
            return None;
        }
        let evicted = if self.slots.len() == self.slots.capacity() {
            let (victim, value) = self.slots.remove(self.slots.lru().unwrap());
            self.by_id.remove(&victim);
            Some(value)
        } else {
            None
        };
        self.by_id.insert(id, self.slots.insert((id, value)));
        evicted
    }
}

impl VersionCache {
    pub(crate) fn new(capacity_bytes: usize, registry: &Registry) -> Self {
        assert!(capacity_bytes >= MIN_CAPACITY_BYTES);
        let history_bytes = (capacity_bytes / 4).min(MAX_HISTORY_BYTES);
        let resident_bytes = capacity_bytes - history_bytes - size_of::<Self>();
        Self {
            state: Mutex::new(State {
                generation: 0,
                through: None,
                residents: Index::new(resident_bytes),
                floor: 0,
                changes: Index::new(history_bytes),
            }),
            metrics: Metrics::new(registry),
        }
    }

    /// Reclaim old slots lazily. Every verified baseline is at least as high as all
    /// prior changes, so retained timestamps cannot exclude a fill at or above the floor.
    pub(crate) fn reset(&self, through: Option<u64>) {
        let mut state = self.state.lock();
        state.generation += 1;
        state.through = through;
        state.floor = through.unwrap_or_default();
        self.metrics.retained.set(0);
    }

    pub(crate) fn advance(&self, from: u64, through: u64, packed_ids: &[u8]) -> anyhow::Result<()> {
        let (ids, remainder) = packed_ids.as_chunks::<{ ObjectID::LENGTH }>();
        ensure!(
            remainder.is_empty() && through > from,
            "invalid version change batch"
        );
        let mut state = self.state.lock();
        ensure!(
            state.through == Some(from),
            "non-contiguous version change batch"
        );
        let generation = state.generation;
        let mut evictions = 0;
        for &bytes in ids {
            let id = ObjectID::new(bytes);
            if let Some(&slot) = state.residents.by_id.get(&id) {
                // A union over (F,T] could name a change as early as F+1. Batches are
                // contiguous, so the first close is always the earliest one.
                let interval = &mut state.residents.slots.peek_mut(slot).1;
                if interval.generation == generation {
                    interval.valid_until_exclusive.get_or_insert(from + 1);
                }
            }
            if let Some(old) = state.changes.insert(id, through) {
                evictions += 1;
                state.floor = state.floor.max(old);
            }
        }
        state.through = Some(through);
        self.metrics.history_evictions.inc_by(evictions);
        self.metrics.retained.set((through - state.floor) as i64);
        Ok(())
    }

    /// A hit authorizes a point read of a live version, or answers a removal or
    /// absence directly. Only a successful bounded scan may complete a miss.
    pub(crate) fn lookup(
        &self,
        id: ObjectID,
        checkpoint: u64,
    ) -> Result<VersionAtCheckpoint, Miss<'_>> {
        // A large invalidation must not block a runtime thread past its read deadline.
        // If busy, read at the caller's exact bound without admitting a fill.
        let mut outcome = "miss";
        let generation = if let Some(mut state) = self.state.try_lock() {
            let covered = state.through.is_some_and(|high| checkpoint <= high);
            if covered
                && let Some(&slot) = state.residents.by_id.get(&id)
                && state
                    .residents
                    .slots
                    .peek(slot)
                    .1
                    .contains(state.generation, checkpoint)
            {
                let answer = state.residents.slots.get_mut(slot).1.answer;
                drop(state);
                self.metrics.lookup("hit", answer);
                return Ok(answer);
            }
            covered.then_some(state.generation)
        } else {
            outcome = "busy";
            None
        };
        Err(Miss {
            cache: self,
            id,
            checkpoint,
            generation,
            outcome,
        })
    }

    fn commit(&self, id: ObjectID, checkpoint: u64, answer: VersionAtCheckpoint, generation: u64) {
        let Some(mut state) = self.state.try_lock() else {
            self.metrics.rejected.with_label_values(&["busy"]).inc();
            return;
        };
        let rejection = if generation != state.generation {
            Some("reset")
        } else if checkpoint < state.floor {
            Some("expired")
        } else if state
            .changes
            .peek(&id)
            .is_some_and(|&last| last > checkpoint)
        {
            Some("changed")
        } else {
            state
                .residents
                .peek(&id)
                .is_some_and(|entry| {
                    entry.generation == generation && entry.valid_from >= checkpoint
                })
                .then_some("newer")
        };
        if let Some(reason) = rejection {
            drop(state);
            self.metrics.rejected.with_label_values(&[reason]).inc();
            return;
        }
        let entry = Interval {
            generation,
            valid_from: checkpoint,
            valid_until_exclusive: None,
            answer,
        };
        if state.residents.insert(id, entry).is_some() {
            self.metrics.resident_evictions.inc();
        }
    }
}

struct Metrics {
    lookups: IntCounterVec,
    rejected: IntCounterVec,
    resident_evictions: IntCounter,
    history_evictions: IntCounter,
    retained: IntGauge,
}

impl Metrics {
    fn new(registry: &Registry) -> Self {
        let evictions = register_int_counter_vec_with_registry!(
            "kv_rpc_version_cache_evictions_total",
            "Simulation version cache slots reclaimed under capacity pressure.",
            &["index"],
            registry,
        )
        .unwrap();
        Self {
            lookups: register_int_counter_vec_with_registry!(
                "kv_rpc_version_cache_lookups_total",
                "Successful simulation version lookups by cache outcome and typed answer.",
                &["outcome", "result"],
                registry,
            )
            .unwrap(),
            rejected: register_int_counter_vec_with_registry!(
                "kv_rpc_version_cache_rejected_fills_total",
                "Completed simulation version reads not admitted to the cache.",
                &["reason"],
                registry,
            )
            .unwrap(),
            resident_evictions: evictions.with_label_values(&["residents"]),
            history_evictions: evictions.with_label_values(&["history"]),
            retained: prometheus::register_int_gauge_with_registry!(
                "kv_rpc_version_cache_retained_checkpoints",
                "Checkpoints of complete change history available for version fills.",
                registry,
            )
            .unwrap(),
        }
    }

    fn lookup(&self, outcome: &str, answer: VersionAtCheckpoint) {
        let kind = match answer {
            None => "absent",
            Some(Version::Live(_)) => "live",
            Some(Version::Removed(_, removal)) => match removal.status {
                ObjectStatus::Deleted => "deleted",
                ObjectStatus::Wrapped => "wrapped",
                ObjectStatus::Live => unreachable!("tombstone with live status"),
            },
        };
        self.lookups.with_label_values(&[outcome, kind]).inc();
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;

    use super::*;

    const X: ObjectID = ObjectID::from_single_byte(1);
    const Y: ObjectID = ObjectID::from_single_byte(2);

    fn cache() -> VersionCache {
        let cache = VersionCache::new(MIN_CAPACITY_BYTES, &Registry::new());
        cache.reset(Some(100));
        cache
    }

    fn live(version: u64) -> VersionAtCheckpoint {
        Some(Version::Live(SequenceNumber::from_u64(version)))
    }

    fn miss(
        cache: &VersionCache,
        id: ObjectID,
        checkpoint: u64,
        answer: VersionAtCheckpoint,
    ) -> impl Future<Output = anyhow::Result<VersionAtCheckpoint>> {
        let fill = cache
            .lookup(id, checkpoint)
            .expect_err("unexpected cache hit");
        async move {
            fill.complete(answer);
            Ok(answer)
        }
    }

    async fn hit(cache: &VersionCache, id: ObjectID, checkpoint: u64, answer: VersionAtCheckpoint) {
        assert_eq!(cache.lookup(id, checkpoint).ok(), Some(answer));
    }

    #[tokio::test]
    async fn only_the_first_close_counts_and_neither_bound_is_inferred() {
        let cache = cache();
        miss(&cache, X, 100, live(8)).await.unwrap();
        miss(&cache, Y, 100, None).await.unwrap();
        assert_eq!(miss(&cache, X, 99, live(7)).await.unwrap(), live(7));
        // A read ahead of coverage cannot fill even if the watermark catches up.
        let ahead = miss(&cache, ObjectID::MAX, 105, None);
        cache.advance(100, 105, &[]).unwrap();
        ahead.await.unwrap();
        miss(&cache, ObjectID::MAX, 105, live(1)).await.unwrap();
        let duplicate = [X.into_bytes(); 2];
        cache.advance(105, 110, duplicate.as_flattened()).unwrap();
        cache.advance(110, 111, X.as_ref()).unwrap();
        hit(&cache, X, 100, live(8)).await;
        hit(&cache, X, 105, live(8)).await;
        hit(&cache, Y, 111, None).await;
        for c in [106, 107, 110] {
            assert_eq!(miss(&cache, X, c, live(9)).await.unwrap(), live(9));
        }
        hit(&cache, X, 105, live(8)).await;
        miss(&cache, X, 111, live(10)).await.unwrap();
        assert_eq!(miss(&cache, X, 105, live(8)).await.unwrap(), live(8));
        hit(&cache, X, 111, live(10)).await;
    }

    #[tokio::test]
    async fn reads_between_invalidation_and_publication_see_the_new_history() {
        let cache = cache();
        miss(&cache, X, 100, None).await.unwrap();
        cache
            .advance(100, 101, [X.into_bytes(), Y.into_bytes()].as_flattened())
            .unwrap();
        // A request can still be admitted at 100 until the writer publishes 101.
        hit(&cache, X, 100, None).await;
        miss(&cache, Y, 100, None).await.unwrap();
        for id in [X, Y] {
            assert_eq!(miss(&cache, id, 101, live(1)).await.unwrap(), live(1));
        }
    }

    #[tokio::test]
    async fn busy_lookups_and_fills_do_not_block_or_admit() {
        let cache = cache();
        let pending = miss(&cache, X, 100, None);
        let bypassed = {
            let _guard = cache.state.lock();
            let bypassed = miss(&cache, Y, 100, live(2));
            assert_eq!(pending.now_or_never().unwrap().unwrap(), None);
            bypassed
        };
        assert_eq!(bypassed.await.unwrap(), live(2));
        miss(&cache, X, 100, None).await.unwrap();
        miss(&cache, Y, 100, live(2)).await.unwrap();
    }

    #[tokio::test]
    async fn delayed_and_historical_fills_require_complete_evidence() {
        let cache = cache();
        let changed = miss(&cache, X, 100, None);
        let unchanged = miss(&cache, Y, 100, live(5));
        cache.advance(100, 105, X.as_ref()).unwrap();
        assert_eq!(changed.await.unwrap(), None);
        assert_eq!(unchanged.await.unwrap(), live(5));
        hit(&cache, Y, 105, live(5)).await;
        assert_eq!(miss(&cache, X, 103, live(1)).await.unwrap(), live(1));
        miss(&cache, X, 105, live(2)).await.unwrap();

        let other = ObjectID::MAX;
        let expired = miss(&cache, other, 105, None);
        let capacity = cache.state.lock().changes.slots.capacity();
        for i in 0..=capacity {
            let c = 105 + u64::from(i);
            cache
                .advance(c, c + 1, ObjectID::from_single_byte(10 + i as u8).as_ref())
                .unwrap();
        }
        let high = 106 + u64::from(capacity);
        assert_eq!(expired.await.unwrap(), None);
        assert_eq!(miss(&cache, other, 105, None).await.unwrap(), None);
        // The floor is inclusive. Evicting history does not invalidate residents.
        miss(&cache, other, 106, None).await.unwrap();
        hit(&cache, other, high, None).await;
        hit(&cache, Y, high, live(5)).await;
    }

    #[tokio::test]
    async fn same_height_reset_and_legacy_recovery_fence_pending_fills_not_fresh_ones() {
        let cache = cache();
        cache.advance(100, 101, X.as_ref()).unwrap();
        for legacy in [false, true] {
            let pending = miss(&cache, Y, 101, None);
            if legacy {
                cache.reset(None);
            }
            cache.reset(Some(101));
            pending.await.unwrap();
            miss(&cache, Y, 101, None).await.unwrap();
            miss(&cache, X, 101, live(1)).await.unwrap();
            hit(&cache, X, 101, live(1)).await;
            cache.reset(Some(101));
        }
        let capacity = cache.state.lock().changes.slots.capacity();
        for i in 0..capacity {
            let c = 101 + u64::from(i);
            let id = ObjectID::from_single_byte(10 + i as u8);
            cache.advance(c, c + 1, id.as_ref()).unwrap();
        }
        miss(&cache, X, 101, live(1)).await.unwrap();
        hit(&cache, X, 101 + u64::from(capacity), live(1)).await;
    }

    #[tokio::test]
    async fn delayed_fills_preserve_newer_residents_but_can_refill_after_eviction() {
        let cache = cache();
        let old = miss(&cache, X, 100, live(3));
        let delayed = miss(&cache, X, 100, live(3));
        cache.advance(100, 101, &[]).unwrap();
        miss(&cache, X, 101, live(3)).await.unwrap();
        old.await.unwrap();
        // A hit at the older bound would mean the delayed fill replaced the newer entry.
        miss(&cache, X, 100, live(3)).await.unwrap();
        miss(&cache, Y, 101, None).await.unwrap();
        let historical = miss(&cache, Y, 100, None);
        let capacity = cache.state.lock().residents.slots.capacity();
        for i in 0..capacity {
            miss(&cache, ObjectID::from_single_byte(10 + i as u8), 101, None)
                .await
                .unwrap();
        }
        delayed.await.unwrap();
        historical.await.unwrap();
        // Both scans are still valid, whether the newer entry existed when they began or not.
        hit(&cache, X, 100, live(3)).await;
        hit(&cache, Y, 100, None).await;
        hit(&cache, X, 101, live(3)).await;
        hit(&cache, Y, 101, None).await;
    }

    #[tokio::test]
    async fn evicting_a_dead_or_closed_slot_does_not_cancel_its_refresh() {
        for reset in [false, true] {
            let cache = cache();
            miss(&cache, X, 100, None).await.unwrap();
            if reset {
                cache.reset(Some(101));
            } else {
                cache.advance(100, 101, X.as_ref()).unwrap();
            }
            let refresh = miss(&cache, X, 101, live(1));
            let capacity = cache.state.lock().residents.slots.capacity();
            for i in 0..capacity {
                miss(&cache, ObjectID::from_single_byte(10 + i as u8), 101, None)
                    .await
                    .unwrap();
            }
            refresh.await.unwrap();
            hit(&cache, X, 101, live(1)).await;
        }
    }

    #[tokio::test]
    async fn writes_neither_allocate_answers_nor_promote_them() {
        let cache = cache();
        let capacity = cache.state.lock().residents.slots.capacity();
        miss(&cache, X, 100, live(4)).await.unwrap();
        miss(&cache, Y, 100, None).await.unwrap();
        for i in 2..capacity {
            miss(&cache, ObjectID::from_single_byte(10 + i as u8), 100, None)
                .await
                .unwrap();
        }
        cache.advance(100, 101, ObjectID::MAX.as_ref()).unwrap();
        cache.advance(101, 102, X.as_ref()).unwrap();
        assert_eq!(cache.metrics.resident_evictions.get(), 0);
        miss(&cache, ObjectID::MAX, 102, live(5)).await.unwrap();
        assert_eq!(cache.metrics.resident_evictions.get(), 1);
        hit(&cache, Y, 102, None).await;
        miss(&cache, X, 100, live(4)).await.unwrap();
    }

    #[tokio::test]
    async fn reset_and_discontinuity_fence_old_reads() {
        let cache = cache();
        miss(&cache, X, 100, live(2)).await.unwrap();
        let pending = miss(&cache, Y, 100, None);
        for (from, through, ids) in [
            (101, 102, X.as_ref()),
            (99, 101, X.as_ref()),
            (100, 100, X.as_ref()),
            (100, 101, &X.as_ref()[..31]),
        ] {
            assert!(cache.advance(from, through, ids).is_err());
        }
        hit(&cache, X, 100, live(2)).await;
        cache.reset(Some(100));
        assert_eq!(pending.await.unwrap(), None);
        miss(&cache, Y, 100, None).await.unwrap();
        miss(&cache, X, 100, live(2)).await.unwrap();
        cache.reset(None);
        for _ in 0..2 {
            miss(&cache, X, 100, live(2)).await.unwrap();
        }
        assert!(cache.advance(100, 101, &[]).is_err());
    }
}
