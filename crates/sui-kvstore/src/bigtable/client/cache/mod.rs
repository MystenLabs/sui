// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Read subscriptions above the resumable transport. The client supplies all facts about
//! the data. The cache only orders byte keys, compares certificates and projects cells.

mod disk;
mod interval;
mod resident;
mod scan;
mod wire;

/// Lazy readers retain the next row and one more for a reader descheduled across a pull.
pub(super) const LAZY_RETENTION: usize = 2;

#[cfg(test)]
mod contention;
#[cfg(test)]
mod semantics;
#[cfg(test)]
mod ssd_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod timing;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Result;
use bytes::Bytes;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use futures::stream::BoxStream;
use parking_lot::RwLock;
use prometheus::IntCounter;
use tonic::Status;

use super::BigTableClient;
use super::KvMetrics;
use super::ReadRowsRequest;
use super::RowSet;
use super::TimestampedRow;
use interval::{Cut, Interval};
use resident::Resident;
use scan::Scan;
#[cfg(test)]
use timing::ShardGuard;
use wire::Slot;
use wire::Wire;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Projection {
    All,
    Columns(Vec<Bytes>),
    Exact(Vec<u8>),
    AsOf { identity: Vec<u8>, end_micros: i64 },
}

impl Projection {
    fn covers(&self, required: &Self) -> bool {
        match (self, required) {
            (Self::All, Self::Columns(_)) => true,
            (Self::Columns(have), Self::Columns(need)) => {
                need.iter().all(|c| have.binary_search(c).is_ok())
            }
            _ => self == required,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Stamp {
    Immutable,
    /// Progress of two independent writers of one row. A single writer uses zero for the second.
    Through(u64, u64),
    Bounded {
        observed: u64,
        required: u64,
    },
    Volatile,
}

impl Stamp {
    fn covers(self, required: Self) -> bool {
        match (self, required) {
            (Self::Volatile, _) | (_, Self::Volatile) => false,
            (Self::Immutable, _) => true,
            (_, Self::Immutable) => false,
            (Self::Through(a, b), Self::Through(x, y)) => a >= x && b >= y,
            (Self::Bounded { observed, .. }, Self::Through(x, y)) => observed >= x && y == 0,
            (
                Self::Through(a, _) | Self::Bounded { observed: a, .. },
                Self::Bounded { required, .. },
            ) => a >= required,
        }
    }

    fn same_requirement(self, other: Self) -> bool {
        match (self, other) {
            (Self::Bounded { required: a, .. }, Self::Bounded { required: b, .. }) => a == b,
            _ => self == other,
        }
    }

    /// A stored fact records what the read observed, not what its caller needed.
    fn certified(self) -> Self {
        match self {
            Self::Bounded { observed, .. } => Self::Through(observed, 0),
            stamp => stamp,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct Facts {
    pub(super) row: Stamp,
    pub(super) gap: Stamp,
}

impl Facts {
    fn same_requirements(&self, other: &Self) -> bool {
        self.row.same_requirement(other.row) && self.gap.same_requirement(other.gap)
    }

    fn covers(&self, other: &Self) -> bool {
        self.row.covers(other.row) && self.gap.covers(other.gap)
    }
}

/// Every point and every range that can cover it must name the same partition.
/// The partition selects a lock, never the identity of a cached fact.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Partition {
    Table,
    Key,
    Prefix(usize),
}

type AdjacentKeys = fn(&[u8], &[u8]) -> bool;

#[derive(Clone, Debug)]
pub(super) struct Policy {
    pub(super) partition: Partition,
    pub(super) projection: Projection,
    pub(super) facts: Facts,
    /// A scan has at most one override, for its active key. Batches can have many.
    pub(super) overrides: BTreeMap<Bytes, Facts>,
    /// Closed singleton ranges use the same gap certificate as point lookups.
    pub(super) share_singletons: bool,
    /// The caller can certify that no valid row key lies between two bounds.
    pub(super) adjacent: Option<AdjacentKeys>,
    /// None for callers that drain a bounded batch.
    pub(super) retention: Option<usize>,
}

impl Policy {
    pub(super) fn immutable(projection: Projection) -> Self {
        Self {
            partition: Partition::Table,
            projection,
            facts: Facts {
                row: Stamp::Immutable,
                gap: Stamp::Immutable,
            },
            overrides: BTreeMap::new(),
            share_singletons: false,
            adjacent: None,
            retention: None,
        }
    }

    // A merged scan can contain hits certified only to its admitted bound.
    // Advancing the writer does not change that bound or the caller's needs.
    fn same_scan(&self, other: &Self, bounds: &Interval) -> bool {
        // A resumed scan can exclude the original active key.
        self.projection == other.projection
            && self.partition == other.partition
            && self.retention == other.retention
            && self.facts.same_requirements(&other.facts)
            && self.overrides.iter().all(|(key, facts)| {
                !bounds.contains(key)
                    || other
                        .overrides
                        .get(key)
                        .is_some_and(|other| facts.same_requirements(other))
            })
            && other
                .overrides
                .keys()
                .all(|key| !bounds.contains(key) || self.overrides.contains_key(key))
    }

    fn explicit_key<'a>(&'a self, bounds: &'a Interval) -> Option<&'a Bytes> {
        if self.share_singletons
            && let (Cut::Before(start), Cut::After(end)) = (&bounds.start, &bounds.end)
            && start == end
        {
            return Some(start);
        }
        self.overrides.keys().find(|key| bounds.contains(key))
    }

    fn empty(&self, start: &Cut, end: &Cut) -> bool {
        start >= end
            || matches!((start, end), (Cut::After(a), Cut::Before(b))
            if self.adjacent.is_some_and(|adjacent| adjacent(a, b)))
    }

    /// For adjacent keys (a,b] is exactly b. Keeping it explicit lets a
    /// point subscriber join the leading read.
    fn uncovered(&self, start: &Cut, end: &Cut) -> Option<Interval> {
        if self.empty(start, end) {
            return None;
        }
        if let (Cut::After(a), Cut::After(b)) = (start, end)
            && self.adjacent.is_some_and(|adjacent| adjacent(a, b))
        {
            return Some(Interval::point(b.clone()));
        }
        Some(Interval {
            start: start.clone(),
            end: end.clone(),
        })
    }

    fn accepts_gap(&self, range: &Interval, stamp: Stamp) -> bool {
        if let (Cut::Before(start), Cut::After(end)) = (&range.start, &range.end)
            && start == end
        {
            return stamp.covers(self.facts(start).gap);
        }
        stamp.covers(self.facts.gap)
            && self
                .overrides
                .iter()
                .all(|(key, facts)| !range.contains(key) || stamp.covers(facts.gap))
    }

    fn replayable(&self) -> bool {
        self.facts.gap != Stamp::Volatile
    }

    fn lazy_replayable(&self) -> bool {
        self.retention.is_some() && self.replayable()
    }

    fn facts(&self, key: &Bytes) -> &Facts {
        self.overrides.get(key).unwrap_or(&self.facts)
    }
}

/// The caller can certify newer writer progress for a replacement scan without
/// changing the subscriber's bounds, projection or partition.
pub(super) type Refresh = Arc<dyn Fn(&BigTableClient, &Policy) -> Option<Policy> + Send + Sync>;

#[derive(Clone, Default)]
pub(super) struct Stats(Option<Arc<Labels>>);

#[derive(Clone)]
struct Labels {
    metrics: Arc<KvMetrics>,
    table: Arc<str>,
    shape: &'static str,
    freshness: &'static str,
    sealed: OnceLock<Stats>,
}

impl Stats {
    fn shape(request: &ReadRowsRequest) -> &'static str {
        match request.rows.as_ref().map_or(0, |r| r.row_keys.len()) {
            0 if request.rows_limit == 1 => "search",
            0 => "scan",
            1 => "point",
            _ => "batch",
        }
    }

    pub(super) fn bypass(
        client: &BigTableClient,
        table: &str,
        request: &ReadRowsRequest,
    ) -> WireStats {
        let (Some(_), Some(metrics)) = (&client.cache, &client.metrics) else {
            return WireStats::default();
        };
        let stats = Self(Some(Arc::new(Labels {
            metrics: metrics.clone(),
            table: table.into(),
            shape: Self::shape(request),
            freshness: "uncertified",
            sealed: OnceLock::new(),
        })));
        stats.count("bypass", 1);
        WireStats {
            current: stats,
            last_active: None,
        }
    }

    // Active queries can read sealed history without fetching the active key.
    // Share one set of labels across all sealed rows and gaps from this read.
    fn for_stamp(&self, stamp: Stamp) -> &Self {
        if let Some(l) = &self.0
            && l.freshness == "active"
            && stamp == Stamp::Immutable
        {
            l.sealed.get_or_init(|| {
                Self(Some(Arc::new(Labels {
                    metrics: l.metrics.clone(),
                    table: l.table.clone(),
                    shape: l.shape,
                    freshness: "sealed",
                    sealed: OnceLock::new(),
                })))
            })
        } else {
            self
        }
    }

    pub(super) fn wire_bytes(&self, direction: &str, bytes: usize) {
        if let Some(l) = &self.0 {
            l.metrics
                .cache_wire_bytes
                .with_label_values(&[&l.table, l.shape, l.freshness, direction])
                .inc_by(bytes as u64);
        }
    }

    pub(super) fn timer(&self) -> Option<prometheus::HistogramTimer> {
        self.0.as_ref().map(|l| {
            l.metrics
                .cache_latency
                .with_label_values(&[&l.table, l.shape, l.freshness])
                .start_timer()
        })
    }

    pub(super) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn count(&self, event: &str, amount: u64) {
        if let Some(l) = &self.0 {
            l.metrics
                .cache_events
                .with_label_values(&[&l.table, l.shape, l.freshness, event])
                .inc_by(amount);
        }
    }

    fn bytes(&self, state: &str, delta: i64) {
        if let Some(l) = &self.0 {
            l.metrics
                .cache_bytes
                .with_label_values(&[&l.table, l.shape, l.freshness, state])
                .add(delta as f64);
        }
    }

    fn resident(&self, delta: i64) {
        self.bytes("resident", delta);
    }
}

struct Scope {
    table: Arc<str>,
    retry: super::ReadRowsRetryConfig,
    policy: Policy,
    stats: Stats,
}

impl Scope {
    fn stats_for_key(&self, key: &Bytes) -> &Stats {
        self.stats.for_stamp(self.policy.facts(key).row)
    }
}

/// A retry reads a suffix in delivery order. Once the last active key
/// is behind the cursor, all subsequent traffic is sealed history.
#[derive(Default)]
pub(super) struct WireStats {
    pub(super) current: Stats,
    last_active: Option<Bytes>,
}

impl WireStats {
    pub(super) fn resume_after(&mut self, key: &Bytes, reversed: bool) {
        if let Some(last) = &self.last_active
            && if reversed { key <= last } else { key >= last }
        {
            self.current = self.current.for_stamp(Stamp::Immutable).clone();
            self.last_active = None;
        }
    }
}

/// A row owns its buffers independently of the gRPC message. Accounting follows the
/// allocation, not the number of subscribers referencing it.
struct Row {
    key: Bytes,
    cells: Vec<(Bytes, Bytes)>,
    timestamp: i64,
    stats: Stats,
    weight: usize,
    shared: OnceLock<Box<[Arc<Payload>]>>,
}

/// One charge per contributing read, not per cell or subscriber. Only immutable
/// projection merges share buffers between distinct rows.
struct Payload {
    stats: Stats,
    bytes: usize,
}

impl Drop for Payload {
    fn drop(&mut self) {
        self.stats.bytes("outstanding", -(self.bytes as i64));
    }
}

impl Row {
    fn new((key, cells, timestamp): TimestampedRow, stats: &Stats) -> Arc<Self> {
        let cells: Vec<_> = cells
            .into_iter()
            .map(|(q, v)| (Bytes::copy_from_slice(&q), Bytes::copy_from_slice(&v)))
            .collect();
        let payload = key.len() + Self::cell_bytes(&cells);
        let weight = Self::row_weight(payload, cells.capacity(), 0);
        Self::from_detached(
            (Bytes::copy_from_slice(&key), cells, timestamp),
            stats,
            Default::default(),
            weight,
        )
    }

    fn cell_bytes(cells: &[(Bytes, Bytes)]) -> usize {
        cells.iter().map(|(k, v)| k.len() + v.len()).sum()
    }

    fn row_weight(payload: usize, capacity: usize, shared_parts: usize) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + payload
            + capacity * size_of::<(Bytes, Bytes)>()
            + shared_parts
                * (size_of::<Arc<Payload>>() + size_of::<Payload>() + 2 * size_of::<usize>())
    }

    fn from_detached(
        (key, cells, timestamp): TimestampedRow,
        stats: &Stats,
        shared: OnceLock<Box<[Arc<Payload>]>>,
        weight: usize,
    ) -> Arc<Self> {
        let row = Arc::new(Self {
            key,
            cells,
            timestamp,
            stats: stats.clone(),
            weight,
            shared,
        });
        row.stats.bytes("outstanding", row.private_weight() as i64);
        row
    }

    fn share(&self, bytes: usize) -> &[Arc<Payload>] {
        self.shared.get_or_init(|| {
            Box::new([Arc::new(Payload {
                stats: self.stats.clone(),
                bytes,
            })])
        })
    }

    fn try_merge(
        &self,
        incoming: &Self,
        previous_columns: &[Bytes],
        budget: usize,
    ) -> Option<Arc<Self>> {
        // Keep every existing buffer, including the key. Only new qualifiers
        // share storage with the incoming row; duplicates stay private to it.
        let mut cells = self.cells.clone();
        cells.extend(
            incoming
                .cells
                .iter()
                .filter(|(q, _)| previous_columns.binary_search(q).is_err())
                .cloned(),
        );
        let existing = self.key.len() + Self::cell_bytes(&self.cells);
        let added = Self::cell_bytes(&cells[self.cells.len()..]);
        let shared_parts = if self.stats.enabled() || incoming.stats.enabled() {
            self.shared.get().map_or(1, |parts| parts.len()) + usize::from(added != 0)
        } else {
            0
        };
        // Sharing commits the payload charge for the lifetime of each row.
        // A rejected union must leave both rows independently reusable.
        let weight = Self::row_weight(existing + added, cells.capacity(), shared_parts);
        if weight > budget {
            return None;
        }
        let shared = if shared_parts != 0 {
            let mut parts = self.share(existing).to_vec();
            if added != 0 {
                parts.extend_from_slice(incoming.share(added));
            }
            OnceLock::from(parts.into_boxed_slice())
        } else {
            OnceLock::new()
        };
        cells.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Some(Self::from_detached(
            (
                self.key.clone(),
                cells,
                self.timestamp.max(incoming.timestamp),
            ),
            &incoming.stats,
            shared,
            weight,
        ))
    }

    fn private_weight(&self) -> usize {
        self.weight
            - self.shared.get().map_or(0, |parts| {
                parts.iter().map(|part| part.bytes).sum::<usize>()
            })
    }

    fn weight(&self) -> usize {
        self.weight
    }

    // The resident index retires the old projection before admitting its union.
    fn outstanding(&self, delta: i64) {
        self.stats
            .bytes("outstanding", delta * self.private_weight() as i64);
        if let Some(parts) = self.shared.get() {
            for part in parts {
                part.stats.bytes("outstanding", delta * part.bytes as i64);
            }
        }
    }

    fn matches(&self, projection: &Projection) -> bool {
        match projection {
            Projection::Columns(cols) => self
                .cells
                .iter()
                .any(|(q, _)| cols.binary_search(q).is_ok()),
            _ => true,
        }
    }

    // Keep the original allocation in every buffer. Project only as ownership of
    // the cells passes to the decoder, not once per subscriber at publication.
    fn into_raw(mut self: Arc<Self>, projection: &Projection) -> TimestampedRow {
        let include = |(q, _): &(Bytes, Bytes)| match projection {
            Projection::Columns(cols) => cols.binary_search(q).is_ok(),
            _ => true,
        };
        let cells = match Arc::get_mut(&mut self) {
            Some(row) => {
                let mut cells = std::mem::take(&mut row.cells);
                if matches!(projection, Projection::Columns(_)) {
                    cells.retain(include);
                }
                cells
            }
            None if matches!(projection, Projection::Columns(_)) => {
                self.cells.iter().filter(|c| include(c)).cloned().collect()
            }
            None => self.cells.clone(),
        };
        (self.key.clone(), cells, self.timestamp)
    }
}

impl Drop for Row {
    fn drop(&mut self) {
        self.stats
            .bytes("outstanding", -(self.private_weight() as i64));
    }
}

type Step = Shared<BoxFuture<'static, ()>>;
type Answer = Result<Option<Arc<Row>>, Status>;
type Rows = BoxStream<'static, Result<TimestampedRow>>;

pub(super) struct Cache {
    disk: Option<disk::Disk>,
    #[cfg(disk_cache_serve)]
    disk_read_timeout: std::time::Duration,
    hash: RandomState,
    shards: Box<[Shard]>,
    reads: Arc<Limit>,
    keys: Arc<Limit>,
    scans: Arc<Limit>,
    #[cfg(test)]
    wire_lifetimes: Arc<()>,
    #[cfg(test)]
    started_scans: AtomicUsize,
}

/// A whole ordered table may occupy one shard. Share admission capacity across
/// shards so unrelated cold requests cannot exhaust a tiny per-table quota.
struct Limit {
    used: AtomicUsize,
    total: usize,
    reserved: usize,
}

struct Permit(Arc<Limit>);

impl Limit {
    fn new(total: usize, reserved: usize) -> Arc<Self> {
        assert!(reserved <= total);
        Arc::new(Self {
            total,
            reserved,
            used: AtomicUsize::new(0),
        })
    }

    fn acquire(self: &Arc<Self>, priority: bool) -> Option<Permit> {
        let limit = if priority {
            self.total
        } else {
            self.total - self.reserved
        };
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < limit).then_some(n + 1)
            })
            .ok()?;
        Some(Permit(self.clone()))
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct LockContentions {
    read: IntCounter,
    write: IntCounter,
}

struct Shard {
    state: RwLock<State>,
    contentions: Option<LockContentions>,
    // A pressure sweep can skip clean shards without touching their locks.
    cancelled: Arc<AtomicBool>,
    // A parked scan can outlive a failed input without ever publishing a row.
    failed_scans: AtomicBool,
}

type Points = HashMap<Arc<str>, BTreeMap<Bytes, Vec<wire::Registration>>>;

struct State {
    resident: Resident,
    points: Points,
    // Both indexes charge the weak registration until removal, including the
    // time between a subscriber cancelling and the next pressure sweep.
    scans: Vec<(Weak<Scan>, Permit)>,
}

#[cfg(not(test))]
type ShardGuard<'a> = parking_lot::RwLockWriteGuard<'a, State>;

impl Shard {
    fn lock(&self) -> ShardGuard<'_> {
        #[cfg(test)]
        let start = timing::begin();
        let guard = self.state.try_write().unwrap_or_else(|| {
            if let Some(contentions) = &self.contentions {
                contentions.write.inc();
            }
            self.state.write()
        });
        #[cfg(test)]
        let guard = timing::timed(guard, start);
        guard
    }

    fn read(&self) -> impl std::ops::Deref<Target = State> {
        #[cfg(test)]
        let start = timing::begin();
        let guard = self.state.try_read().unwrap_or_else(|| {
            if let Some(contentions) = &self.contentions {
                contentions.read.inc();
            }
            self.state.read()
        });
        #[cfg(test)]
        let guard = timing::timed(guard, start);
        guard
    }

    fn reclaim(&self, state: &mut State) {
        if self.cancelled.swap(false, Ordering::Acquire) {
            state.scans.retain(|(scan, _)| scan.strong_count() != 0);
            state.points.retain(|_, keys| {
                keys.retain(|_, slots| {
                    slots.retain(|entry| entry.slot.strong_count() > 0);
                    !slots.is_empty()
                });
                !keys.is_empty()
            });
        }
    }
}

impl Cache {
    pub(super) fn new(capacity: usize, metrics: Option<&KvMetrics>) -> Self {
        // Avoid fragmenting small budgets into shards too small to cache individual rows.
        let shards = (capacity >> 20).clamp(1, 256);
        Self::sharded(capacity, shards).with_metrics(metrics)
    }

    fn with_metrics(mut self, metrics: Option<&KvMetrics>) -> Self {
        if let Some(metrics) = metrics {
            let contentions = LockContentions {
                read: metrics.cache_lock_contentions.with_label_values(&["read"]),
                write: metrics.cache_lock_contentions.with_label_values(&["write"]),
            };
            for shard in &mut self.shards {
                shard.contentions = Some(contentions.clone());
            }
        }
        self
    }

    fn sharded(capacity: usize, count: usize) -> Self {
        const READS: usize = 1024;
        const KEYS: usize = 65_536;
        const RESERVED_FOR_POINTS_AND_LEADING_KEYS: usize = 64;
        Self::build(
            capacity,
            count,
            READS,
            KEYS,
            RESERVED_FOR_POINTS_AND_LEADING_KEYS,
        )
    }

    #[cfg(test)]
    fn with_limits(capacity: usize, reads: usize, keys: usize, reserved: usize) -> Self {
        Self::build(capacity, 1, reads, keys, reserved)
    }

    fn build(capacity: usize, count: usize, reads: usize, keys: usize, reserved: usize) -> Self {
        assert!(count > 0);
        let shards = (0..count)
            .map(|i| Shard {
                state: RwLock::new(State {
                    resident: Resident::new(capacity / count + usize::from(i < capacity % count)),
                    points: HashMap::new(),
                    scans: Vec::new(),
                }),
                contentions: None,
                cancelled: Arc::new(AtomicBool::new(false)),
                failed_scans: AtomicBool::new(false),
            })
            .collect();
        Self {
            disk: None,
            #[cfg(disk_cache_serve)]
            disk_read_timeout: std::time::Duration::from_millis(10),
            hash: RandomState::new(),
            shards,
            reads: Limit::new(reads, reserved),
            keys: Limit::new(keys, reserved),
            scans: Limit::new(reads, 0),
            #[cfg(test)]
            wire_lifetimes: Arc::new(()),
            #[cfg(test)]
            started_scans: AtomicUsize::new(0),
        }
    }

    fn shard_index(&self, scope: &Scope, key: &[u8]) -> usize {
        let identity = match &scope.policy.partition {
            Partition::Table => &[][..],
            Partition::Key => key,
            Partition::Prefix(n) => &key[..key.len().min(*n)],
        };
        self.hash.hash_one((&scope.table, identity)) as usize % self.shards.len()
    }

    /// Run before locking the target shard, including on cursor recovery and
    /// wire splits. A busy shard cannot block admission in an unrelated one.
    fn reclaim_under_pressure(&self, keys: usize, scan: bool) {
        let limit = if keys == 1 {
            self.keys.total
        } else {
            self.keys.total - self.keys.reserved
        };
        let keys_full =
            keys != 0 && self.keys.used.load(Ordering::Relaxed).saturating_add(keys) > limit;
        let scans_full = scan && self.scans.used.load(Ordering::Relaxed) >= self.scans.total;
        if keys_full || scans_full {
            for shard in &self.shards {
                if scans_full && shard.failed_scans.load(Ordering::Acquire) {
                    shard.reclaim_failed_scans();
                }
                if shard.cancelled.load(Ordering::Acquire)
                    && let Some(mut state) = shard.state.try_write()
                {
                    shard.reclaim(&mut state);
                }
            }
        }
    }

    fn key_permit(&self, index: usize, state: &mut State, priority: bool) -> Option<Permit> {
        self.keys.acquire(priority).or_else(|| {
            // A cancellation may race the pressure sweep, or the shard may have
            // been busy. Only reclaim locally while holding this shard's lock.
            self.shards[index].reclaim(state);
            self.keys.acquire(priority)
        })
    }

    #[cfg(test)]
    pub(super) fn started_scans(&self) -> usize {
        self.started_scans.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn live_wires(&self) -> usize {
        Arc::strong_count(&self.wire_lifetimes) - 1
    }

    #[cfg(test)]
    fn registrations(&self) -> (usize, usize) {
        for shard in &self.shards {
            shard.reclaim(&mut shard.lock());
        }
        (
            self.reads.used.load(Ordering::Relaxed),
            self.keys.used.load(Ordering::Relaxed),
        )
    }

    #[cfg(test)]
    pub(super) fn read(
        self: &Arc<Self>,
        client: &BigTableClient,
        table: &str,
        request: ReadRowsRequest,
        policy: Policy,
    ) -> Rows {
        self.read_with_refresh(client, table, request, policy, None)
    }

    pub(super) fn read_with_refresh(
        self: &Arc<Self>,
        client: &BigTableClient,
        table: &str,
        request: ReadRowsRequest,
        policy: Policy,
        refresh: Option<Refresh>,
    ) -> Rows {
        debug_assert!(Arc::ptr_eq(self, client.cache.as_ref().unwrap()));
        let Some(rows) = &request.rows else {
            return futures::stream::empty().boxed();
        };
        let points = !rows.row_keys.is_empty();
        if !points && rows.row_ranges.is_empty() {
            return futures::stream::empty().boxed();
        }
        let table: Arc<str> = table.into();
        let stats = Stats(client.metrics.as_ref().map(|metrics| {
            Arc::new(Labels {
                metrics: metrics.clone(),
                table: table.clone(),
                shape: Stats::shape(&request),
                sealed: OnceLock::new(),
                freshness: if policy.overrides.values().any(|f| f.row != Stamp::Immutable) {
                    "active"
                } else if !points && matches!(policy.facts.gap, Stamp::Bounded { .. }) {
                    "bounded"
                } else if policy.facts.row != Stamp::Immutable
                    || (!points && policy.facts.gap != Stamp::Immutable)
                {
                    "mutable"
                } else {
                    "sealed"
                },
            })
        }));
        let timer = stats.timer();
        let scope = Arc::new(Scope {
            table,
            retry: client.read_rows_retry,
            policy,
            stats,
        });
        if points {
            self.reclaim_under_pressure(rows.row_keys.len(), false);
            self.points(client, request, scope, timer)
        } else {
            self.scan(client, request, scope, refresh, timer)
        }
    }
}
