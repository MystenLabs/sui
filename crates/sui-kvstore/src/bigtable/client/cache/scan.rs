// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;

use prost::Message;

use super::super::RowRange;
use super::resident::{Access, Coverage, CoverageEnd};
use super::*;

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;

// Each lazy walk examines at most this many resident facts per lock, plus ties.
// A mixed burst can combine several walks into one physical request.
pub(super) const PREFIX_FACTS: usize = 64;

/// Logical scan identity. A detached reader keeps its own bounds and remaining
/// limit; neither is derived from how far a physical stream has advanced.
#[derive(Clone)]
struct Query {
    client: BigTableClient,
    refresh: Option<Refresh>,
    shard: usize,
    scope: Arc<Scope>,
    request: ReadRowsRequest,
}

#[derive(Clone, PartialEq, Eq)]
struct Cursor {
    bounds: Interval,
    left: Option<i64>,
}

impl Cursor {
    fn advance(&mut self, key: &Bytes, reversed: bool) {
        self.bounds.advance(key, reversed);
        if let Some(left) = &mut self.left {
            *left -= 1;
        }
    }

    fn seek(&mut self, at: Cut, reversed: bool) {
        if reversed {
            self.bounds.end = at;
        } else {
            self.bounds.start = at;
        }
    }

    fn done(&self) -> bool {
        self.left == Some(0) || self.bounds.start >= self.bounds.end
    }
}

/// The shared merge has no reader of its own. Its current operation owns the plan,
/// and subscribers own the operation only until delivery, overflow or cancellation.
pub(super) struct Scan {
    query: Arc<Query>,
    start: Cursor,
    inner: Mutex<Fanout>,
}

/// The first publication clears this flag when it removes the joinable registration.
/// Cancellation drops the step without acquiring a shard lock.
struct JoinWindow(Option<Arc<AtomicBool>>);

impl Drop for JoinWindow {
    fn drop(&mut self) {
        if let Some(cancelled) = &self.0 {
            cancelled.store(true, Ordering::Release);
        }
    }
}

struct Fanout {
    readers: Vec<Weak<Mutex<Buffer>>>,
    step: Step,
    wire: Weak<Wire>,
    point: Weak<Slot>,
}

// An admission check can acquire the last strong reference during cancellation.
// Keep those references until the shard lock is released.
#[derive(Default)]
struct Lookup {
    scans: Vec<Arc<Scan>>,
    wires: Vec<Arc<Wire>>,
    points: Vec<Arc<Slot>>,
}

impl Lookup {
    fn failed(&mut self, fanout: &Fanout) -> bool {
        if let Some(wire) = fanout.wire.upgrade() {
            let failed = wire.failed();
            self.wires.push(wire);
            if failed {
                return true;
            }
        }
        fanout.point.upgrade().is_some_and(|point| {
            let failed = point.failed();
            self.points.push(point);
            failed
        })
    }
}

impl Shard {
    pub(super) fn reclaim_failed_scans(&self) {
        let mut lookup = Lookup::default();
        let Some(mut state) = self.state.try_write() else {
            return;
        };
        if self.failed_scans.swap(false, Ordering::Acquire) {
            state.scans.retain(|(weak, _)| {
                let Some(scan) = weak.upgrade() else {
                    return false;
                };
                let failed = lookup.failed(&scan.inner.lock().unwrap());
                lookup.scans.push(scan);
                !failed
            });
        }
    }
}

impl Fanout {
    // Admission observes the same inputs as the current plan, without
    // keeping either operation alive past the reader's demand.
    fn track(&mut self, plan: &Plan) {
        self.wire = plan.wire.as_ref().map(Arc::downgrade).unwrap_or_default();
        self.point = plan.hot.as_ref().map(Arc::downgrade).unwrap_or_default();
    }

    fn attach(&mut self, scan: &Arc<Scan>, query: Arc<Query>, cursor: Cursor) -> Subscription {
        if self.readers.len() == self.readers.capacity() {
            self.readers.retain(|weak| weak.strong_count() != 0);
            // Leave room for a proportional number of joins before compacting again.
            self.readers.reserve(self.readers.len().max(1));
        }
        let buffer = Arc::new(Mutex::new(Buffer {
            after: AfterBuffer::Attached(scan.clone()),
            rows: VecDeque::new(),
        }));
        self.readers.push(Arc::downgrade(&buffer));
        Subscription {
            query,
            cursor,
            buffer,
        }
    }
}

struct Buffer {
    rows: VecDeque<Arc<Row>>,
    after: AfterBuffer,
}

enum AfterBuffer {
    Attached(Arc<Scan>),
    Resume,
    End(Result<(), Status>),
}

enum Demand {
    Initial,
    Resume,
}

struct Subscription {
    query: Arc<Query>,
    cursor: Cursor,
    buffer: Arc<Mutex<Buffer>>,
}

impl Query {
    fn cache(&self) -> &Arc<Cache> {
        self.client.cache.as_ref().unwrap()
    }

    fn state(&self) -> ShardGuard<'_> {
        self.cache().shards[self.shard].lock()
    }

    fn registration_state(&self, share: bool, bounds: &Interval) -> ShardGuard<'_> {
        self.cache().reclaim_under_pressure(
            usize::from(self.scope.policy.explicit_key(bounds).is_some()),
            share,
        );
        self.state()
    }

    fn refreshed(self: &Arc<Self>) -> Arc<Self> {
        let Some(policy) = self
            .refresh
            .as_ref()
            .and_then(|f| f(&self.client, &self.scope.policy))
        else {
            return self.clone();
        };
        let stats = if !self.scope.policy.overrides.is_empty() && policy.overrides.is_empty() {
            self.scope.stats.for_stamp(Stamp::Immutable).clone()
        } else {
            self.scope.stats.clone()
        };
        Arc::new(Self {
            scope: Arc::new(Scope {
                table: self.scope.table.clone(),
                retry: self.scope.retry,
                policy,
                stats,
            }),
            ..(**self).clone()
        })
    }

    fn subscribe(self: &Arc<Self>, cursor: Cursor, demand: Demand) -> Delivery {
        let event = match demand {
            Demand::Initial => "scan_read",
            Demand::Resume => "resume_read",
        };
        let policy = &self.scope.policy;
        let ready = if policy.lazy_replayable() {
            let chunk = Chunk::read(self, &cursor, event, PREFIX_FACTS);
            if chunk.complete() {
                return Delivery::resident(self.clone(), cursor, chunk, demand);
            }
            // An explicit miss may have been filled or acquired a pending source
            // since the read guard was released. Resolve it under registration.
            policy
                .explicit_key(&cursor.bounds)
                .is_none()
                .then_some(chunk)
        } else {
            None
        };

        // Publication must close registration under the same shard lock
        // before it can take the list of readers.
        let mut lookup = Lookup::default();
        let share = policy.replayable();
        let mut state = self.registration_state(share, &cursor.bounds);
        if share {
            state.scans.retain(|(s, _)| s.strong_count() != 0);
            for scan in state.scans.iter().filter_map(|(s, _)| s.upgrade()) {
                if scan.start == cursor
                    && scan.query.request.reversed == self.request.reversed
                    && scan.query.scope.table == self.scope.table
                    && scan.query.scope.retry == self.scope.retry
                    && scan.query.scope.policy.same_scan(policy, &cursor.bounds)
                {
                    let mut fanout = scan.inner.lock().unwrap();
                    if !lookup.failed(&fanout) {
                        self.scope.stats.count("scan_join", 1);
                        return Delivery::Shared(fanout.attach(&scan, self.clone(), cursor));
                    }
                }
                lookup.scans.push(scan);
            }
        }
        let chunk = if let Some(chunk) = ready {
            chunk
        } else {
            let (chunk, guard) = Chunk::build(self, &cursor, Some(state), event, PREFIX_FACTS);
            state = guard.unwrap();
            if policy.lazy_replayable() && chunk.complete() {
                drop(state);
                return Delivery::resident(self.clone(), cursor, chunk, demand);
            }
            chunk
        };
        let permit = share.then(|| self.cache().scans.acquire(true)).flatten();
        let plan = Plan::commit(
            self.clone(),
            cursor.clone(),
            Some(&mut state),
            event,
            share && permit.is_none(),
            chunk,
        );
        if matches!(demand, Demand::Initial) && plan.parts.is_empty() {
            self.scope.stats.count("empty_hit", 1);
        }
        let window = JoinWindow(
            permit
                .as_ref()
                .map(|_| self.cache().shards[self.shard].cancelled.clone()),
        );
        let wire = plan.eager_wire().cloned();
        let scan = Arc::new_cyclic(|weak| Scan {
            query: self.clone(),
            start: cursor,
            inner: Mutex::new(Fanout {
                readers: Vec::new(),
                wire: plan.wire.as_ref().map(Arc::downgrade).unwrap_or_default(),
                point: plan.hot.as_ref().map(Arc::downgrade).unwrap_or_default(),
                step: Scan::step(weak.clone(), plan, window),
            }),
        });
        if let Some(permit) = permit {
            state.scans.push((Arc::downgrade(&scan), permit));
        }
        let attached = scan
            .inner
            .lock()
            .unwrap()
            .attach(&scan, self.clone(), scan.start.clone());
        drop(state);
        drop(lookup);
        if let Some(wire) = wire {
            wire.start();
        }
        Delivery::Shared(attached)
    }
}

impl Scan {
    fn step(weak: Weak<Self>, mut plan: Plan, mut window: JoinWindow) -> Step {
        async move {
            let result = plan.pull(&weak).await;
            let Some(scan) = weak.upgrade() else { return };
            if window.0.take().is_some() {
                scan.query.state().scans.retain(|(s, _)| !s.ptr_eq(&weak));
            }
            let finished = !matches!(result, Ok(Some(_))) || plan.cursor.done();
            let readers = scan.publish(result, finished);
            // Readers select the step under buffer -> scan. Leave it in place
            // until publication has reached every buffer.
            if !finished {
                let next = Self::step(weak, plan, window);
                let mut fanout = scan.inner.lock().unwrap();
                fanout.readers = readers;
                fanout.step = next;
            }
        }
        .boxed()
        .shared()
    }

    fn publish(&self, result: Answer, finished: bool) -> Vec<Weak<Mutex<Buffer>>> {
        let mut readers = std::mem::take(&mut self.inner.lock().unwrap().readers);
        let policy = &self.query.scope.policy;
        readers.retain(|weak| {
            let Some(reader) = weak.upgrade() else {
                return false;
            };
            let mut buf = reader.lock().unwrap();
            buf.after = match &result {
                Ok(Some(_)) if policy.retention.is_some_and(|n| buf.rows.len() >= n) => {
                    self.query.scope.stats.count("overflow", 1);
                    AfterBuffer::Resume
                }
                Ok(Some(row)) => {
                    buf.rows.push_back(row.clone());
                    if !finished {
                        return true;
                    }
                    AfterBuffer::End(Ok(()))
                }
                Ok(None) => AfterBuffer::End(Ok(())),
                Err(err) => AfterBuffer::End(Err(err.clone())),
            };
            false
        });
        readers
    }
}

enum Delivery {
    Resident(Plan),
    Shared(Subscription),
}

impl Delivery {
    fn resident(query: Arc<Query>, cursor: Cursor, chunk: Chunk, demand: Demand) -> Self {
        debug_assert!(
            chunk
                .parts
                .iter()
                .all(|part| matches!(part, Part::Ready(..) | Part::Proof(_)))
        );
        if matches!(demand, Demand::Initial)
            && chunk
                .parts
                .iter()
                .all(|part| matches!(part, Part::Proof(_)))
        {
            query.scope.stats.count("empty_hit", 1);
        }
        Self::Resident(Plan {
            query,
            cursor,
            parts: chunk.parts,
            wire: None,
            wire_ranges: 0,
            hot: None,
            served_hit: false,
            served_wire: false,
        })
    }

    fn query(&self) -> &Query {
        match self {
            Self::Resident(plan) => &plan.query,
            Self::Shared(sub) => &sub.query,
        }
    }

    async fn receive(&mut self) -> Answer {
        loop {
            let sub = match self {
                Self::Resident(plan) => return plan.pull(&Weak::new()).await,
                Self::Shared(sub) => sub,
            };
            let step = {
                let mut buf = sub.buffer.lock().unwrap();
                if let Some(row) = buf.rows.pop_front() {
                    sub.cursor.advance(&row.key, sub.query.request.reversed);
                    return Ok(Some(row));
                }
                match &buf.after {
                    AfterBuffer::Attached(scan) => Some(scan.inner.lock().unwrap().step.clone()),
                    AfterBuffer::End(result) => return result.clone().map(|_| None),
                    AfterBuffer::Resume => None,
                }
            };
            if let Some(step) = step {
                step.await;
            } else {
                sub.query.scope.stats.count("resume", 1);
                *self = sub
                    .query
                    .refreshed()
                    .subscribe(sub.cursor.clone(), Demand::Resume);
            }
        }
    }
}

enum Part {
    Wire,
    /// The plan owns delivery even if another read evicts the resident entry.
    Ready(Arc<Row>, Option<Access>),
    /// Includes cached rows whose columns do not match this projection.
    Proof(Access),
    Pending(Arc<Slot>),
    /// Plan the suffix only after consuming all preceding parts.
    Continue {
        at: Cut,
        event: &'static str,
        budget: usize,
    },
}

struct Plan {
    query: Arc<Query>,
    cursor: Cursor,
    parts: VecDeque<Part>,
    wire: Option<Arc<Wire>>,
    wire_ranges: usize,
    hot: Option<Arc<Slot>>,
    served_hit: bool,
    served_wire: bool,
}

/// Build the ordered merge and the physical request together. A split stores
/// only a cut, never a subscription or a cache decision about the next chunk.
struct Chunk {
    parts: VecDeque<Part>,
    ranges: Vec<RowRange>,
    intervals: VecDeque<Interval>,
    base: usize,
    size: usize,
    rows_limit: i64,
    remaining: Option<i64>,
    hot: Option<Arc<Slot>>,
}

impl Chunk {
    fn encode(&self, interval: &Interval, reversed: bool) -> Result<(RowRange, usize), Cut> {
        let range = interval.range();
        let size = self.size + wire::framed_len(range.encoded_len());
        if !self.ranges.is_empty()
            && !wire::fits(self.base, size, self.ranges.len() + 1, self.rows_limit)
        {
            let cut = if reversed {
                &interval.end
            } else {
                &interval.start
            };
            return Err(cut.clone());
        }
        Ok((range, size))
    }

    fn push_wire(&mut self, interval: Interval, (range, size): (RowRange, usize)) {
        self.size = size;
        self.ranges.push(range);
        self.intervals.push_back(interval);
        self.parts.push_back(Part::Wire);
    }

    fn gap(
        &mut self,
        query: &Query,
        pending: Option<(&mut Points, &Bytes)>,
        mut interval: Interval,
    ) -> Result<(), Cut> {
        let reversed = query.request.reversed;
        let scope = &query.scope;
        let policy = &scope.policy;
        if let Some((points, key)) = pending.filter(|(_, key)| interval.contains(key))
            && let Some(pending) = wire::pending(points, scope, key)
        {
            let before = policy.uncovered(&interval.start, &Cut::Before(key.clone()));
            let after = policy.uncovered(&Cut::After(key.clone()), &interval.end);
            let (leading, trailing) = if reversed {
                (after, before)
            } else {
                (before, after)
            };
            // Do not take ownership of the point unless this chunk reaches it.
            let prefix = if let Some(leading) = leading {
                let range = self.encode(&leading, reversed)?;
                Some((leading, range))
            } else {
                None
            };
            if let Some(slot) = pending.upgrade() {
                if let Some((leading, range)) = prefix {
                    self.push_wire(leading, range);
                }
                scope.stats.count("join", 1);
                self.parts.push_back(Part::Pending(slot.clone()));
                self.hot = Some(slot);
                let Some(trailing) = trailing else {
                    return Ok(());
                };
                interval = trailing;
            }
        }
        let range = self.encode(&interval, reversed)?;
        self.push_wire(interval, range);
        Ok(())
    }

    fn new(query: &Query, cursor: &Cursor) -> Self {
        Self {
            parts: VecDeque::new(),
            ranges: Vec::new(),
            intervals: VecDeque::new(),
            base: query.request.encoded_len(),
            size: 0,
            rows_limit: cursor.left.unwrap_or(0),
            remaining: cursor.left,
            hot: None,
        }
    }

    fn complete(&self) -> bool {
        self.ranges.is_empty()
            && self.hot.is_none()
            && !matches!(self.parts.back(), Some(Part::Continue { .. }))
    }

    fn collect(
        &mut self,
        query: &Query,
        item: Coverage<'_>,
        pending: Option<(&mut Points, &Bytes)>,
    ) -> Result<(), Cut> {
        match item {
            Coverage::Missing(gap) => return self.gap(query, pending, gap),
            Coverage::Hit(row, access) => {
                if let Some(left) = &mut self.remaining {
                    *left -= 1;
                }
                // Only guaranteed matches before the first hole reduce its limit.
                if self.ranges.is_empty() && self.rows_limit > 0 {
                    self.rows_limit -= 1;
                }
                self.parts.push_back(Part::Ready(row.clone(), access));
            }
            Coverage::Empty(range, access) => {
                debug_assert!(range.start < range.end);
                if let Some(access) = access {
                    self.parts.push_back(Part::Proof(access));
                }
            }
        }
        Ok(())
    }

    fn read(query: &Query, cursor: &Cursor, event: &'static str, budget: usize) -> Self {
        Self::build(query, cursor, None, event, budget).0
    }

    fn build<'a>(
        query: &'a Query,
        cursor: &Cursor,
        mut guard: Option<ShardGuard<'a>>,
        event: &'static str,
        budget: usize,
    ) -> (Self, Option<ShardGuard<'a>>) {
        let mut chunk = Self::new(query, cursor);
        let scope = &query.scope;
        let lazy = scope.policy.lazy_replayable();
        let explicit = scope.policy.explicit_key(&cursor.bounds);
        let reversed = query.request.reversed;
        let mut rest = None;
        let mut remaining = budget;
        let stop = loop {
            let bounds = rest.as_ref().unwrap_or(&cursor.bounds);
            let slice = if lazy {
                remaining.min(PREFIX_FACTS)
            } else {
                usize::MAX
            };
            let mut resolved = false;
            let step = if let Some(state) = guard.as_deref_mut() {
                state.resident.visit_coverage(
                    scope,
                    bounds,
                    reversed,
                    chunk.remaining,
                    slice,
                    |item| {
                        if let Some(key) = explicit {
                            resolved |= match &item {
                                Coverage::Hit(row, _) => row.key == key,
                                Coverage::Empty(range, _) => range.contains(key),
                                Coverage::Missing(range) => range.contains(key),
                            };
                        }
                        chunk.collect(query, item, explicit.map(|key| (&mut state.points, key)))
                    },
                )
            } else {
                let state = query.cache().shards[query.shard].read();
                state.resident.read_coverage(
                    scope,
                    bounds,
                    reversed,
                    chunk.remaining,
                    slice,
                    |item| chunk.collect(query, item, None),
                )
            };
            let Ok(CoverageEnd::Budget(at, examined)) = step else {
                break step;
            };
            if examined >= remaining {
                break Ok(CoverageEnd::Budget(at, examined));
            }
            // Keep the guard that resolved the explicit key until commit. Other
            // slices own their hits, and a concurrently filled hole is safe to read.
            if resolved {
                break Err(at);
            }
            remaining -= examined;
            let bounds = rest.get_or_insert_with(|| cursor.bounds.clone());
            if reversed {
                bounds.end = at;
            } else {
                bounds.start = at;
            }
            if guard.is_some() {
                drop(guard.take());
                guard = Some(query.state());
            }
        };
        chunk.finish(stop, event, budget);
        (chunk, guard)
    }

    fn finish(&mut self, stop: Result<CoverageEnd, Cut>, event: &'static str, budget: usize) {
        let (at, budget) = match stop {
            Ok(CoverageEnd::Exhausted | CoverageEnd::PageFull) => return,
            Ok(CoverageEnd::Budget(at, _)) => {
                let next = match budget {
                    PREFIX_FACTS => 512,
                    512 => 2048,
                    _ => 4096,
                };
                (at, next)
            }
            Err(at) => (at, PREFIX_FACTS),
        };
        self.parts.push_back(Part::Continue {
            at,
            event: if self.ranges.is_empty() {
                event
            } else {
                "split_read"
            },
            budget,
        });
    }
}

impl Plan {
    // A lazy consumer can finish from the prefix alone. Its registered
    // wire remains available to any subscriber that needs it first.
    fn eager_wire(&self) -> Option<&Arc<Wire>> {
        let wire = self.wire.as_ref()?;
        if self.query.scope.policy.retention.is_some() {
            let first = self
                .parts
                .iter()
                .find(|part| !matches!(part, Part::Proof(_)));
            if matches!(first, Some(Part::Ready(..))) {
                return None;
            }
        }
        Some(wire)
    }

    fn commit(
        query: Arc<Query>,
        cursor: Cursor,
        mut state: Option<&mut State>,
        event: &'static str,
        unregistered: bool,
        chunk: Chunk,
    ) -> Self {
        let Chunk {
            parts,
            mut ranges,
            intervals,
            rows_limit,
            hot,
            ..
        } = chunk;
        let mut plan = Self {
            query,
            cursor,
            parts,
            wire: None,
            wire_ranges: ranges.len(),
            hot,
            served_hit: false,
            served_wire: false,
        };
        let query = &plan.query;
        let Some(first) = intervals.front() else {
            if unregistered {
                query.scope.stats.count("unregistered", 1);
            }
            return plan;
        };
        let cache = query.cache();
        let mut request = query.request.clone();
        request.rows_limit = rows_limit;
        let leading = query
            .scope
            .policy
            .explicit_key(&plan.cursor.bounds)
            .filter(|key| {
                if request.reversed {
                    matches!(&first.end, Cut::After(k) if k == *key)
                } else {
                    matches!(&first.start, Cut::Before(k) if k == *key)
                }
            });
        if request.reversed {
            ranges.reverse();
        }
        let scope = &query.scope;
        let active_key = scope
            .policy
            .overrides
            .keys()
            .next()
            .filter(|key| scope.stats.enabled() && intervals.iter().any(|r| r.contains(key)));
        request.rows = Some(RowSet {
            row_keys: vec![],
            row_ranges: ranges,
        });
        let wire = Wire::build(
            &query.client,
            query.scope.clone(),
            Some(wire::ScanRead {
                shard: query.shard,
                event,
                active_key: active_key.cloned(),
            }),
            request.reversed,
            intervals,
            request.rows_limit,
            std::future::ready(request),
        );
        // A leading point can use reserved wire and key capacity even when
        // the scan itself cannot be advertised. Count at most one fallback.
        let point = leading
            .and_then(|_| cache.key_permit(query.shard, state.as_deref_mut().unwrap(), true))
            .filter(|_| wire.register(cache, true, None));
        if unregistered || (leading.is_some() && point.is_none()) {
            let stats = if active_key.is_some() {
                &scope.stats
            } else {
                scope.stats.for_stamp(scope.policy.facts.row)
            };
            stats.count("unregistered", 1);
        }
        if let (Some(key), Some(permit)) = (leading, point) {
            plan.hot = Some(wire.subscribe(
                &cache.shards[query.shard],
                state.unwrap(),
                key.clone(),
                Some(permit),
            ));
        }
        plan.wire = Some(wire);
        plan
    }

    fn resume(&mut self, scan: &Scan, at: Cut, event: &'static str, budget: usize) {
        let query = self.query.refreshed();
        let mut cursor = self.cursor.clone();
        cursor.seek(at, query.request.reversed);
        let policy = &query.scope.policy;
        let state = (!policy.lazy_replayable() || policy.explicit_key(&cursor.bounds).is_some())
            .then(|| query.registration_state(false, &cursor.bounds));
        let (chunk, mut state) = Chunk::build(&query, &cursor, state, event, budget);
        let next = Self::commit(
            query.clone(),
            cursor,
            state.as_deref_mut(),
            event,
            false,
            chunk,
        );
        scan.inner.lock().unwrap().track(&next);
        drop(state);
        *self = next;
        if let Some(wire) = self.eager_wire() {
            wire.start();
        }
    }

    async fn pull(&mut self, scan: &Weak<Scan>) -> Answer {
        while !self.cursor.done() {
            let row = match self.parts.pop_front() {
                None => return Ok(None),
                Some(Part::Continue { at, event, budget }) => {
                    // A run of certified empty bursts can stay ready indefinitely.
                    tokio::task::coop::consume_budget().await;
                    let Some(scan) = scan.upgrade() else {
                        return Ok(None);
                    };
                    // Only the merged stream can establish that a caller consumed
                    // both kinds of row. An empty wire earns no larger batch.
                    let budget = if self.served_hit && self.served_wire {
                        budget
                    } else {
                        PREFIX_FACTS
                    };
                    self.resume(&scan, at, event, budget);
                    continue;
                }
                Some(Part::Wire) => {
                    let (result, exhausted) =
                        self.wire.as_ref().unwrap().take(self.wire_ranges).await?;
                    if exhausted {
                        self.wire_ranges -= 1;
                        if self.wire_ranges == 0 {
                            self.wire = None;
                        }
                    } else {
                        self.parts.push_front(Part::Wire);
                    }
                    let Some(row) = result else { continue };
                    self.served_wire = true;
                    self.query.scope.stats_for_key(&row.key).count("miss", 1);
                    row
                }
                Some(Part::Proof(access)) => {
                    access.mark();
                    continue;
                }
                Some(Part::Ready(row, access)) => {
                    if let Some(access) = access {
                        access.mark();
                    }
                    self.served_hit = true;
                    self.query.scope.stats_for_key(&row.key).count("hit", 1);
                    row
                }
                Some(Part::Pending(slot)) => {
                    let Some(row) = slot.receive(&self.query.scope.policy.projection).await? else {
                        continue;
                    };
                    row
                }
            };
            self.advance(&row.key);
            return Ok(Some(row));
        }
        Ok(None)
    }

    fn advance(&mut self, key: &Bytes) {
        self.cursor.advance(key, self.query.request.reversed);
        if self.hot.is_some()
            && self
                .query
                .scope
                .policy
                .explicit_key(&self.cursor.bounds)
                .is_none()
        {
            self.hot = None;
        }
    }
}

impl Cache {
    pub(super) fn scan(
        self: &Arc<Self>,
        client: &BigTableClient,
        mut request: ReadRowsRequest,
        scope: Arc<Scope>,
        refresh: Option<Refresh>,
        timer: Option<prometheus::HistogramTimer>,
    ) -> Rows {
        let mut ranges = request.rows.take().unwrap().row_ranges;
        debug_assert_eq!(ranges.len(), 1);
        let cursor = Cursor {
            bounds: ranges.pop().unwrap().into(),
            left: (request.rows_limit > 0).then_some(request.rows_limit),
        };
        request.rows_limit = 0;
        if cursor.done() {
            return futures::stream::empty().boxed();
        }
        // Resumes and split requests must use the original scan's partition.
        let key: &[u8] = match &cursor.bounds.start {
            Cut::Min => &[],
            Cut::Before(key) | Cut::After(key) => key,
            Cut::Max => unreachable!(),
        };
        let query = Arc::new(Query {
            client: client.clone(),
            refresh,
            shard: self.shard_index(&scope, key),
            scope,
            request,
        });
        let mut delivery = query.subscribe(cursor, Demand::Initial);
        async_stream::try_stream! {
            let _timer = timer;
            while let Some(row) = delivery.receive().await? {
                yield row.into_raw(&delivery.query().scope.policy.projection);
            }
        }
        .boxed()
    }
}
