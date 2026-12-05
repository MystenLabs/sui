// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Bounded, async single-flight cache of pre-encoded subscription payloads.
//!
//! When multiple subscribers watch the same stream with equivalent read masks,
//! rendering each matched checkpoint, transaction, or event once into its
//! protobuf wire bytes avoids repeating Move layout resolution, JSON/display
//! rendering, proto struct allocation, cloning, and encoding for every
//! subscriber.
//!
//! Each [`SubscriptionRenderCache`] serves a single checkpoint source (either
//! certified checkpoints on a fullnode or locally built checkpoints on a
//! validator), paired 1:1 with the `SubscriptionServiceHandle` on `RpcService`.
//!
//! Design invariants:
//! - **Avoids cache overhead for unique masks:** active masks are interned and
//!   refcounted; when only one subscriber uses a mask, rendering bypasses the
//!   cache so one-off or adversarial masks neither lock nor populate it.
//! - **Light-mask isolation:** cache keys include the canonical read mask and
//!   concurrent misses coalesce asynchronously (`tokio::sync::watch`) rather
//!   than blocking worker threads, so light-mask streams never wait on heavy
//!   renders.
//! - **Bounded slow-consumer memory:** completed entries live in an LRU
//!   byte-weighted `moka` cache with an approximate byte cap and an entry-size
//!   ceiling, and misses far behind the observed checkpoint tip coalesce
//!   in-flight without inserting into the completed cache, so slow consumers
//!   cannot evict hot tip entries.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use sui_rpc::field::FieldMaskTree;
use tokio::sync::watch;

use crate::grpc::v2::ledger_service::get_checkpoint::CheckpointTooLarge;
use crate::subscription::SubscriptionKind;

/// Approximate weighted byte cap for completed pre-encoded subscription
/// payloads. Single entries larger than one quarter of capacity coalesce
/// in-flight without being inserted, so one huge checkpoint cannot flush the
/// cache.
const RENDER_CACHE_CAPACITY_BYTES: u64 = 64 * 1024 * 1024;

/// Fixed per-entry weight added on top of payload bytes to account for map
/// metadata and ensure empty or tiny frames still count against capacity.
const ENTRY_OVERHEAD_BYTES: usize = 256;

/// Maximum checkpoint lag behind the observed tip for which a cache miss is
/// inserted into the completed cache. Lagging misses still coalesce in-flight
/// and read existing hits, but skip insertion so slow consumers do not evict
/// hot tip entries from LRU.
const CACHE_CHECKPOINT_WINDOW: u64 = 16;

/// Within-checkpoint identity of one rendered subscription payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RenderItem {
    Checkpoint,
    Transaction { tx_index: u32 },
    Event { tx_index: u32, event_index: u32 },
}

/// Compact, copyable key for one pre-encoded subscription payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RenderCacheKey {
    mask_id: u64,
    checkpoint: u64,
    item: RenderItem,
}

/// Canonical representation of a validated read mask for one subscription kind.
///
/// Semantically identical masks (e.g., different path orderings or redundant
/// child paths under an already-selected parent) normalize to the same value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CanonicalMask {
    kind: SubscriptionKind,
    wildcard: bool,
    paths: Vec<String>,
}

impl CanonicalMask {
    fn new(kind: SubscriptionKind, mask: &FieldMaskTree) -> Self {
        // `FieldMaskTree::to_field_mask()` drops `wildcard: true` and yields an
        // empty path list, identical to an empty tree. `contains("*")` is true
        // iff `wildcard` is set because `"*"` is never stored as a child node.
        Self {
            kind,
            wildcard: mask.contains("*"),
            paths: mask.to_field_mask().paths,
        }
    }
}

struct MaskEntry {
    id: u64,
    subscribers: Arc<AtomicUsize>,
}

#[derive(Default)]
struct MaskTable {
    by_mask: HashMap<CanonicalMask, MaskEntry>,
    next_id: u64,
}

/// Active subscription's handle to its interned canonical read mask and shared
/// [`SubscriptionRenderCache`].
///
/// Held for the lifetime of the stream so the cache knows how many live
/// subscribers share this mask and reclaims the intern table entry once the
/// last one disconnects.
pub(crate) struct MaskGuard {
    id: u64,
    canonical: CanonicalMask,
    subscribers: Arc<AtomicUsize>,
    cache: Arc<SubscriptionRenderCache>,
}

impl MaskGuard {
    fn is_shared(&self) -> bool {
        self.subscribers.load(Ordering::Relaxed) > 1
    }

    /// Return the pre-encoded payload for `(checkpoint, item)` under this
    /// stream's mask, sharing work across concurrent and subsequent subscribers
    /// with equivalent masks. A render that refuses a checkpoint as too large
    /// gives the subscribers waiting on it the same refusal, and is not cached.
    pub(crate) async fn get_or_render(
        &self,
        checkpoint: u64,
        item: RenderItem,
        render: impl FnOnce() -> Rendered,
    ) -> Rendered {
        if !self.is_shared() {
            return render();
        }

        let key = RenderCacheKey {
            mask_id: self.id,
            checkpoint,
            item,
        };
        if let Some(bytes) = self.cache.completed.get(&key) {
            return Ok(bytes);
        }

        enum Action {
            Wait(watch::Receiver<Option<Rendered>>),
            Lead(watch::Sender<Option<Rendered>>),
        }

        let action = {
            let mut inflight = self.cache.inflight.lock().unwrap();
            if let Some(bytes) = self.cache.completed.get(&key) {
                return Ok(bytes);
            }
            if let Some(tx) = inflight.get(&key) {
                Action::Wait(tx.subscribe())
            } else {
                let tx = watch::Sender::new(None);
                inflight.insert(key, tx.clone());
                Action::Lead(tx)
            }
        };

        match action {
            Action::Wait(mut rx) => match rx.wait_for(|value| value.is_some()).await {
                Ok(guard) => guard.as_ref().expect("wait_for matched Some").clone(),
                // The leader unwound before publishing; fall back to rendering directly.
                Err(_) => render(),
            },
            Action::Lead(tx) => {
                let _guard = InflightGuard {
                    inflight: &self.cache.inflight,
                    key,
                };
                let rendered = render();
                if let Ok(bytes) = &rendered {
                    let tip = self
                        .cache
                        .highest_checkpoint
                        .fetch_max(checkpoint, Ordering::Relaxed)
                        .max(checkpoint);
                    if (bytes.len() as u64) <= self.cache.max_entry_bytes
                        && checkpoint.saturating_add(CACHE_CHECKPOINT_WINDOW) >= tip
                    {
                        self.cache.completed.insert(key, bytes.clone());
                    }
                }
                tx.send_replace(Some(rendered.clone()));
                rendered
            }
        }
    }
}

impl Drop for MaskGuard {
    fn drop(&mut self) {
        let mut table = self.cache.masks.lock().unwrap();
        if self.subscribers.fetch_sub(1, Ordering::Relaxed) == 1 {
            table.by_mask.remove(&self.canonical);
        }
    }
}

/// The outcome of one render: the payload's encoded bytes, or the refusal of a checkpoint too
/// large to send.
pub(crate) type Rendered = Result<Bytes, CheckpointTooLarge>;

type InflightMap = HashMap<RenderCacheKey, watch::Sender<Option<Rendered>>>;

/// Removes an in-flight entry when the leader finishes or unwinds on panic.
struct InflightGuard<'a> {
    inflight: &'a Mutex<InflightMap>,
    key: RenderCacheKey,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.inflight.lock().unwrap().remove(&self.key);
    }
}

/// Shared render deduplication cache owned by `RpcService` for subscription
/// streams.
pub(crate) struct SubscriptionRenderCache {
    completed: moka::sync::Cache<RenderCacheKey, Bytes>,
    inflight: Mutex<InflightMap>,
    masks: Mutex<MaskTable>,
    highest_checkpoint: AtomicU64,
    max_entry_bytes: u64,
}

impl SubscriptionRenderCache {
    pub(crate) fn new() -> Self {
        Self::with_capacity(RENDER_CACHE_CAPACITY_BYTES)
    }

    fn with_capacity(capacity_bytes: u64) -> Self {
        // Subscription keys advance monotonically with checkpoint height, so
        // fresh tip entries always have lower historical read frequency than
        // older entries. LRU admits every fresh tip entry and evicts the
        // oldest entries; TinyLFU would reject fresh tip entries once full.
        let completed = moka::sync::Cache::builder()
            .eviction_policy(moka::policy::EvictionPolicy::lru())
            .max_capacity(capacity_bytes)
            .weigher(|_, bytes: &Bytes| {
                u32::try_from(bytes.len().saturating_add(ENTRY_OVERHEAD_BYTES)).unwrap_or(u32::MAX)
            })
            .build();
        Self {
            completed,
            inflight: Mutex::new(HashMap::new()),
            masks: Mutex::new(MaskTable::default()),
            highest_checkpoint: AtomicU64::new(0),
            max_entry_bytes: capacity_bytes / 4,
        }
    }

    /// Intern `mask` for `kind` and return a guard that keeps its active
    /// subscriber count incremented until the stream ends.
    pub(crate) fn register_mask(
        self: &Arc<Self>,
        kind: SubscriptionKind,
        mask: &FieldMaskTree,
    ) -> MaskGuard {
        let canonical = CanonicalMask::new(kind, mask);
        let (id, subscribers) = {
            let mut table = self.masks.lock().unwrap();
            if let Some(entry) = table.by_mask.get(&canonical) {
                entry.subscribers.fetch_add(1, Ordering::Relaxed);
                (entry.id, Arc::clone(&entry.subscribers))
            } else {
                let id = table.next_id;
                table.next_id = table.next_id.checked_add(1).expect("mask id overflow");
                let subscribers = Arc::new(AtomicUsize::new(1));
                table.by_mask.insert(
                    canonical.clone(),
                    MaskEntry {
                        id,
                        subscribers: Arc::clone(&subscribers),
                    },
                );
                (id, subscribers)
            }
        };
        MaskGuard {
            id,
            canonical,
            subscribers,
            cache: Arc::clone(self),
        }
    }

    #[cfg(test)]
    pub(crate) fn cached_entry_count(&self) -> u64 {
        self.completed.run_pending_tasks();
        self.completed.entry_count()
    }

    #[cfg(test)]
    async fn wait_for_inflight_waiters(&self, key: RenderCacheKey, expected: usize) {
        loop {
            let count = self
                .inflight
                .lock()
                .unwrap()
                .get(&key)
                .map_or(0, |tx| tx.receiver_count());
            if count >= expected {
                return;
            }
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;

    use sui_rpc::field::FieldMask;
    use sui_rpc::field::FieldMaskUtil as _;

    use super::*;

    fn mask(spec: &str) -> FieldMaskTree {
        FieldMaskTree::from(FieldMask::from_str(spec))
    }

    fn key_for(guard: &MaskGuard, checkpoint: u64, item: RenderItem) -> RenderCacheKey {
        RenderCacheKey {
            mask_id: guard.id,
            checkpoint,
            item,
        }
    }

    impl MaskGuard {
        /// [`MaskGuard::get_or_render`] for a render that always succeeds.
        async fn get_or_render_bytes(
            &self,
            checkpoint: u64,
            item: RenderItem,
            render: impl FnOnce() -> Bytes,
        ) -> Bytes {
            self.get_or_render(checkpoint, item, || Ok(render()))
                .await
                .unwrap()
        }
    }

    #[test]
    fn canonical_mask_normalizes_ordering_redundancy_and_wildcards() {
        let cache = Arc::new(SubscriptionRenderCache::new());

        // Different field orders and redundant nested paths map to one ID.
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest,effects"));
        let g2 = cache.register_mask(
            SubscriptionKind::Transactions,
            &mask("effects,effects.status,digest"),
        );
        assert_eq!(g1.id, g2.id);
        assert!(g1.is_shared());
        assert!(g2.is_shared());

        // Different subscription kinds do not collide even with identical paths.
        let g_ev = cache.register_mask(SubscriptionKind::Events, &mask("digest,effects"));
        assert_ne!(g1.id, g_ev.id);
        assert!(!g_ev.is_shared());

        // Wildcard masks match each other and stay distinct from an empty mask.
        let w1 = cache.register_mask(SubscriptionKind::Transactions, &mask("*"));
        let w2 = cache.register_mask(SubscriptionKind::Transactions, &mask("*,digest"));
        let empty = cache.register_mask(SubscriptionKind::Transactions, &FieldMaskTree::default());
        assert_eq!(w1.id, w2.id);
        assert_ne!(w1.id, empty.id);
        assert!(w1.is_shared());
        assert!(!empty.is_shared());
    }

    #[test]
    fn mask_guard_reclaims_entry_when_last_subscriber_drops() {
        let cache = Arc::new(SubscriptionRenderCache::new());

        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        assert!(!g1.is_shared());
        assert_eq!(cache.masks.lock().unwrap().by_mask.len(), 1);

        let g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        assert!(g1.is_shared());
        assert!(g2.is_shared());
        assert_eq!(cache.masks.lock().unwrap().by_mask.len(), 1);

        drop(g1);
        assert!(!g2.is_shared());
        assert_eq!(cache.masks.lock().unwrap().by_mask.len(), 1);

        drop(g2);
        assert!(cache.masks.lock().unwrap().by_mask.is_empty());
    }

    #[tokio::test]
    async fn lone_subscriber_bypasses_cache() {
        let cache = Arc::new(SubscriptionRenderCache::new());
        let guard = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let item = RenderItem::Transaction { tx_index: 0 };
        let renders = AtomicUsize::new(0);

        let first = guard
            .get_or_render_bytes(10, item, || {
                renders.fetch_add(1, Ordering::Relaxed);
                Bytes::from_static(b"payload")
            })
            .await;
        let second = guard
            .get_or_render_bytes(10, item, || {
                renders.fetch_add(1, Ordering::Relaxed);
                Bytes::from_static(b"payload")
            })
            .await;

        assert_eq!(first, Bytes::from_static(b"payload"));
        assert_eq!(second, Bytes::from_static(b"payload"));
        assert_eq!(renders.load(Ordering::Relaxed), 2);
        assert!(cache.completed.get(&key_for(&guard, 10, item)).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_miss_coalesces_to_single_render() {
        let cache = Arc::new(SubscriptionRenderCache::new());
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let g3 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let item = RenderItem::Transaction { tx_index: 3 };
        let key = key_for(&g1, 42, item);

        let renders = Arc::new(AtomicUsize::new(0));
        let entered_render = Arc::new(Barrier::new(2));
        let release_render = Arc::new(Barrier::new(2));

        let r1 = Arc::clone(&renders);
        let entered = Arc::clone(&entered_render);
        let release = Arc::clone(&release_render);
        let leader = tokio::spawn(async move {
            g1.get_or_render_bytes(42, item, move || {
                r1.fetch_add(1, Ordering::SeqCst);
                entered.wait();
                release.wait();
                Bytes::from_static(b"coalesced")
            })
            .await
        });

        entered_render.wait();

        let followers: Vec<_> = [g2, g3]
            .into_iter()
            .map(|guard| {
                let r = Arc::clone(&renders);
                tokio::spawn(async move {
                    guard
                        .get_or_render_bytes(42, item, move || {
                            r.fetch_add(1, Ordering::SeqCst);
                            Bytes::from_static(b"duplicate")
                        })
                        .await
                })
            })
            .collect();

        cache.wait_for_inflight_waiters(key, 2).await;
        release_render.wait();

        assert_eq!(leader.await.unwrap(), Bytes::from_static(b"coalesced"));
        for follower in followers {
            assert_eq!(follower.await.unwrap(), Bytes::from_static(b"coalesced"));
        }
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert!(cache.inflight.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panicked_leader_releases_inflight_slot_for_waiter() {
        let cache = Arc::new(SubscriptionRenderCache::new());
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let item = RenderItem::Transaction { tx_index: 0 };
        let key = key_for(&g1, 50, item);

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let leader = tokio::spawn(async move {
            g1.get_or_render_bytes(50, item, move || {
                e1.wait();
                r1.wait();
                panic!("simulated render failure");
            })
            .await
        });

        entered.wait();

        let follower = tokio::spawn(async move {
            g2.get_or_render_bytes(50, item, || Bytes::from_static(b"recovered"))
                .await
        });

        cache.wait_for_inflight_waiters(key, 1).await;
        release.wait();

        assert!(leader.await.unwrap_err().is_panic());
        assert_eq!(follower.await.unwrap(), Bytes::from_static(b"recovered"));
        assert!(cache.inflight.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn too_large_refusal_reaches_waiters_without_being_cached() {
        let cache = Arc::new(SubscriptionRenderCache::new());
        let g1 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("*"));
        let g2 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("*"));
        let item = RenderItem::Checkpoint;
        let key = key_for(&g1, 60, item);
        let too_large = CheckpointTooLarge {
            sequence_number: 60,
            max_message_size: 10,
        };

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let leader = tokio::spawn(async move {
            let refused = g1
                .get_or_render(60, item, move || {
                    e1.wait();
                    r1.wait();
                    Err(too_large)
                })
                .await;
            (g1, refused)
        });

        entered.wait();

        let waiter_renders = Arc::new(AtomicUsize::new(0));
        let renders = Arc::clone(&waiter_renders);
        let waiter = tokio::spawn(async move {
            g2.get_or_render(60, item, move || {
                renders.fetch_add(1, Ordering::SeqCst);
                Ok(Bytes::from_static(b"waiter's own"))
            })
            .await
        });

        cache.wait_for_inflight_waiters(key, 1).await;
        release.wait();

        let (g1, refused) = leader.await.unwrap();
        assert_eq!(refused, Err(too_large));
        assert_eq!(waiter.await.unwrap(), Err(too_large));
        assert_eq!(waiter_renders.load(Ordering::SeqCst), 0);
        assert!(cache.inflight.lock().unwrap().is_empty());
        assert_eq!(cache.cached_entry_count(), 0);

        // The refusal is not cached, so the next request renders again.
        let _g3 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("*"));
        let rendered = g1
            .get_or_render(60, item, || Ok(Bytes::from_static(b"rendered again")))
            .await;
        assert_eq!(rendered, Ok(Bytes::from_static(b"rendered again")));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lagging_checkpoint_miss_coalesces_inflight_without_populating_cache() {
        let cache = Arc::new(SubscriptionRenderCache::new());
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let item = RenderItem::Transaction { tx_index: 0 };

        // Advance tip to checkpoint 100 and cache its entry.
        let _ = g1
            .get_or_render_bytes(100, item, || Bytes::from(vec![1u8; 400]))
            .await;

        // A checkpoint outside `CACHE_CHECKPOINT_WINDOW` behind tip 100: concurrent
        // lagging subscribers still coalesce in-flight, but the result is not inserted
        // into `completed`, leaving checkpoint 100 untouched.
        let tip_key = key_for(&g1, 100, item);
        let stale_cp = 100 - CACHE_CHECKPOINT_WINDOW - 1;
        let stale_key = key_for(&g1, stale_cp, item);
        let renders = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let r1 = Arc::clone(&renders);
        let e1 = Arc::clone(&entered);
        let rel1 = Arc::clone(&release);
        let leader = tokio::spawn(async move {
            g1.get_or_render_bytes(stale_cp, item, move || {
                r1.fetch_add(1, Ordering::SeqCst);
                e1.wait();
                rel1.wait();
                Bytes::from(vec![2u8; 400])
            })
            .await
        });

        entered.wait();
        let r2 = Arc::clone(&renders);
        let follower = tokio::spawn(async move {
            g2.get_or_render_bytes(stale_cp, item, move || {
                r2.fetch_add(1, Ordering::SeqCst);
                Bytes::from(vec![3u8; 400])
            })
            .await
        });

        cache.wait_for_inflight_waiters(stale_key, 1).await;
        release.wait();

        assert_eq!(leader.await.unwrap(), Bytes::from(vec![2u8; 400]));
        assert_eq!(follower.await.unwrap(), Bytes::from(vec![2u8; 400]));
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert!(cache.completed.get(&stale_key).is_none());
        assert!(cache.completed.get(&tip_key).is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_entry_coalesces_inflight_without_caching() {
        let cache = Arc::new(SubscriptionRenderCache::with_capacity(1024));
        let g1 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("*"));
        let g2 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("*"));

        let big_key = key_for(&g1, 2, RenderItem::Checkpoint);
        let renders = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let r1 = Arc::clone(&renders);
        let e1 = Arc::clone(&entered);
        let rel1 = Arc::clone(&release);
        let leader = tokio::spawn(async move {
            g1.get_or_render_bytes(2, RenderItem::Checkpoint, move || {
                r1.fetch_add(1, Ordering::SeqCst);
                e1.wait();
                rel1.wait();
                Bytes::from(vec![9u8; 500])
            })
            .await
        });

        entered.wait();
        let r2 = Arc::clone(&renders);
        let follower = tokio::spawn(async move {
            g2.get_or_render_bytes(2, RenderItem::Checkpoint, move || {
                r2.fetch_add(1, Ordering::SeqCst);
                Bytes::from(vec![0u8; 500])
            })
            .await
        });

        cache.wait_for_inflight_waiters(big_key, 1).await;
        release.wait();

        assert_eq!(leader.await.unwrap().len(), 500);
        assert_eq!(follower.await.unwrap().len(), 500);
        assert_eq!(renders.load(Ordering::SeqCst), 1);
        assert!(cache.completed.get(&big_key).is_none());
    }

    #[tokio::test]
    async fn byte_capacity_bounds_resident_entries_including_empty_payloads() {
        let capacity = (ENTRY_OVERHEAD_BYTES * 4) as u64;
        let cache = Arc::new(SubscriptionRenderCache::with_capacity(capacity));
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &FieldMaskTree::default());
        let _g2 = cache.register_mask(SubscriptionKind::Transactions, &FieldMaskTree::default());

        for tx_index in 0..32u32 {
            let _ = g1
                .get_or_render_bytes(1, RenderItem::Transaction { tx_index }, Bytes::new)
                .await;
        }
        assert!(cache.cached_entry_count() <= 4);
    }

    #[tokio::test]
    async fn lru_keeps_newest_entries_when_cache_exceeds_capacity() {
        let payload_len = 1024usize;
        let entry_weight = (payload_len + ENTRY_OVERHEAD_BYTES) as u64;
        let capacity = entry_weight * 50;
        let cache = Arc::new(SubscriptionRenderCache::with_capacity(capacity));
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest,effects"));
        let g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("effects,digest"));
        let item = RenderItem::Transaction { tx_index: 0 };

        // Stream 500 increasing checkpoints past the 50-entry capacity, each read
        // by both subscribers so older entries accumulate reads before newer ones
        // arrive.
        let total = 500u64;
        for cp in 1..=total {
            let rendered = g1
                .get_or_render_bytes(cp, item, || Bytes::from(vec![cp as u8; payload_len]))
                .await;
            let hit = g2
                .get_or_render_bytes(cp, item, || panic!("expected cached entry at cp {cp}"))
                .await;
            assert_eq!(hit, rendered);
            if cp % 25 == 0 {
                cache.completed.run_pending_tasks();
            }
        }
        cache.completed.run_pending_tasks();

        for cp in (total - 30)..=total {
            let key = key_for(&g1, cp, item);
            assert!(
                cache.completed.get(&key).is_some(),
                "newest checkpoint {cp} was evicted from full cache"
            );
        }
    }
}
