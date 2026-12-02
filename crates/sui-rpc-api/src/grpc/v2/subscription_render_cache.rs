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
//! Design invariants:
//! - **Zero cost for unique masks:** active masks are interned and refcounted;
//!   when only one subscriber uses a mask, rendering bypasses the cache so
//!   one-off or adversarial masks neither lock nor populate it.
//! - **Light-mask isolation:** cache keys include the canonical read mask and
//!   concurrent misses coalesce asynchronously (`tokio::sync::watch`) rather
//!   than blocking worker threads, so light-mask streams never wait on heavy
//!   renders.
//! - **Bounded slow-consumer memory:** completed entries live in a
//!   byte-weighted `moka` cache with a hard cap and an entry-size ceiling, and
//!   misses far behind the observed checkpoint tip render directly without
//!   inserting or evicting hot tip entries.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use sui_rpc::field::FieldMaskTree;
use tokio::sync::watch;

use crate::subscription::SubscriptionCheckpoint;
use crate::subscription::SubscriptionKind;

/// Total weighted byte cap for completed pre-encoded subscription payloads.
const RENDER_CACHE_CAPACITY_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum size of a single cached entry (one quarter of capacity) so one
/// unusually large checkpoint cannot flush the rest of the cache. Concurrent
/// waiters still share an oversized render through the in-flight table.
const MAX_CACHEABLE_ENTRY_BYTES: u64 = RENDER_CACHE_CAPACITY_BYTES / 4;

/// Fixed per-entry weight added on top of payload bytes so empty or tiny
/// frames still count against capacity and cannot accumulate unboundedly.
const ENTRY_OVERHEAD_BYTES: usize = 128;

/// Maximum checkpoint lag behind the observed tip for which a cache miss is
/// coalesced and inserted. Subscribers trailing further behind still read
/// existing hits, but render misses directly so slow consumers do not evict
/// hot tip entries.
const CACHE_CHECKPOINT_WINDOW: u64 = 16;

/// Distinguishes checkpoint sources whose wire payloads can differ at the same
/// sequence number (a locally built validator checkpoint carries no quorum
/// signature, whereas a certified checkpoint does).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum CheckpointOrigin {
    Certified,
    LocallyBuilt,
}

impl From<&SubscriptionCheckpoint> for CheckpointOrigin {
    fn from(checkpoint: &SubscriptionCheckpoint) -> Self {
        match checkpoint {
            SubscriptionCheckpoint::Certified(_) => Self::Certified,
            SubscriptionCheckpoint::LocallyBuilt(_) => Self::LocallyBuilt,
        }
    }
}

/// Compact, copyable key for one pre-encoded subscription payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RenderCacheKey {
    Checkpoint {
        origin: CheckpointOrigin,
        checkpoint: u64,
        mask_id: u64,
    },
    Transaction {
        origin: CheckpointOrigin,
        checkpoint: u64,
        tx_index: u32,
        mask_id: u64,
    },
    Event {
        origin: CheckpointOrigin,
        checkpoint: u64,
        tx_index: u32,
        event_index: u32,
        mask_id: u64,
    },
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
        let wildcard = mask.contains("*");
        let paths = if wildcard {
            Vec::new()
        } else {
            mask.to_field_mask().paths
        };
        Self {
            kind,
            wildcard,
            paths,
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

/// Active subscription's registration of its canonical read mask.
///
/// Held for the lifetime of the stream so the cache knows how many live
/// subscribers share this mask and reclaims the intern table entry once the
/// last one disconnects.
pub(crate) struct MaskGuard {
    id: u64,
    canonical: CanonicalMask,
    subscribers: Arc<AtomicUsize>,
    table: Arc<Mutex<MaskTable>>,
}

impl MaskGuard {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn is_shared(&self) -> bool {
        self.subscribers.load(Ordering::Relaxed) > 1
    }
}

impl Drop for MaskGuard {
    fn drop(&mut self) {
        if self.subscribers.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut table = self.table.lock().unwrap();
            if table
                .by_mask
                .get(&self.canonical)
                .is_some_and(|entry| entry.subscribers.load(Ordering::Acquire) == 0)
            {
                table.by_mask.remove(&self.canonical);
            }
        }
    }
}

type InflightMap = HashMap<RenderCacheKey, Arc<watch::Sender<Option<Bytes>>>>;

/// Removes an in-flight entry if the leader finishes or unwinds on panic.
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
    masks: Arc<Mutex<MaskTable>>,
    highest_checkpoint: AtomicU64,
    max_entry_bytes: u64,
    checkpoint_window: u64,
}

impl SubscriptionRenderCache {
    pub(crate) fn new() -> Self {
        Self::with_limits(
            RENDER_CACHE_CAPACITY_BYTES,
            MAX_CACHEABLE_ENTRY_BYTES,
            CACHE_CHECKPOINT_WINDOW,
        )
    }

    fn with_limits(capacity_bytes: u64, max_entry_bytes: u64, checkpoint_window: u64) -> Self {
        let completed = moka::sync::Cache::builder()
            .max_capacity(capacity_bytes)
            .weigher(|_, bytes: &Bytes| {
                u32::try_from(bytes.len().saturating_add(ENTRY_OVERHEAD_BYTES)).unwrap_or(u32::MAX)
            })
            .build();
        Self {
            completed,
            inflight: Mutex::new(HashMap::new()),
            masks: Arc::new(Mutex::new(MaskTable::default())),
            highest_checkpoint: AtomicU64::new(0),
            max_entry_bytes,
            checkpoint_window,
        }
    }

    /// Intern `mask` for `kind` and return a guard that keeps its active
    /// subscriber count incremented until the stream ends.
    pub(crate) fn register_mask(&self, kind: SubscriptionKind, mask: &FieldMaskTree) -> MaskGuard {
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
            table: Arc::clone(&self.masks),
        }
    }

    /// Record that a stream is processing `checkpoint`, advancing the tip used
    /// to keep lagging slow consumers from polluting the cache.
    pub(crate) fn observe_checkpoint(&self, checkpoint: u64) {
        if checkpoint > self.highest_checkpoint.load(Ordering::Relaxed) {
            self.highest_checkpoint
                .fetch_max(checkpoint, Ordering::Relaxed);
        }
    }

    /// Return the pre-encoded payload for `key`, sharing work across concurrent
    /// and subsequent subscribers that hold an equivalent mask.
    pub(crate) async fn get_or_render(
        &self,
        mask: &MaskGuard,
        key: RenderCacheKey,
        checkpoint: u64,
        render: impl FnOnce() -> Bytes,
    ) -> Bytes {
        if !mask.is_shared() {
            return render();
        }

        if let Some(bytes) = self.completed.get(&key) {
            return bytes;
        }

        let tip = self.highest_checkpoint.load(Ordering::Relaxed);
        if checkpoint.saturating_add(self.checkpoint_window) < tip {
            return render();
        }

        let mut render = Some(render);
        loop {
            enum Action {
                Hit(Bytes),
                Wait(watch::Receiver<Option<Bytes>>),
                Lead(Arc<watch::Sender<Option<Bytes>>>),
            }

            let action = {
                let mut inflight = self.inflight.lock().unwrap();
                if let Some(bytes) = self.completed.get(&key) {
                    Action::Hit(bytes)
                } else if let Some(tx) = inflight.get(&key) {
                    Action::Wait(tx.subscribe())
                } else {
                    let tx = Arc::new(watch::Sender::new(None));
                    inflight.insert(key, Arc::clone(&tx));
                    Action::Lead(tx)
                }
            };

            match action {
                Action::Hit(bytes) => return bytes,
                Action::Wait(mut rx) => {
                    if let Ok(guard) = rx.wait_for(|value| value.is_some()).await {
                        return guard.as_ref().expect("wait_for matched Some").clone();
                    }
                    // The leader unwound before publishing; loop to retry.
                }
                Action::Lead(tx) => {
                    let _guard = InflightGuard {
                        inflight: &self.inflight,
                        key,
                    };
                    let bytes = (render.take().expect("leader renders once"))();
                    if (bytes.len() as u64) <= self.max_entry_bytes {
                        self.completed.insert(key, bytes.clone());
                    }
                    tx.send_replace(Some(bytes.clone()));
                    return bytes;
                }
            }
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

    fn tx_key(checkpoint: u64, tx_index: u32, mask_id: u64) -> RenderCacheKey {
        RenderCacheKey::Transaction {
            origin: CheckpointOrigin::Certified,
            checkpoint,
            tx_index,
            mask_id,
        }
    }

    #[test]
    fn canonical_mask_normalizes_ordering_redundancy_and_wildcards() {
        let cache = SubscriptionRenderCache::new();

        // Different field orders and redundant nested paths map to one ID.
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest,effects"));
        let g2 = cache.register_mask(
            SubscriptionKind::Transactions,
            &mask("effects,effects.status,digest"),
        );
        assert_eq!(g1.id(), g2.id());
        assert!(g1.is_shared());
        assert!(g2.is_shared());

        // Different subscription kinds do not collide even with identical paths.
        let g_ev = cache.register_mask(SubscriptionKind::Events, &mask("digest,effects"));
        assert_ne!(g1.id(), g_ev.id());
        assert!(!g_ev.is_shared());

        // Wildcard masks match each other and stay distinct from an empty mask.
        let w1 = cache.register_mask(SubscriptionKind::Transactions, &mask("*"));
        let w2 = cache.register_mask(SubscriptionKind::Transactions, &mask("*,digest"));
        let empty = cache.register_mask(SubscriptionKind::Transactions, &FieldMaskTree::default());
        assert_eq!(w1.id(), w2.id());
        assert_ne!(w1.id(), empty.id());
        assert!(w1.is_shared());
        assert!(!empty.is_shared());
    }

    #[test]
    fn mask_guard_reclaims_entry_when_last_subscriber_drops() {
        let cache = SubscriptionRenderCache::new();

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
        let cache = SubscriptionRenderCache::new();
        let guard = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let key = tx_key(10, 0, guard.id());
        let renders = AtomicUsize::new(0);

        let first = cache
            .get_or_render(&guard, key, 10, || {
                renders.fetch_add(1, Ordering::Relaxed);
                Bytes::from_static(b"payload")
            })
            .await;
        let second = cache
            .get_or_render(&guard, key, 10, || {
                renders.fetch_add(1, Ordering::Relaxed);
                Bytes::from_static(b"payload")
            })
            .await;

        assert_eq!(first, Bytes::from_static(b"payload"));
        assert_eq!(second, Bytes::from_static(b"payload"));
        assert_eq!(renders.load(Ordering::Relaxed), 2);
        assert!(cache.completed.get(&key).is_none());
    }

    #[tokio::test]
    async fn shared_mask_renders_once_and_serves_cached_bytes() {
        let cache = SubscriptionRenderCache::new();
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest,effects"));
        let g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("effects,digest"));
        let key = tx_key(10, 0, g1.id());
        let renders = AtomicUsize::new(0);

        let a = cache
            .get_or_render(&g1, key, 10, || {
                renders.fetch_add(1, Ordering::Relaxed);
                Bytes::from_static(b"encoded-tx")
            })
            .await;
        let b = cache
            .get_or_render(&g2, key, 10, || {
                renders.fetch_add(1, Ordering::Relaxed);
                Bytes::from_static(b"should-not-run")
            })
            .await;

        assert_eq!(a, Bytes::from_static(b"encoded-tx"));
        assert_eq!(b, Bytes::from_static(b"encoded-tx"));
        assert_eq!(renders.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_miss_coalesces_to_single_render() {
        let cache = Arc::new(SubscriptionRenderCache::new());
        let g1 = Arc::new(cache.register_mask(SubscriptionKind::Transactions, &mask("digest")));
        let g2 = Arc::new(cache.register_mask(SubscriptionKind::Transactions, &mask("digest")));
        let g3 = Arc::new(cache.register_mask(SubscriptionKind::Transactions, &mask("digest")));
        let key = tx_key(42, 3, g1.id());

        let renders = Arc::new(AtomicUsize::new(0));
        let entered_render = Arc::new(Barrier::new(2));
        let release_render = Arc::new(Barrier::new(2));

        let c1 = Arc::clone(&cache);
        let r1 = Arc::clone(&renders);
        let entered = Arc::clone(&entered_render);
        let release = Arc::clone(&release_render);
        let leader = tokio::spawn(async move {
            c1.get_or_render(&g1, key, 42, move || {
                r1.fetch_add(1, Ordering::SeqCst);
                entered.wait();
                release.wait();
                Bytes::from_static(b"coalesced")
            })
            .await
        });

        // Wait until the leader is inside `render()` and has registered the
        // in-flight slot before launching followers.
        entered_render.wait();

        let followers: Vec<_> = [g2, g3]
            .into_iter()
            .map(|guard| {
                let c = Arc::clone(&cache);
                let r = Arc::clone(&renders);
                tokio::spawn(async move {
                    c.get_or_render(&guard, key, 42, move || {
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
        let g1 = Arc::new(cache.register_mask(SubscriptionKind::Transactions, &mask("digest")));
        let g2 = Arc::new(cache.register_mask(SubscriptionKind::Transactions, &mask("digest")));
        let key = tx_key(50, 0, g1.id());

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let c1 = Arc::clone(&cache);
        let e1 = Arc::clone(&entered);
        let r1 = Arc::clone(&release);
        let leader = tokio::spawn(async move {
            c1.get_or_render(&g1, key, 50, move || {
                e1.wait();
                r1.wait();
                panic!("simulated render failure");
            })
            .await
        });

        entered.wait();

        let c2 = Arc::clone(&cache);
        let follower = tokio::spawn(async move {
            c2.get_or_render(&g2, key, 50, || Bytes::from_static(b"recovered"))
                .await
        });

        cache.wait_for_inflight_waiters(key, 1).await;
        release.wait();

        assert!(leader.await.unwrap_err().is_panic());
        assert_eq!(follower.await.unwrap(), Bytes::from_static(b"recovered"));
        assert!(cache.inflight.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn lagging_checkpoint_miss_does_not_populate_or_evict_cache() {
        let cache = SubscriptionRenderCache::with_limits(1024, 512, 4);
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));
        let _g2 = cache.register_mask(SubscriptionKind::Transactions, &mask("digest"));

        cache.observe_checkpoint(100);
        let tip_key = tx_key(100, 0, g1.id());
        let _ = cache
            .get_or_render(&g1, tip_key, 100, || Bytes::from(vec![1u8; 400]))
            .await;

        // Checkpoint 90 is outside the 4-checkpoint window behind tip 100.
        let stale_key = tx_key(90, 0, g1.id());
        let stale = cache
            .get_or_render(&g1, stale_key, 90, || Bytes::from(vec![2u8; 400]))
            .await;
        assert_eq!(stale.len(), 400);
        assert!(cache.completed.get(&stale_key).is_none());
        assert!(cache.completed.get(&tip_key).is_some());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_entry_coalesces_inflight_without_evicting_cache() {
        let cache = Arc::new(SubscriptionRenderCache::with_limits(1024, 256, 16));
        let g1 = Arc::new(cache.register_mask(SubscriptionKind::Checkpoints, &mask("*")));
        let g2 = Arc::new(cache.register_mask(SubscriptionKind::Checkpoints, &mask("*")));

        let normal_key = RenderCacheKey::Checkpoint {
            origin: CheckpointOrigin::Certified,
            checkpoint: 1,
            mask_id: g1.id(),
        };
        let _ = cache
            .get_or_render(&g1, normal_key, 1, || Bytes::from(vec![7u8; 100]))
            .await;

        let big_key = RenderCacheKey::Checkpoint {
            origin: CheckpointOrigin::Certified,
            checkpoint: 2,
            mask_id: g1.id(),
        };
        let renders = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));

        let c1 = Arc::clone(&cache);
        let g1_clone = Arc::clone(&g1);
        let r1 = Arc::clone(&renders);
        let e1 = Arc::clone(&entered);
        let rel1 = Arc::clone(&release);
        let leader = tokio::spawn(async move {
            c1.get_or_render(&g1_clone, big_key, 2, move || {
                r1.fetch_add(1, Ordering::SeqCst);
                e1.wait();
                rel1.wait();
                Bytes::from(vec![9u8; 500])
            })
            .await
        });

        entered.wait();
        let c2 = Arc::clone(&cache);
        let r2 = Arc::clone(&renders);
        let follower = tokio::spawn(async move {
            c2.get_or_render(&g2, big_key, 2, move || {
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
        assert!(cache.completed.get(&normal_key).is_some());
    }

    #[tokio::test]
    async fn certified_and_locally_built_origins_do_not_alias() {
        let cache = SubscriptionRenderCache::new();
        let g1 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("signature"));
        let _g2 = cache.register_mask(SubscriptionKind::Checkpoints, &mask("signature"));

        let certified_key = RenderCacheKey::Checkpoint {
            origin: CheckpointOrigin::Certified,
            checkpoint: 7,
            mask_id: g1.id(),
        };
        let local_key = RenderCacheKey::Checkpoint {
            origin: CheckpointOrigin::LocallyBuilt,
            checkpoint: 7,
            mask_id: g1.id(),
        };

        let cert = cache
            .get_or_render(&g1, certified_key, 7, || Bytes::from_static(b"with-sig"))
            .await;
        let local = cache
            .get_or_render(&g1, local_key, 7, || Bytes::from_static(b"no-sig"))
            .await;

        assert_eq!(cert, Bytes::from_static(b"with-sig"));
        assert_eq!(local, Bytes::from_static(b"no-sig"));
    }

    #[tokio::test]
    async fn byte_capacity_bounds_resident_entries_including_empty_payloads() {
        let capacity = (ENTRY_OVERHEAD_BYTES * 4) as u64;
        let cache = SubscriptionRenderCache::with_limits(capacity, capacity, 100);
        let g1 = cache.register_mask(SubscriptionKind::Transactions, &FieldMaskTree::default());
        let _g2 = cache.register_mask(SubscriptionKind::Transactions, &FieldMaskTree::default());

        for i in 0..32u32 {
            let key = tx_key(1, i, g1.id());
            let _ = cache.get_or_render(&g1, key, 1, Bytes::new).await;
        }
        cache.completed.run_pending_tasks();

        assert!(cache.completed.entry_count() <= 4);
    }
}
