// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;

use futures::future::WeakShared;
use prost::Message;
use sui_futures::task::TaskGuard;
use tokio::sync::oneshot;

use super::*;
use crate::bigtable::client::{ReadRowsAttempt, ReadRowsItem};

// Leave room for routing fields and for the transport's resume key.
const MAX_REQUEST: usize = 512 * 1024 - 8 * 1024;
const MAX_SEEKS: usize = 10_000;

// RowSet, its keys and its ranges all have single-byte protobuf tags.
pub(super) fn framed_len(len: usize) -> usize {
    1 + prost::length_delimiter_len(len) + len
}

pub(super) fn fits(base: usize, rows: usize, count: usize, limit: i64) -> bool {
    let limit_len = if limit == 0 {
        0
    } else {
        1 + prost::encoding::encoded_len_varint(limit as u64)
    };
    count <= MAX_SEEKS && base + framed_len(rows) + limit_len <= MAX_REQUEST
}

/// A subscription is the only strong edge from a requested key to its source.
/// Publishing replaces that edge with the answer, even for an idle subscriber.
pub(super) struct Slot {
    value: Mutex<Value>,
    cancelled: Option<Arc<AtomicBool>>,
}

pub(super) struct Registration {
    _permit: Permit,
    read: Weak<Permit>,
    pub(super) slot: Weak<Slot>,
    scope: Weak<Scope>,
    // Only the first physical key can be driven without reading an unrelated prefix.
    batch: Option<(u64, Weak<Vec<Bytes>>)>,
}

enum Value {
    Pending(Arc<Wire>),
    Ready(Answer),
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(cancelled) = &self.cancelled
            && matches!(self.value.get_mut().unwrap(), Value::Pending(_))
        {
            cancelled.store(true, Ordering::Release);
        }
    }
}

impl Slot {
    #[cfg(test)]
    pub(super) fn pending(&self) -> Option<Arc<Wire>> {
        match &*self.value.lock().unwrap() {
            Value::Pending(wire) => Some(wire.clone()),
            Value::Ready(_) => None,
        }
    }

    pub(super) fn failed(&self) -> bool {
        let wire = match &*self.value.lock().unwrap() {
            Value::Ready(answer) => return answer.is_err(),
            Value::Pending(wire) => wire.clone(),
        };
        wire.failed()
    }

    pub(super) async fn receive(&self, projection: &Projection) -> Answer {
        loop {
            // Publication resolves all answered slots before replacing the step
            // under the wire lock. Recheck the slot under that lock so a racing
            // delivery cannot make us drive the following item.
            let step = {
                let wire = match &*self.value.lock().unwrap() {
                    Value::Pending(wire) => wire.clone(),
                    Value::Ready(answer) => {
                        return answer
                            .clone()
                            .map(|row| row.filter(|r| r.matches(projection)));
                    }
                };
                let state = wire.state.lock().unwrap();
                if !matches!(*self.value.lock().unwrap(), Value::Pending(_)) {
                    continue;
                }
                state.step.clone().unwrap()
            };
            step.await;
        }
    }
}

pub(super) fn pending<'a>(
    points: &'a mut Points,
    scope: &Scope,
    key: &Bytes,
) -> Option<&'a Weak<Slot>> {
    pending_for(points, scope, key, None, |_, _| false)
}

fn pending_for<'a>(
    points: &'a mut Points,
    scope: &Scope,
    key: &Bytes,
    fingerprint: Option<u64>,
    mut same_batch: impl FnMut(&Weak<Vec<Bytes>>, &Policy) -> bool,
) -> Option<&'a Weak<Slot>> {
    let keys = points.get_mut(&scope.table)?;
    let std::collections::btree_map::Entry::Occupied(mut slots) = keys.entry(key.clone()) else {
        return None;
    };
    // Cancelled hot reads can recur indefinitely without budget pressure.
    slots
        .get_mut()
        .retain(|entry| entry.slot.strong_count() != 0 && entry.read.strong_count() != 0);
    if slots.get().is_empty() {
        slots.remove();
        return None;
    }
    slots.into_mut().iter().find_map(|entry| {
        // Check eligibility before taking a strong reference. Otherwise a
        // concurrent cancellation could drop the last wire under the lock.
        if let Some((hash, _)) = &entry.batch
            && Some(*hash) != fingerprint
        {
            return None;
        }
        let source = entry.scope.upgrade()?;
        let offered = &source.policy;
        if source.retry == scope.retry
            && entry
                .batch
                .as_ref()
                .is_none_or(|(_, keys)| same_batch(keys, offered))
            && offered.projection.covers(&scope.policy.projection)
            && offered.facts(key).covers(scope.policy.facts(key))
        {
            Some(&entry.slot)
        } else {
            None
        }
    })
}

impl State {
    fn close(&mut self, table: &Arc<str>, key: &Bytes, slot: &Weak<Slot>) {
        let Some(keys) = self.points.get_mut(table) else {
            return;
        };
        let Some(slots) = keys.get_mut(key) else {
            return;
        };
        if let Some(index) = slots.iter().position(|entry| entry.slot.ptr_eq(slot)) {
            slots.swap_remove(index);
        }
        if slots.is_empty() {
            keys.remove(key);
        }
    }
}

/// One ordered ReadRows, never a dependency on another wire. The step owns the
/// transport stream and carries only a weak reference back to the read.
pub(super) struct Wire {
    #[cfg(test)]
    _lifetime: Arc<()>,
    scope: Arc<Scope>,
    opening: WeakShared<BoxFuture<'static, ()>>,
    state: Mutex<Progress>,
    reversed: bool,
    /// A scan never crosses partitions. Point batches can span any number of shards.
    scan_shard: Option<usize>,
}

struct Progress {
    demand: Option<Box<disk::Demand>>,
    // Only this wire owns the read permit. All its advertisements close
    // together when it drops the permit, before per-shard failure delivery.
    registration: Option<Arc<Permit>>,
    batch: Option<(u64, Arc<Vec<Bytes>>)>,
    // Registered slots form a prefix, even when admission saturates mid-read.
    registered_keys: usize,
    step: Option<Step>,
    error: Option<Status>,
    slots: VecDeque<(Bytes, Weak<Slot>)>,
    ranges: VecDeque<Interval>,
    lookahead: Option<Arc<Row>>,
    remaining: i64,
}

pub(super) struct ScanRead {
    pub(super) shard: usize,
    pub(super) event: &'static str,
    pub(super) active_key: Option<Bytes>,
}

impl Wire {
    pub(super) fn build(
        client: &BigTableClient,
        scope: Arc<Scope>,
        scan: Option<ScanRead>,
        reversed: bool,
        ranges: VecDeque<Interval>,
        remaining: i64,
        request: impl Future<Output = ReadRowsRequest> + Send + 'static,
    ) -> Arc<Self> {
        let client = client.clone();
        let cache = client.cache.as_ref().unwrap().clone();
        #[cfg(test)]
        let lifetime = client.cache.as_ref().unwrap().wire_lifetimes.clone();
        Arc::new_cyclic(|weak: &Weak<Self>| {
            let weak = weak.clone();
            let labels = scope.clone();
            let scan_shard = scan.as_ref().map(|scan| scan.shard);
            let open = move |request: ReadRowsRequest| async move {
                let event = scan.as_ref().map(|scan| scan.event);
                let mut stats = WireStats {
                    current: labels.stats.clone(),
                    last_active: scan.and_then(|scan| scan.active_key),
                };
                if stats.current.enabled()
                    && stats.last_active.is_none()
                    && !labels.policy.overrides.is_empty()
                {
                    // Point batches are sorted ascending; a range has at most one active key.
                    stats.last_active = request.rows.as_ref().and_then(|rows| {
                        rows.row_keys
                            .iter()
                            .rev()
                            .find(|key| labels.policy.overrides.contains_key(*key))
                            .cloned()
                    });
                    if stats.last_active.is_none() {
                        stats.current = labels.stats.for_stamp(labels.policy.facts.row).clone();
                    }
                }
                if let Some(event) = event {
                    stats.current.count(event, 1);
                }
                client.open_read_rows(request, &labels.table, stats).await
            };
            let step = async move {
                // Count before spawning: cancellation may race the first task poll.
                #[cfg(test)]
                if scan_shard.is_some() {
                    cache.started_scans.fetch_add(1, Ordering::Relaxed);
                }
                // A joiner can poll during batch assembly. Don't let its
                // runtime cancel the opening while slots are still being added.
                let request = request.await;
                // Sample only opened physical demands, once across all resumptions.
                if scan_shard.is_none()
                    && let Some(shadow) = &cache.disk
                    && let Some(wire) = weak.upgrade()
                {
                    let demand =
                        shadow.probe(&wire.scope, &request.rows.as_ref().unwrap().row_keys);
                    wire.state.lock().unwrap().demand = Some(demand);
                }
                Self::open(weak, cache, open(request)).await
            }
            .boxed()
            .shared();
            Self {
                #[cfg(test)]
                _lifetime: lifetime,
                scope,
                reversed,
                scan_shard,
                opening: step.downgrade().unwrap(),
                state: Mutex::new(Progress {
                    demand: None,
                    registration: None,
                    batch: None,
                    registered_keys: 0,
                    step: Some(step),
                    error: None,
                    slots: VecDeque::new(),
                    ranges,
                    lookahead: None,
                    remaining,
                }),
            }
        })
    }

    /// A subscriber can advance the wire before registration returns. Poll only
    /// the original operation so a late start never pulls a response row.
    pub(super) fn start(&self) {
        if let Some(step) = self.opening.upgrade() {
            let _ = step.now_or_never();
        }
    }

    /// Only the header wait runs independently of subscriber polls. Publish its
    /// outcome inside the task so a parked caller cannot hold a credential lock
    /// or leave a failed initial or resumed read open to new subscribers.
    async fn open(
        weak: Weak<Self>,
        cache: Arc<Cache>,
        opening: impl Future<Output = Result<ReadRowsAttempt, Status>> + Send + 'static,
    ) {
        let source = weak.clone();
        let owner = cache.clone();
        let task = TaskGuard::new(tokio::spawn(async move {
            let result = opening.await;
            if let Some(wire) = source.upgrade() {
                match result {
                    Ok(rows) => {
                        let next = wire.next(owner, rows);
                        wire.state.lock().unwrap().step = Some(next);
                    }
                    Err(error) => wire.publish(&owner, Err(error), None),
                }
            }
        }));
        if let Err(error) = task.await {
            if error.is_panic() {
                std::panic::resume_unwind(error.into_panic());
            }
            // A subscriber on another runtime can outlive the opener's runtime.
            if let Some(wire) = weak.upgrade() {
                wire.publish(
                    &cache,
                    Err(Status::cancelled("ReadRows opening task cancelled")),
                    None,
                );
            }
        }
    }

    fn next(self: &Arc<Self>, cache: Arc<Cache>, mut rows: ReadRowsAttempt) -> Step {
        let weak = Arc::downgrade(self);
        async move {
            let result = match rows.next().await {
                Some(Ok(ReadRowsItem::Reopen(opening))) => {
                    drop(rows);
                    return Self::open(weak, cache, opening).await;
                }
                Some(Ok(ReadRowsItem::Row(row))) => Ok(Some(row)),
                Some(Err(error)) => Err(error),
                None => Ok(None),
            };
            if let Some(wire) = weak.upgrade() {
                let result = result.map(|row| {
                    row.map(|r| {
                        let stamp = wire.scope.policy.facts(&r.0).row;
                        Row::new(r, wire.scope.stats.for_stamp(stamp))
                    })
                });
                let next = matches!(result, Ok(Some(_))).then(|| wire.next(cache.clone(), rows));
                wire.publish(&cache, result, next);
            }
        }
        .boxed()
        .shared()
    }

    pub(super) fn register(
        &self,
        cache: &Cache,
        priority: bool,
        batch: Option<&(u64, Arc<Vec<Bytes>>)>,
    ) -> bool {
        let Some(permit) = cache.reads.acquire(priority) else {
            return false;
        };
        let mut state = self.state.lock().unwrap();
        state.registration = Some(Arc::new(permit));
        state.batch = batch.cloned();
        true
    }

    pub(super) fn subscribe(
        self: &Arc<Self>,
        shard: &Shard,
        state: &mut State,
        key: Bytes,
        permit: Option<Permit>,
    ) -> Arc<Slot> {
        let slot = Arc::new(Slot {
            value: Mutex::new(Value::Pending(self.clone())),
            cancelled: permit.as_ref().map(|_| shard.cancelled.clone()),
        });
        let mut progress = self.state.lock().unwrap();
        progress
            .slots
            .push_back((key.clone(), Arc::downgrade(&slot)));
        if let Some(permit) = permit {
            debug_assert_eq!(progress.registered_keys + 1, progress.slots.len());
            progress.registered_keys += 1;
            state
                .points
                .entry(self.scope.table.clone())
                .or_default()
                .entry(key)
                .or_default()
                .push(Registration {
                    _permit: permit,
                    read: Arc::downgrade(progress.registration.as_ref().unwrap()),
                    slot: Arc::downgrade(&slot),
                    scope: Arc::downgrade(&self.scope),
                    batch: if progress.slots.len() == 1 {
                        None
                    } else {
                        let (hash, keys) = progress.batch.as_ref().unwrap();
                        Some((*hash, Arc::downgrade(keys)))
                    },
                });
        }
        slot
    }

    pub(super) fn failed(&self) -> bool {
        self.state.lock().unwrap().error.is_some()
    }

    /// Return the next row and whether the merge has finished its current interval.
    pub(super) async fn take(
        &self,
        pending_ranges: usize,
    ) -> Result<(Option<Arc<Row>>, bool), Status> {
        loop {
            let step = {
                let mut state = self.state.lock().unwrap();
                if let Some(err) = &state.error {
                    return Err(err.clone());
                }
                if state.lookahead.is_some() {
                    // Publication skips empty intervals and advances the front past
                    // the row. Keep that row until the merge catches up.
                    if state.ranges.len() < pending_ranges {
                        return Ok((None, true));
                    }
                    let range = state.ranges.front().unwrap();
                    let exhausted = self.scope.policy.empty(&range.start, &range.end);
                    if exhausted {
                        state.ranges.pop_front();
                    }
                    return Ok((state.lookahead.take(), exhausted));
                }
                let Some(step) = &state.step else {
                    return Ok((None, true));
                };
                step.clone()
            };
            step.await;
        }
    }

    fn publish(self: &Arc<Self>, cache: &Cache, answer: Answer, next: Option<Step>) {
        // A scan also publishes interval evidence and its advertised leading key under
        // the same lock. Point batches resolve one key at a time, never holding two
        // shards, or acquiring a shard while holding the wire lock.
        // The poller holds a clone of state.step, so replacing it cannot tear down
        // the transport. An unused `next` drops after both lock guards.
        let mut scan = self.scan_shard.map(|i| cache.shards[i].lock());
        let mut state = self.state.lock().unwrap();
        if let Err(error) = &answer {
            state.error = Some(error.clone());
            state.registration = None;
            if let Some(index) = self.scan_shard {
                cache.shards[index]
                    .failed_scans
                    .store(true, Ordering::Release);
            }
        }
        let row = answer.as_ref().ok().and_then(Option::as_ref);
        let mut demand = state.demand.take();
        while let Some((key, _)) = state.slots.front() {
            if let Some(row) = row
                && (if self.reversed {
                    key < &row.key
                } else {
                    key > &row.key
                })
            {
                break;
            }
            let (key, slot) = state.slots.pop_front().unwrap();
            state.registered_keys = state.registered_keys.saturating_sub(1);
            let resolve = |shard: &mut State| {
                shard.close(&self.scope.table, &key, &slot);
                if let Some(slot) = slot.upgrade() {
                    let result = answer
                        .as_ref()
                        .map(|r| r.as_ref().filter(|r| r.key == key).cloned())
                        .map_err(Clone::clone);
                    *slot.value.lock().unwrap() = Value::Ready(result);
                }
            };
            if let Some(shard) = &mut scan {
                resolve(shard);
            } else {
                drop(state);
                if let Some(demand) = &mut demand
                    && answer.is_ok()
                {
                    demand.resolve(cache.disk.as_ref().unwrap(), row.filter(|r| r.key == key));
                }
                let partition = &cache.shards[cache.shard_index(&self.scope, &key)];
                let mut shard = partition.lock();
                if answer.is_err() {
                    partition.failed_scans.store(true, Ordering::Release);
                }
                if let Some(row) = row
                    && row.key == key
                {
                    shard.resident.insert(&self.scope, row.clone());
                }
                resolve(&mut shard);
                drop(shard);
                state = self.state.lock().unwrap();
            }
        }
        state.demand = demand;
        if state.registered_keys == 0 {
            state.registration = None;
        }
        if let Some(mut global) = scan
            && answer.is_ok()
        {
            while let Some(range) = state.ranges.front_mut() {
                if let Some(row) = row
                    && range.contains(&row.key)
                {
                    let gap = range.advance(&row.key, self.reversed);
                    global.resident.gap(&self.scope, gap);
                    break;
                }
                global
                    .resident
                    .gap(&self.scope, state.ranges.pop_front().unwrap());
            }
            if let Some(row) = row {
                global.resident.insert(&self.scope, row.clone());
            }
        }
        if let Some(row) = row {
            if !state.ranges.is_empty() {
                state.lookahead = Some(row.clone());
            }
            if state.remaining > 0 {
                state.remaining -= 1;
                if state.remaining == 0 {
                    // Truncation does not certify a trailing gap. Explicit keys are
                    // either the leading key or an unlimited-by-construction batch.
                    debug_assert!(state.slots.is_empty());
                    state.step = None;
                    return;
                }
            }
        }
        // A point subscriber can drive a paused scan through its last key.
        // Keep the lookahead for the scan, but release the exhausted stream.
        let finished = if self.scan_shard.is_some() {
            state.ranges.len() == 1
                && state
                    .ranges
                    .front()
                    .is_some_and(|range| self.scope.policy.empty(&range.start, &range.end))
        } else {
            state.slots.is_empty()
        };
        state.step = if finished { None } else { next };
    }
}

/// A concurrent subscriber may discover a registered key before planning reaches
/// the last miss. It can await the shared open, but cannot send a partial request.
/// Assembly is synchronous: it never waits for a subscriber or another wire.
struct Batch {
    wire: Arc<Wire>,
    send: oneshot::Sender<ReadRowsRequest>,
    keys: Vec<Bytes>,
    size: usize,
    registered: bool,
    eager: bool,
}

impl Batch {
    fn finish(self, template: &ReadRowsRequest) {
        let mut request = template.clone();
        request.rows_limit = self.keys.len() as i64;
        request.rows = Some(RowSet {
            row_keys: self.keys,
            row_ranges: vec![],
        });
        let _ = self.send.send(request);
        if self.eager {
            self.wire.start();
        }
    }
}

impl Cache {
    pub(super) fn points(
        self: &Arc<Self>,
        client: &BigTableClient,
        mut request: ReadRowsRequest,
        scope: Arc<Scope>,
        timer: Option<prometheus::HistogramTimer>,
    ) -> Rows {
        let mut keys = request.rows.take().unwrap().row_keys;
        request.rows_limit = 0;
        let base = std::cell::LazyCell::new(|| request.encoded_len());
        keys.sort_unstable();
        keys.dedup();
        // Hash before taking a shard lock. A fingerprint can only reject a
        // batch; an actual join requires an exact comparison of the keys.
        let identity = (keys.len() > 1).then(|| {
            (
                self.hash.hash_one(&keys),
                Arc::new(std::mem::take(&mut keys)),
            )
        });
        let fingerprint = identity.as_ref().map(|(hash, _)| *hash);
        let keys = identity.as_ref().map_or(&keys, |(_, keys)| keys.as_ref());
        let priority = identity.is_none();
        // Retaining compared keys prevents address reuse and moves their
        // destruction outside the shard lock if the other reader cancels.
        let mut matches = HashMap::new();
        let mut same_batch = |source: &Weak<Vec<Bytes>>, offered: &Policy| {
            if let Some((_, same)) = matches.get(&source.as_ptr()) {
                return *same;
            }
            let Some(other) = source.upgrade() else {
                return false;
            };
            let same = offered.projection == scope.policy.projection
                && offered.facts.same_requirements(&scope.policy.facts)
                && offered.overrides == scope.policy.overrides
                && other.as_ref() == keys;
            matches.insert(source.as_ptr(), (other, same));
            same
        };
        enum Point {
            Ready(Arc<Row>),
            Pending(Arc<Slot>),
        }
        let mut slots = Vec::with_capacity(keys.len());
        let mut batch: Option<Batch> = None;
        let mut first_batch = true;
        // Aggregate per freshness class, not per physical request. A batch
        // can contain both immutable rows and progress-dependent overrides.
        let mut sealed = [0u64; 3];
        let mut mutable = [0u64; 3];
        for key in keys {
            let facts = scope.policy.facts(key);
            let [hits, joins, misses] = if facts.row == Stamp::Immutable {
                &mut sealed
            } else {
                &mut mutable
            };
            let index = self.shard_index(&scope, key);
            let mut state = self.shards[index].lock();
            if let Some(row) = state.resident.lookup(&scope, key) {
                drop(state);
                *hits += 1;
                if let Some(row) = row {
                    slots.push(Point::Ready(row));
                }
                continue;
            }
            if let Some(slot) =
                pending_for(&mut state.points, &scope, key, fingerprint, &mut same_batch)
                    .and_then(Weak::upgrade)
            {
                *joins += 1;
                slots.push(Point::Pending(slot));
                continue;
            }
            *misses += 1;
            let cost = framed_len(key.len());
            let mut previous = None;
            if batch.as_ref().is_some_and(|b| {
                let count = b.keys.len() + 1;
                !fits(*base, b.size + cost, count, count as i64)
            }) {
                previous = batch.take();
            }
            let batch = batch.get_or_insert_with(|| {
                let (send, receive) = oneshot::channel();
                let wire = Wire::build(
                    client,
                    scope.clone(),
                    None,
                    false,
                    VecDeque::new(),
                    0,
                    async move {
                        receive
                            .await
                            .expect("point batch assembled before yielding")
                    },
                );
                let eager = std::mem::take(&mut first_batch);
                Batch {
                    wire,
                    send,
                    keys: Vec::new(),
                    size: 0,
                    registered: true,
                    eager,
                }
            });
            // A volatile absence cannot satisfy a subscriber, even if the
            // row itself is reusable. Never promote a later key to the lead.
            batch.registered &= facts.gap != Stamp::Volatile;
            let permit = if batch.registered {
                let permit = self.key_permit(index, &mut state, priority).filter(|_| {
                    !batch.keys.is_empty() || batch.wire.register(self, priority, identity.as_ref())
                });
                if permit.is_none() {
                    batch.registered = false;
                    scope.stats_for_key(key).count("unregistered", 1);
                }
                permit
            } else {
                None
            };
            batch.size += cost;
            batch.keys.push(key.clone());
            slots.push(Point::Pending(batch.wire.subscribe(
                &self.shards[index],
                &mut state,
                key.clone(),
                permit,
            )));
            drop(state);
            if let Some(previous) = previous {
                previous.finish(&request);
            }
        }
        if let Some(batch) = batch {
            batch.finish(&request);
        }
        let record = |stats: &Stats, [hits, joins, misses]: [u64; 3]| {
            for (event, count) in [("hit", hits), ("join", joins), ("miss", misses)] {
                if count > 0 {
                    stats.count(event, count);
                }
            }
        };
        record(&scope.stats, mutable);
        if sealed != [0; 3] {
            record(scope.stats.for_stamp(Stamp::Immutable), sealed);
        }
        // Only a successful row carries the remaining subscriptions forward.
        // A terminal error releases them before it reaches the caller.
        futures::stream::try_unfold(
            (slots.into_iter(), scope, timer),
            |(mut slots, scope, timer)| async move {
                for point in slots.by_ref() {
                    let row = match point {
                        Point::Ready(row) => row,
                        Point::Pending(slot) => {
                            let Some(row) = slot.receive(&scope.policy.projection).await? else {
                                continue;
                            };
                            row
                        }
                    };
                    let row = row.into_raw(&scope.policy.projection);
                    return Ok(Some((row, (slots, scope, timer))));
                }
                Ok(None)
            },
        )
        .boxed()
    }
}
