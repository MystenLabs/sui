// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::ops::Bound::{Included, Unbounded};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use itertools::Itertools;
use lru_slab::LruSlab;

use super::{Cut, Interval, Projection, Row, Scope, Stamp, Stats};

/// Each projection indexes disjoint facts by their inclusive lower cut. Only the
/// immediate predecessor of a search can cover its start. A row occupies exactly
/// [Before(key), After(key)), so evicting it cannot join the gaps on either side.
type Index = BTreeMap<Cut, Entry>;
type Table = BTreeMap<Arc<Projection>, ProjectionIndex>;

// A BTreeMap allocates a whole node on the first insertion (11 slots in
// std). Reserve that node per projection in addition to per-fact weights.
// A search with a unique filter may never add a second fact to its index.
const INDEX_ROOT: usize = size_of::<[(Cut, Entry); 11]>();

struct ProjectionIndex {
    entries: Index,
    stats: Stats,
}

impl Drop for ProjectionIndex {
    fn drop(&mut self) {
        self.stats.resident(-(INDEX_ROOT as i64));
    }
}

/// Borrowed evidence in scan order. Only `Missing` needs a backend answer.
pub(super) enum Coverage<'a> {
    Hit(&'a Arc<Row>, Option<Access>),
    Empty(&'a Interval, Option<Access>),
    Missing(Interval),
}

/// A scan can outlive the fact and its slab slot. A delayed mark affects
/// only the original allocation, never a replacement in the same slot.
#[derive(Debug)]
pub(super) struct Access(Arc<AtomicBool>);

impl Access {
    pub(super) fn mark(self) {
        // This is a recency hint, not a publication barrier for the fact.
        if !self.0.load(Ordering::Relaxed) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
}

enum Recency<'a> {
    Immediate(&'a mut LruSlab<Key>),
    OnDemand(&'a LruSlab<Key>),
}

struct CoverageWalk<'a> {
    table: Option<&'a Table>,
    recency: Recency<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CoverageEnd {
    Exhausted,
    PageFull,
    Budget(Cut, usize),
}

impl Interval {
    pub(super) fn near(&self, reversed: bool) -> &Cut {
        if reversed { &self.end } else { &self.start }
    }

    fn far(&self, reversed: bool) -> &Cut {
        self.near(!reversed)
    }
}

enum Admission {
    Lru,
    Spare { reclaimed: usize },
}

pub(super) struct Resident {
    capacity: usize,
    weight: usize,
    tables: BTreeMap<Arc<str>, Table>,
    lru: LruSlab<Key>,
}

struct Entry {
    // Reusable only after the corresponding index entry has been removed.
    slot: u32,
    stamp: Stamp,
    fact: Fact,
    weight: usize,
    stats: Stats,
}

enum Fact {
    Row(Arc<Row>),
    Gap(Cut),
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.stats.resident(-(self.weight as i64));
        if let Fact::Row(row) = &self.fact {
            row.outstanding(1);
        }
    }
}

struct Key {
    table: Arc<str>,
    projection: Arc<Projection>,
    start: Cut,
    referenced: Arc<AtomicBool>,
}

const MAX_SECOND_CHANCES: u32 = 16;

// Each occupied slab slot stores the shared key and two list links.
const SLOT_WEIGHT: usize = size_of::<(Option<Key>, u32, u32)>();

/// Projection's derived ordering groups latest cells together, then exact filters,
/// then as-of filters by identity and exclusive upper timestamp. Seek directly to
/// the relevant group even when every search has a distinct filter.
fn candidates<'a>(
    table: &'a Table,
    required: &'a Projection,
) -> impl Iterator<Item = (&'a Arc<Projection>, &'a Index)> {
    use Projection::*;
    let first = match required {
        Columns(_) => &All,
        _ => required,
    };
    table
        .range::<Projection, _>((Included(first), Unbounded))
        .take_while(
            move |(projection, _)| match (projection.as_ref(), required) {
                (All | Columns(_), All | Columns(_)) => true,
                (AsOf { identity: a, .. }, AsOf { identity: b, .. }) => a == b,
                (have, need) => have == need,
            },
        )
        .map(|(projection, index)| (projection, &index.entries))
}

fn covering_indexes<'a>(
    table: &'a Table,
    required: &'a Projection,
) -> impl Iterator<Item = &'a Index> {
    // The ordered seek already restricts as-of filters to the same identity
    // and an upper timestamp at least as high as the requested one.
    candidates(table, required).filter_map(move |(have, index)| {
        (matches!(required, Projection::AsOf { .. }) || have.covers(required)).then_some(index)
    })
}

impl Entry {
    fn select_row<'a>(&'a self, scope: &Scope, best: Option<&'a Self>) -> Option<&'a Self> {
        if let Fact::Row(row) = &self.fact
            && best
                .is_none_or(|prev| prev.stamp != Stamp::Immutable && self.stamp.covers(prev.stamp))
            && self.stamp.covers(scope.policy.facts(&row.key).row)
            && !matches!(&scope.policy.projection, Projection::AsOf { end_micros, .. } if row.timestamp >= *end_micros)
        {
            Some(self)
        } else {
            best
        }
    }

    fn matching_row(&self, projection: &Projection) -> Option<&Arc<Row>> {
        match &self.fact {
            Fact::Row(row) if row.matches(projection) => Some(row),
            _ => None,
        }
    }
}

/// A gap starting before the requested interval can be the first intersection.
fn first_cut(index: &Index, start: &Cut) -> Cut {
    match index.range(..start).next_back() {
        Some((
            key,
            Entry {
                fact: Fact::Gap(end),
                ..
            },
        )) if end > start => key.clone(),
        _ => start.clone(),
    }
}

impl Resident {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            weight: 0,
            tables: BTreeMap::new(),
            lru: LruSlab::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn clear(&mut self) {
        self.tables.clear();
        self.lru = LruSlab::new();
        self.weight = 0;
    }

    #[cfg(test)]
    pub(super) fn limit_to_current_weight(&mut self) {
        self.capacity = self.weight;
    }

    #[cfg(test)]
    pub(super) fn weight(&self) -> usize {
        self.weight
    }

    #[cfg(test)]
    pub(super) fn evict_rows(&mut self, table: &str, start: &Bytes, end: &Bytes) {
        let Some(table) = self.tables.get(table) else {
            return;
        };
        let range = Cut::Before(start.clone())..Cut::After(end.clone());
        let slots: Vec<_> = table
            .values()
            .flat_map(|index| index.entries.range(range.clone()))
            .filter_map(|(_, entry)| match &entry.fact {
                Fact::Gap(end) if end > &range.end => None,
                _ => Some(entry.slot),
            })
            .collect();
        for slot in slots {
            self.remove(slot, true);
        }
    }

    /// A fetched but absent qualifier is evidence about this row, not a missing
    /// point. The row certificate covers all qualifiers in the projection.
    pub(super) fn lookup(&mut self, scope: &Scope, key: &Bytes) -> Option<Option<Arc<Row>>> {
        let table = self.tables.get(&scope.table)?;
        let projection = &scope.policy.projection;
        let start = Cut::Before(key.clone());
        let mut best = None;
        for index in covering_indexes(table, projection) {
            if let Some(entry) = index.get(&start) {
                best = entry.select_row(scope, best);
                if best.is_some_and(|e| e.stamp == Stamp::Immutable) {
                    break;
                }
            }
        }
        let entry = best?;
        self.lru.get_mut(entry.slot);
        Some(entry.matching_row(projection).cloned())
    }

    #[cfg(test)]
    fn coverage(&mut self, scope: &Scope, interval: &Interval) -> Vec<(Interval, bool)> {
        self.coverage_for_page(scope, interval, false, None)
    }

    #[cfg(test)]
    fn coverage_for_page(
        &mut self,
        scope: &Scope,
        interval: &Interval,
        reversed: bool,
        limit: Option<i64>,
    ) -> Vec<(Interval, bool)> {
        let mut pieces = Vec::new();
        self.visit_coverage(scope, interval, reversed, limit, usize::MAX, |item| {
            match item {
                Coverage::Hit(row, _) => pieces.push((Interval::point(row.key.clone()), true)),
                Coverage::Empty(range, _) => pieces.push((range.clone(), false)),
                Coverage::Missing(_) => {}
            }
            Ok(())
        })
        .unwrap();
        pieces
    }

    pub(super) fn visit_coverage(
        &mut self,
        scope: &Scope,
        interval: &Interval,
        reversed: bool,
        limit: Option<i64>,
        budget: usize,
        visit: impl FnMut(Coverage<'_>) -> Result<(), Cut>,
    ) -> Result<CoverageEnd, Cut> {
        if scope.policy.lazy_replayable() {
            return self.read_coverage(scope, interval, reversed, limit, budget, visit);
        }
        CoverageWalk {
            table: self.tables.get(&scope.table),
            recency: Recency::Immediate(&mut self.lru),
        }
        .walk(scope, interval, reversed, limit, budget, visit)
    }

    pub(super) fn read_coverage(
        &self,
        scope: &Scope,
        interval: &Interval,
        reversed: bool,
        limit: Option<i64>,
        budget: usize,
        visit: impl FnMut(Coverage<'_>) -> Result<(), Cut>,
    ) -> Result<CoverageEnd, Cut> {
        debug_assert!(scope.policy.lazy_replayable());
        CoverageWalk {
            table: self.tables.get(&scope.table),
            recency: Recency::OnDemand(&self.lru),
        }
        .walk(scope, interval, reversed, limit, budget, visit)
    }
}

impl CoverageWalk<'_> {
    /// Merge compatible projections until the page fills, the work budget runs
    /// out, or the consumer refuses a missing span at its first unaccepted cut.
    fn walk(
        mut self,
        scope: &Scope,
        interval: &Interval,
        reversed: bool,
        limit: Option<i64>,
        budget: usize,
        mut visit: impl FnMut(Coverage<'_>) -> Result<(), Cut>,
    ) -> Result<CoverageEnd, Cut> {
        let policy = &scope.policy;
        let projection = &policy.projection;
        let runs = self
            .table
            .into_iter()
            .flat_map(|table| covering_indexes(table, projection))
            .enumerate()
            .map(|(rank, index)| {
                let first = first_cut(index, &interval.start);
                let mut entries = index.range(&first..&interval.end);
                std::iter::from_fn(move || {
                    if reversed {
                        entries.next_back()
                    } else {
                        entries.next()
                    }
                })
                .map(move |(start, entry)| match &entry.fact {
                    Fact::Row(row) => (Interval::point(row.key.clone()), Some(rank), entry),
                    Fact::Gap(end) => {
                        let range = Interval {
                            start: start.max(&interval.start).clone(),
                            end: end.min(&interval.end).clone(),
                        };
                        (range, None, entry)
                    }
                })
            });
        // At a shared boundary, visit gaps first and group all rows for the
        // key in point-lookup order, even when the scan runs backwards.
        let mut entries = runs
            .kmerge_by(|(a, a_rank, _), (b, b_rank, _)| {
                let order = if reversed {
                    b.end.cmp(&a.end)
                } else {
                    a.start.cmp(&b.start)
                };
                order.then_with(|| a_rank.cmp(b_rank)).is_lt()
            })
            .peekable();
        let uncovered = |from: &Cut, to: &Cut| {
            if reversed {
                policy.uncovered(to, from)
            } else {
                policy.uncovered(from, to)
            }
        };
        let start = interval.near(reversed);
        let end = interval.far(reversed);
        let mut at = start.clone();
        let mut remaining = limit.unwrap_or(i64::MAX);
        let mut examined = 0;
        while let Some((range, rank, entry)) = entries.next() {
            examined += 1;
            let selected = if rank.is_some() {
                let mut best = entry.select_row(scope, None);
                while let Some((_, _, other)) =
                    entries.next_if(|(next, rank, _)| rank.is_some() && next.start == range.start)
                {
                    examined += 1;
                    best = other.select_row(scope, best);
                }
                best
            } else {
                policy.accepts_gap(&range, entry.stamp).then_some(entry)
            };
            if let Some(entry) = selected {
                if let Some(gap) = uncovered(&at, range.near(reversed)) {
                    visit(Coverage::Missing(gap))?;
                }
                let far = range.far(reversed);
                let advances = if reversed { far < &at } else { far > &at };
                if advances {
                    at = far.clone();
                }
                let row = entry.matching_row(projection);
                // A nested proof adds no coverage, but a matching row always
                // contributes to delivery, even inside a spanning proof.
                let access = match &self.recency {
                    Recency::OnDemand(lru) if advances || row.is_some() => {
                        Some(Access(lru.peek(entry.slot).referenced.clone()))
                    }
                    _ => None,
                };
                visit(match row {
                    Some(row) => Coverage::Hit(row, access),
                    None => Coverage::Empty(&range, access),
                })?;
                if let Recency::Immediate(lru) = &mut self.recency {
                    lru.get_mut(entry.slot);
                }
                if row.is_some() {
                    remaining -= 1;
                    if remaining == 0 {
                        return Ok(CoverageEnd::PageFull);
                    }
                }
            }
            if examined >= budget {
                let next = entries
                    .peek()
                    .map_or(end, |(next, _, _)| next.near(reversed));
                // Finish ties, including gaps clipped to the same boundary. A
                // spanning proof must not skip a candidate in another index.
                if next == range.near(reversed) {
                    continue;
                }
                if &at == start {
                    // Rejected entries prove nothing. Account for the unknown
                    // prefix, never the far end of a rejected interval.
                    if let Some(gap) = uncovered(start, next) {
                        visit(Coverage::Missing(gap))?;
                    }
                    at = next.clone();
                } else if (reversed && next > &at) || (!reversed && next < &at) {
                    at = next.clone();
                }
                if &at != end {
                    return Ok(CoverageEnd::Budget(at, examined));
                }
                return Ok(CoverageEnd::Exhausted);
            }
        }
        if let Some(gap) = uncovered(&at, end) {
            visit(Coverage::Missing(gap))?;
        }
        Ok(CoverageEnd::Exhausted)
    }
}

impl Resident {
    pub(super) fn insert(&mut self, scope: &Scope, mut row: Arc<Row>) {
        let stamp = scope.policy.facts(&row.key).row.certified();
        if stamp == Stamp::Volatile {
            return;
        }
        let start = Cut::Before(row.key.clone());
        let requested = match &scope.policy.projection {
            Projection::FullRowsAt(_) => &Projection::All,
            projection => projection,
        };
        let mut merged = None;
        let mut replaced = None;
        if matches!(requested, Projection::All | Projection::Columns(_))
            && let Some(table) = self.tables.get(&scope.table)
        {
            let mut stale_gaps = Vec::new();
            for (have, index) in candidates(table, requested) {
                let Some((key, entry)) = index.range(..=&start).next_back() else {
                    continue;
                };
                let old = match &entry.fact {
                    Fact::Row(old) if key == &start => old,
                    Fact::Gap(end) if end > &start && row.matches(have) => {
                        if !stamp.covers(entry.stamp) || stamp == entry.stamp {
                            return;
                        }
                        stale_gaps.push(entry.slot);
                        continue;
                    }
                    _ => continue,
                };
                if !stamp.covers(entry.stamp) || (stamp == entry.stamp && have.covers(requested)) {
                    return;
                }
                if stamp == Stamp::Immutable && entry.stamp == Stamp::Immutable {
                    // At most one immutable latest-cell projection per key.
                    replaced = Some(entry.slot);
                    if !requested.covers(have) {
                        let (Projection::Columns(a), Projection::Columns(b)) =
                            (have.as_ref(), requested)
                        else {
                            unreachable!()
                        };
                        let mut columns = [a.as_slice(), b.as_slice()].concat();
                        columns.sort_unstable();
                        columns.dedup();
                        let union = Projection::Columns(columns);
                        // Prefer the most recent projection if the union cannot fit.
                        let budget = self
                            .capacity
                            .saturating_sub(INDEX_ROOT + Self::metadata_weight(scope, &union));
                        if let Some(combined) = old.try_merge(&row, a, budget) {
                            merged = Some(union);
                            row = combined;
                        }
                    }
                }
            }
            // A cell can contradict a gap in a different projection, including
            // the projection that fetched the cell before an immutable merge.
            for slot in stale_gaps {
                self.remove(slot, false);
            }
        }
        let projection = merged.as_ref().unwrap_or(requested);
        // A version may appear inside a previously traversed, progress-limited
        // gap. Forget that proof before exposing the row, even across eviction.
        let conflict = self.index(scope, projection).and_then(|index| {
            let (key, entry) = index.range(..=&start).next_back()?;
            (key == &start || matches!(&entry.fact, Fact::Gap(end) if end > &start))
                .then_some(entry)
        });
        if conflict.is_some_and(|old| !stamp.covers(old.stamp) || stamp == old.stamp) {
            return;
        }
        let conflict = match conflict {
            Some(old) if matches!(old.fact, Fact::Gap(_)) => {
                // Invalidation is independent of whether the row fits.
                self.remove(old.slot, false);
                None
            }
            other => other.map(|old| old.slot),
        };
        self.store(
            scope,
            projection,
            (start, Fact::Row(row)),
            stamp,
            replaced.into_iter().chain(conflict),
            Admission::Lru,
        );
    }

    pub(super) fn gap(&mut self, scope: &Scope, mut interval: Interval) {
        if matches!(scope.policy.projection, Projection::FullRowsAt(_)) {
            return;
        }
        let default = scope.policy.facts.gap;
        // A traversed singleton may have a different writer certificate
        // from the rest of the wire's interval.
        for (key, facts) in &scope.policy.overrides {
            if interval.contains(key) {
                self.admit_gap(scope, interval.advance(key, false), default);
                self.admit_gap(scope, Interval::point(key.clone()), facts.gap);
            }
        }
        self.admit_gap(scope, interval, default);
    }

    fn admit_gap(&mut self, scope: &Scope, mut interval: Interval, stamp: Stamp) {
        let stamp = stamp.certified();
        if stamp == Stamp::Volatile || scope.policy.empty(&interval.start, &interval.end) {
            return;
        }
        let projection = &scope.policy.projection;
        if matches!(projection, Projection::All | Projection::Columns(_))
            && let Some(table) = self.tables.get(&scope.table)
            && candidates(table, projection).any(|(have, index)| {
                have.as_ref() != projection && index.range(&interval.start..&interval.end).any(|(_, entry)| {
                    matches!(&entry.fact, Fact::Row(row) if row.matches(projection))
                })
            })
        {
            return;
        }
        // A stronger or incomparable proof splits the refresh into independent
        // runs. A late reply may reclaim weaker entries, but must not evict
        // the proofs that split it.
        let mut late = false;
        let mut replaced = Vec::new();
        while interval.start < interval.end {
            let mut run = interval.clone();
            let mut resume = None;
            let mut reclaimed = 0;
            let mut left = None;
            let mut right = None;
            if let Some(index) = self.index(scope, projection) {
                // Include touching gaps so adjacent proofs at the same progress coalesce.
                let first = index
                    .range(..&interval.start)
                    .next_back()
                    .map_or(&interval.start, |(start, _)| start);
                for (start, entry) in index.range(first..=&interval.end) {
                    let Fact::Gap(end) = &entry.fact else {
                        if start >= &interval.start && start < &interval.end {
                            return;
                        }
                        continue;
                    };
                    if end < &interval.start
                        || (stamp != entry.stamp
                            && (end == &interval.start || start == &interval.end))
                    {
                        continue;
                    }
                    if !stamp.covers(entry.stamp) {
                        // Reject a contradiction before publishing any part of the gap.
                        if !late
                            && index
                                .range(start..&interval.end)
                                .any(|(_, entry)| matches!(entry.fact, Fact::Row(_)))
                        {
                            return;
                        }
                        late = true;
                        run.end = start.clone();
                        resume = Some(end.clone());
                        break;
                    }
                    if stamp == entry.stamp {
                        if start < &run.start {
                            run.start = start.clone();
                        }
                        if end > &run.end {
                            run.end = end.clone();
                        }
                    } else {
                        if start < &run.start {
                            left = Some((start.clone(), run.start.clone(), entry.stamp));
                        }
                        if end > &run.end {
                            right = Some((run.end.clone(), end.clone(), entry.stamp));
                        }
                    }
                    reclaimed += entry.weight;
                    replaced.push(entry.slot);
                }
            }
            if run.start < run.end
                && self.store(
                    scope,
                    projection,
                    (run.start, Fact::Gap(run.end)),
                    stamp,
                    replaced.drain(..),
                    if late {
                        Admission::Spare { reclaimed }
                    } else {
                        Admission::Lru
                    },
                )
            {
                // Older fragments must not displace the refresh or other entries.
                for (start, end, stamp) in left.into_iter().chain(right) {
                    self.store(
                        scope,
                        projection,
                        (start, Fact::Gap(end)),
                        stamp,
                        [],
                        Admission::Spare { reclaimed: 0 },
                    );
                }
            }
            let Some(start) = resume else { break };
            interval.start = start;
        }
    }

    fn index(&self, scope: &Scope, projection: &Projection) -> Option<&Index> {
        Some(&self.tables.get(&scope.table)?.get(projection)?.entries)
    }

    fn metadata_weight(scope: &Scope, projection: &Projection) -> usize {
        // Charge index and LRU slots, table and projection metadata, and their
        // backing storage. The row already charges the key shared by both slots.
        size_of::<(Cut, Entry)>()
             + SLOT_WEIGHT
             // The slot stores the Arc pointer. Its allocation holds both counts and the bit.
             + size_of::<(usize, usize, AtomicBool)>()
             + size_of::<(Arc<str>, Table)>()
            + scope.table.len()
            + size_of::<(Arc<Projection>, ProjectionIndex)>()
            + size_of::<Projection>()
            + 4 * size_of::<usize>()
            + match projection {
                Projection::All | Projection::FullRowsAt(_) => 0,
                Projection::Columns(cols) => {
                    cols.len() * size_of::<Bytes>() + cols.iter().map(Bytes::len).sum::<usize>()
                }
                Projection::Exact(bytes)
                | Projection::AsOf {
                    identity: bytes, ..
                } => bytes.len(),
            }
    }

    fn store(
        &mut self,
        scope: &Scope,
        projection: &Projection,
        (start, fact): (Cut, Fact),
        stamp: Stamp,
        replaced: impl IntoIterator<Item = u32>,
        admission: Admission,
    ) -> bool {
        let weight = Self::metadata_weight(scope, projection)
            + match &fact {
                Fact::Row(row) => row.weight(),
                Fact::Gap(end) => cut_len(&start) + cut_len(end),
            };
        let standalone = weight + INDEX_ROOT;
        if standalone > self.capacity {
            scope.stats.for_stamp(stamp).count("oversized", 1);
            return false;
        }
        // Removing the last fact can release the very index we need.
        // Recheck after evictions, but only when its cost can affect fit.
        let fits = |cache: &Self, remaining: usize| {
            standalone <= remaining
                || (weight <= remaining && cache.index(scope, projection).is_some())
        };
        if let Admission::Spare { reclaimed } = admission
            && !fits(self, self.capacity - self.weight + reclaimed)
        {
            return false;
        }
        for slot in replaced {
            self.remove(slot, false);
        }
        // Consumers can re-mark a fact during eviction. Bound the extra probes
        // across all victims of this admission, even if every fact is hot.
        let stats = scope.stats.for_stamp(stamp);
        let mut chances = self.lru.len().min(MAX_SECOND_CHANCES);
        let mut marked_evictions = 0;
        while !fits(self, self.capacity - self.weight) {
            let slot = self.lru.lru().unwrap();
            if chances > 0
                && self
                    .lru
                    .peek(slot)
                    .referenced
                    .swap(false, Ordering::Relaxed)
            {
                self.lru.get_mut(slot);
                chances -= 1;
                if chances == 0 {
                    stats.count("second_chance_exhausted", 1);
                }
                continue;
            }
            if chances == 0 && self.lru.peek(slot).referenced.load(Ordering::Relaxed) {
                marked_evictions += 1;
            }
            self.remove(slot, true);
        }
        if marked_evictions != 0 {
            stats.count("marked_eviction", marked_evictions);
        }
        let (start, fact) = match fact {
            Fact::Row(row) => {
                row.outstanding(-1);
                (Cut::Before(row.key.clone()), Fact::Row(row))
            }
            Fact::Gap(end) => (detached(start), Fact::Gap(detached(end))),
        };
        let table = self.tables.entry(scope.table.clone()).or_default();
        let projection = match table.get_key_value(projection) {
            Some((key, _)) => key.clone(),
            None => Arc::new(match projection {
                Projection::Columns(cols) => {
                    Projection::Columns(cols.iter().map(|q| Bytes::copy_from_slice(q)).collect())
                }
                other => other.clone(),
            }),
        };
        let slot = self.lru.insert(Key {
            table: scope.table.clone(),
            projection: projection.clone(),
            start: start.clone(),
            referenced: Arc::new(AtomicBool::new(false)),
        });
        self.weight += weight;
        stats.resident(weight as i64);
        let index = table.entry(projection).or_insert_with(|| {
            self.weight += INDEX_ROOT;
            stats.resident(INDEX_ROOT as i64);
            ProjectionIndex {
                entries: Index::new(),
                stats: stats.clone(),
            }
        });
        index.entries.insert(
            start,
            Entry {
                slot,
                stamp,
                fact,
                weight,
                stats: stats.clone(),
            },
        );
        true
    }

    fn remove(&mut self, slot: u32, evicted: bool) {
        let key = self.lru.remove(slot);
        let table = self.tables.get_mut(&key.table).unwrap();
        let index = table.get_mut(&key.projection).unwrap();
        let entry = index.entries.remove(&key.start).unwrap();
        self.weight -= entry.weight;
        if evicted {
            entry.stats.count("eviction", 1);
        }
        if index.entries.is_empty() {
            self.weight -= INDEX_ROOT;
            table.remove(&key.projection);
        }
        if table.is_empty() {
            self.tables.remove(&key.table);
        }
    }
}

fn cut_len(cut: &Cut) -> usize {
    match cut {
        Cut::Before(k) | Cut::After(k) => k.len(),
        Cut::Min | Cut::Max => 0,
    }
}

fn detached(cut: Cut) -> Cut {
    match cut {
        Cut::Before(k) => Cut::Before(Bytes::copy_from_slice(&k)),
        Cut::After(k) => Cut::After(Bytes::copy_from_slice(&k)),
        Cut::Min | Cut::Max => cut,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Facts, Policy};
    use super::*;

    fn scope(projection: Projection) -> Scope {
        Scope {
            table: "table".into(),
            policy: Policy::immutable(projection),
            retry: Default::default(),
            stats: Stats::default(),
        }
    }

    fn columns(qualifiers: &[&'static str]) -> Scope {
        let mut scope = scope(Projection::Columns(
            qualifiers.iter().copied().map(Bytes::from).collect(),
        ));
        scope.policy.facts.gap = Stamp::Volatile;
        scope
    }

    fn row(key: &'static str, timestamp: i64, cells: &[(&'static str, &'static str)]) -> Arc<Row> {
        let cells = cells
            .iter()
            .map(|&(k, v)| (Bytes::from(k), Bytes::from(v)))
            .collect();
        Row::new((key.into(), cells, timestamp), &Stats::default())
    }

    fn range(start: &'static str, end: &'static str) -> Interval {
        Interval {
            start: Cut::Before(start.into()),
            end: Cut::Before(end.into()),
        }
    }

    #[test]
    fn resident_rows_and_gaps_release_transport_buffers() {
        let mut cache = Resident::new(8192);
        let all = scope(Projection::All);
        let mut frame = vec![0; 1 << 20];
        frame[..5].copy_from_slice(b"akcqv");
        let frame = Bytes::from(frame);
        let cells = vec![(frame.slice(3..4), frame.slice(4..5))];
        cache.insert(
            &all,
            Row::new((frame.slice(1..2), cells, 1), &Stats::default()),
        );
        cache.gap(
            &all,
            Interval {
                start: Cut::Before(frame.slice(0..1)),
                end: Cut::Before(frame.slice(2..3)),
            },
        );
        assert_eq!(
            cache
                .lookup(&all, &Bytes::from_static(b"k"))
                .unwrap()
                .unwrap()
                .cells[0]
                .1,
            "v"
        );
        assert_eq!(
            cache.coverage(&all, &range("a", "c")),
            [(range("a", "c"), false)]
        );
        assert!(
            frame.is_unique(),
            "a cached slice still pins the transport frame"
        );
    }

    #[test]
    fn a_projection_that_fits_replaces_an_oversized_union() {
        let mut cache = Resident::new(8192);
        let key = Bytes::from("k");
        let a = columns(&["a"]);
        let b = columns(&["b"]);
        cache.insert(&a, row("k", 1, &[("a", "1")]));
        cache.capacity = cache.weight();
        cache.insert(&b, row("k", 1, &[("b", "2")]));
        assert_eq!(
            cache.lookup(&b, &key).unwrap().unwrap().cells,
            [("b".into(), "2".into())]
        );
        assert!(cache.lookup(&a, &key).is_none());
        assert_eq!(cache.weight(), cache.capacity);
    }

    #[test]
    fn a_scan_keeps_both_matches_and_omission_proofs_recent() {
        let all = scope(Projection::All);
        for (column, matched) in [("q", true), ("other", false)] {
            let mut cache = Resident::new(8192);
            for key in ["a", "b"] {
                cache.insert(&all, row(key, 1, &[("q", "1")]));
            }
            cache.limit_to_current_weight();
            let a = Interval::point("a".into());
            assert_eq!(cache.coverage(&columns(&[column]), &a), [(a, matched)]);
            cache.insert(&all, row("c", 1, &[("q", "1")]));
            assert!(cache.lookup(&all, &"a".into()).is_some());
            assert!(cache.lookup(&all, &"b".into()).is_none());
        }
    }

    #[test]
    fn lazy_matches_and_omissions_get_a_second_chance_only_on_demand() {
        let all = scope(Projection::All);
        for column in ["q", "absent"] {
            let mut query = scope(Projection::Columns(vec![column.into()]));
            query.policy.retention = Some(2);
            for demand in [false, true] {
                let mut cache = Resident::new(8192);
                for key in ["a", "b"] {
                    cache.insert(&all, row(key, 1, &[("q", "1")]));
                }
                cache.limit_to_current_weight();
                let first = Interval::point("a".into());
                cache
                    .visit_coverage(&query, &first, false, None, 1, |item| {
                        let access = match item {
                            Coverage::Hit(_, Some(access)) if column == "q" => access,
                            Coverage::Empty(_, Some(access)) if column == "absent" => access,
                            _ => panic!("expected a lazy match or omission proof"),
                        };
                        if demand {
                            access.mark();
                        }
                        Ok(())
                    })
                    .unwrap();
                cache.insert(&all, row("c", 1, &[("q", "1")]));
                assert_eq!(cache.lookup(&all, &"a".into()).is_some(), demand);
                assert_eq!(cache.lookup(&all, &"b".into()).is_some(), !demand);
            }
        }
    }

    #[test]
    fn only_advancing_gap_proofs_offer_access() {
        let mut cache = Resident::new(8192);
        let mut all = scope(Projection::All);
        all.policy.facts.gap = Stamp::Through(10, 0);
        let mut query = scope(Projection::Columns(vec!["v".into()]));
        query.policy.retention = Some(2);
        let outer = range("a", "z");
        let inner = range("k", "m");
        cache.gap(&all, outer.clone());
        cache.gap(&query, inner.clone());
        for reversed in [false, true] {
            for required in [10, 11] {
                query.policy.facts.gap = Stamp::Through(required, 0);
                let mut proofs = Vec::new();
                cache
                    .read_coverage(&query, &outer, reversed, None, 16, |item| {
                        if let Coverage::Empty(range, access) = item {
                            proofs.push((range.clone(), access.is_some()));
                        }
                        Ok(())
                    })
                    .unwrap();
                if required == 10 {
                    assert_eq!(proofs, [(outer.clone(), true), (inner.clone(), false)]);
                } else {
                    assert_eq!(proofs, [(inner.clone(), true)]);
                }
            }
        }
    }

    #[test]
    fn delayed_marks_do_not_follow_gap_merges_splits_or_reused_slots() {
        let mut cache = Resident::new(8192);
        let mut early = scope(Projection::All);
        early.policy.retention = Some(2);
        early.policy.facts.gap = Stamp::Through(10, 0);
        let proof = |cache: &Resident, interval: Interval| {
            let mut handle = None;
            cache
                .read_coverage(&early, &interval, false, None, 1, |item| {
                    let Coverage::Empty(_, Some(access)) = item else {
                        panic!("expected a gap proof")
                    };
                    handle = Some(access);
                    Ok(())
                })
                .unwrap();
            handle.unwrap()
        };
        cache.gap(&early, range("a", "c"));
        let slot = cache.lru.lru().unwrap();
        let old = proof(&cache, range("a", "c"));
        cache.gap(&early, range("c", "z"));
        assert_eq!(cache.lru.lru(), Some(slot));
        old.mark();
        let merged = proof(&cache, range("a", "z"));
        assert!(!merged.0.load(Ordering::Relaxed));

        let mut later = scope(Projection::All);
        later.policy.facts.gap = Stamp::Through(20, 0);
        cache.gap(&later, range("c", "m"));
        merged.mark();
        let left = proof(&cache, range("a", "c"));
        let middle = proof(&cache, range("c", "m"));
        let right = proof(&cache, range("m", "z"));
        assert!(!left.0.load(Ordering::Relaxed));
        assert!(!middle.0.load(Ordering::Relaxed));
        assert!(!right.0.load(Ordering::Relaxed));
        proof(&cache, range("d", "f")).mark();
        assert!(middle.0.load(Ordering::Relaxed));
        assert!(!left.0.load(Ordering::Relaxed));
        assert!(!right.0.load(Ordering::Relaxed));

        cache.insert(&early, row("k", 1, &[("q", "v")]));
        let index = cache.index(&early, &Projection::All).unwrap();
        assert_eq!(index[&Cut::Before("k".into())].slot, slot);
        middle.mark();
        assert!(!cache.lru.peek(slot).referenced.load(Ordering::Relaxed));
    }

    #[test]
    fn a_row_refresh_replaces_the_access_bit_and_its_resident_charge() {
        let mut cache = Resident::new(8192);
        let mut all = scope(Projection::All);
        all.policy.retention = Some(2);
        all.policy.facts.row = Stamp::Through(10, 0);
        let point = Interval::point("k".into());
        let old = row("k", 1, &[("q", "1")]);
        let payload = old.weight();
        cache.insert(&all, old);
        let slot = cache.lru.lru().unwrap();
        let mut pending = None;
        cache
            .read_coverage(&all, &point, false, None, 1, |item| {
                let Coverage::Hit(_, Some(access)) = item else {
                    panic!("expected a lazy hit")
                };
                pending = Some(access);
                Ok(())
            })
            .unwrap();

        // Each Arc allocation includes two reference counts in addition to
        // its contents. The bit allocation is padded to word alignment.
        let table = size_of::<(Arc<str>, Table)>() + all.table.len();
        let projection = size_of::<(Arc<Projection>, ProjectionIndex)>() + size_of::<Projection>();
        let metadata = table + projection + size_of::<(Cut, Entry)>() + SLOT_WEIGHT;
        let minimum = INDEX_ROOT + payload + metadata + 7 * size_of::<usize>();
        assert!(cache.weight() >= minimum);
        cache.limit_to_current_weight();
        all.policy.facts.row = Stamp::Through(20, 0);
        cache.insert(&all, row("k", 2, &[("q", "2")]));
        assert_eq!(cache.weight(), cache.capacity);
        assert_eq!(cache.lru.lru(), Some(slot));
        pending.unwrap().mark();
        assert!(!cache.lru.peek(slot).referenced.load(Ordering::Relaxed));
        assert_eq!(
            cache.lookup(&all, &"k".into()).unwrap().unwrap().timestamp,
            2
        );
    }

    #[test]
    fn multi_row_eviction_skips_interleaved_lazy_hits() {
        let mut all = scope(Projection::All);
        all.policy.retention = Some(2);
        let rows = ["0", "1", "2", "3"].map(|key| row(key, 1, &[("q", "v")]));
        let weight = Resident::metadata_weight(&all, &Projection::All) + rows[0].weight();
        let mut cache = Resident::new(INDEX_ROOT + rows.len() * weight);
        for row in rows {
            cache.insert(&all, row);
        }
        for key in ["0", "2"] {
            let point = Interval::point(key.into());
            cache
                .read_coverage(&all, &point, false, None, 1, |item| {
                    let Coverage::Hit(_, Some(access)) = item else {
                        panic!("expected a lazy hit")
                    };
                    access.mark();
                    Ok(())
                })
                .unwrap();
        }

        // One extra byte forces a second eviction.
        cache.insert(&all, row("4", 1, &[("q", "vv")]));
        for key in ["0", "2", "4"] {
            let hit = cache.lookup(&all, &key.into());
            assert!(matches!(hit, Some(Some(_))), "row {key}");
        }
        for key in ["1", "3"] {
            assert!(cache.lookup(&all, &key.into()).is_none(), "row {key}");
        }
    }

    #[test]
    fn second_chances_are_bounded_per_admission_across_all_victims() {
        // Each case starts with every resident marked. A small list makes
        // one revolution; a large list skips exactly the first sixteen.
        for (count, victims, first_victim) in [(4u8, 1, 0), (64, 1, 16), (64, 12, 16)] {
            let mut cache = Resident::new(1 << 20);
            let metrics = super::super::KvMetrics::new(&prometheus::Registry::new());
            let mut all = scope(Projection::All);
            all.policy.retention = Some(2);
            all.stats = Stats(Some(Arc::new(super::super::Labels {
                metrics: metrics.clone(),
                table: all.table.clone(),
                sealed: Default::default(),
                shape: "scan",
                freshness: "sealed",
            })));
            let events = |name| {
                metrics
                    .cache_events
                    .with_label_values(&["table", "scan", "sealed", name])
                    .get()
            };
            let key = |i| Bytes::from(vec![i]);
            let item = |i, bytes| {
                let cells = vec![("q".into(), Bytes::from(vec![0; bytes]))];
                Row::new((key(i), cells, 1), &all.stats)
            };
            for i in 0..count {
                cache.insert(&all, item(i, 1));
            }
            cache.limit_to_current_weight();
            let bounds = Interval {
                start: Cut::Min,
                end: Cut::Max,
            };
            cache
                .read_coverage(&all, &bounds, false, None, usize::MAX, |evidence| {
                    if let Coverage::Hit(_, Some(access)) = evidence {
                        access.mark();
                    }
                    Ok(())
                })
                .unwrap();

            // Size the incoming row to displace an exact number of facts.
            let weight = (cache.weight() - INDEX_ROOT) / usize::from(count);
            cache.insert(&all, item(count, 1 + (usize::from(victims) - 1) * weight));
            assert_eq!(cache.weight(), cache.capacity);
            assert_eq!(events("second_chance_exhausted"), 1);
            assert_eq!(events("eviction"), u64::from(victims));
            let marked = if first_victim == 0 { 0 } else { victims };
            assert_eq!(events("marked_eviction"), u64::from(marked));
            let evicted = first_victim..first_victim + victims;
            let index = cache.index(&all, &Projection::All).unwrap();
            for i in 0..=count {
                let entry = index.get(&Cut::Before(key(i)));
                assert_eq!(entry.is_none(), evicted.contains(&i), "row {i}");
                if let Some(entry) = entry {
                    assert_eq!(
                        cache
                            .lru
                            .peek(entry.slot)
                            .referenced
                            .load(Ordering::Relaxed),
                        i >= 16 && i < count,
                        "row {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn immutable_columns_merge_in_wire_order_and_preserve_omissions() {
        let mut cache = Resident::new(8192);
        let key = Bytes::from("k");
        cache.insert(&columns(&["b", "d"]), row("k", 1, &[("b", "")]));
        cache.insert(
            &columns(&["a", "b", "c"]),
            row("k", 2, &[("a", "1"), ("b", ""), ("c", "3")]),
        );
        let hit = cache
            .lookup(&columns(&["a", "b", "c", "d"]), &key)
            .unwrap()
            .unwrap();
        assert_eq!(
            hit.cells,
            vec![
                ("a".into(), "1".into()),
                ("b".into(), Bytes::new()),
                ("c".into(), "3".into())
            ]
        );
        let scope_bc = columns(&["b", "c"]);
        let subset = cache.lookup(&scope_bc, &key).unwrap().unwrap();
        assert!(Arc::ptr_eq(&subset, &hit));
        assert_eq!(
            subset.into_raw(&scope_bc.policy.projection).1,
            hit.cells[1..]
        );
        assert!(matches!(cache.lookup(&columns(&["d"]), &key), Some(None)));
        assert!(cache.lookup(&columns(&["e"]), &key).is_none());
        assert!(cache.lookup(&scope(Projection::All), &key).is_none());
        cache.insert(
            &scope(Projection::All),
            row("k", 2, &[("a", "1"), ("b", ""), ("c", "3")]),
        );
        assert!(matches!(cache.lookup(&columns(&["e"]), &key), Some(None)));
    }

    #[test]
    fn paused_projections_charge_shared_payloads_once_across_merges_and_eviction() {
        let metrics = super::super::KvMetrics::new(&prometheus::Registry::new());
        let mut cache = Resident::new(1 << 20);
        let mut held = Vec::new();
        let mut gauges = Vec::new();
        let payload = 32 * 1024;
        for (column, shape) in [("a", "point"), ("b", "batch"), ("c", "scan")] {
            let mut s = columns(&[column]);
            s.stats = Stats(Some(Arc::new(super::super::Labels {
                metrics: metrics.clone(),
                table: s.table.clone(),
                sealed: Default::default(),
                shape,
                freshness: "sealed",
            })));
            gauges.push(metrics.cache_bytes.with_label_values(&[
                "table",
                shape,
                "sealed",
                "outstanding",
            ]));
            let cells = vec![(column.into(), Bytes::from(vec![1; payload]))];
            let incoming = Row::new(("k".into(), cells, 1), &s.stats);
            cache.insert(&s, incoming.clone());
            held.push(incoming);
            held.push(cache.lookup(&s, &"k".into()).unwrap().unwrap());
            for gauge in &gauges {
                assert!(
                    (0.0..1024.0).contains(&gauge.get()),
                    "outstanding: {}",
                    gauge.get()
                );
            }
        }
        drop(cache);
        for gauge in &gauges {
            assert!((payload as f64..(payload + 2048) as f64).contains(&gauge.get()));
        }
        let merged = held.pop().unwrap();
        drop(held);
        for gauge in &gauges {
            assert!(gauge.get() >= payload as f64);
        }
        drop(merged);
        for gauge in gauges {
            assert_eq!(gauge.get(), 0.0);
        }
    }

    #[test]
    fn a_rejected_union_does_not_split_the_next_rows_payload_charge() {
        let metrics = super::super::KvMetrics::new(&prometheus::Registry::new());
        let stats = Stats(Some(Arc::new(super::super::Labels {
            metrics: metrics.clone(),
            table: "table".into(),
            sealed: Default::default(),
            shape: "point",
            freshness: "sealed",
        })));
        let gauge =
            metrics
                .cache_bytes
                .with_label_values(&["table", "point", "sealed", "outstanding"]);
        let make = |cells: &[(&'static str, usize)]| {
            Row::new(
                (
                    "k".into(),
                    cells
                        .iter()
                        .map(|&(q, n)| (q.into(), Bytes::from(vec![0; n])))
                        .collect(),
                    1,
                ),
                &stats,
            )
        };
        let mut cache = Resident::new(80 * 1024);
        let big = 32 * 1024;
        cache.insert(&columns(&["a", "b"]), make(&[("a", big), ("b", big)]));
        let held = make(&[("b", big), ("c", big)]);
        cache.insert(&columns(&["b", "c"]), held.clone());
        cache.insert(&columns(&["d"]), make(&[("d", 1)]));
        assert!(matches!(
            cache.lookup(&columns(&["b", "c", "d"]), &"k".into()),
            Some(Some(_))
        ));
        assert!(
            (0.0..1024.0).contains(&gauge.get()),
            "outstanding {}",
            gauge.get()
        );
        drop(cache);
        drop(held);
        assert_eq!(gauge.get(), 0.0);
    }

    #[test]
    fn mutable_columns_require_one_read_and_both_writers() {
        let mut cache = Resident::new(8192);
        let key = Bytes::from("k");
        let mut a = columns(&["a"]);
        let mut b = columns(&["b"]);
        let mut both = columns(&["a", "b"]);
        for scope in [&mut a, &mut b, &mut both] {
            scope.policy.facts.row = Stamp::Through(10, 20);
        }
        cache.insert(&a, row("k", 1, &[("a", "1")]));
        cache.insert(&b, row("k", 2, &[("b", "2")]));
        assert!(cache.lookup(&both, &key).is_none());
        both.policy.facts.row = Stamp::Through(10, 21);
        cache.insert(&both, row("k", 3, &[("a", "1"), ("b", "3")]));
        a.policy.facts.row = Stamp::Through(11, 20);
        assert!(cache.lookup(&a, &key).is_none());
        let sealed = columns(&["a", "b"]);
        assert!(cache.lookup(&sealed, &key).is_none());
        cache.insert(&sealed, row("k", 4, &[("a", "1"), ("b", "4")]));
        cache.insert(&both, row("k", 3, &[("a", "1"), ("b", "3")]));
        assert_eq!(cache.lookup(&b, &key).unwrap().unwrap().timestamp, 4);
        assert_eq!(cache.lookup(&sealed, &key).unwrap().unwrap().timestamp, 4);
    }

    #[test]
    fn coverage_selects_the_strongest_row_before_filtering_and_counting_matches() {
        let mut cache = Resident::new(16 * 1024);
        let mut all = scope(Projection::All);
        all.policy.facts.row = Stamp::Through(10, 0);
        let mut subset = columns(&["a", "b"]);
        subset.policy.facts.row = Stamp::Through(20, 0);
        let mut query = columns(&["a"]);
        query.policy.facts.row = all.policy.facts.row;
        for key in ["b", "d"] {
            cache.insert(&all, row(key, 1, &[("a", "old")]));
            cache.insert(&subset, row(key, 2, &[("b", "other")]));
        }
        cache.insert(&all, row("c", 1, &[("a", "old")]));
        let latest = row("c", 2, &[("a", "new")]);
        cache.insert(&subset, latest.clone());

        for (reversed, first) in [(false, "b"), (true, "d")] {
            let mut seen = Vec::new();
            cache
                .visit_coverage(
                    &query,
                    &range("a", "z"),
                    reversed,
                    Some(1),
                    usize::MAX,
                    |item| {
                        match item {
                            Coverage::Hit(row, _) => {
                                seen.push((Interval::point(row.key.clone()), Some(row.clone())))
                            }
                            Coverage::Empty(range, _) => seen.push((range.clone(), None)),
                            Coverage::Missing(_) => {}
                        }
                        Ok(())
                    },
                )
                .unwrap();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[0].0, Interval::point(first.into()));
            assert!(seen[0].1.is_none());
            assert_eq!(seen[1].0, Interval::point("c".into()));
            assert!(Arc::ptr_eq(seen[1].1.as_ref().unwrap(), &latest));
        }
    }

    #[test]
    fn budget_finishes_tied_projections_before_filtering() {
        let mut cache = Resident::new(16 * 1024);
        let mut all = scope(Projection::All);
        all.policy.facts.row = Stamp::Through(10, 0);
        let mut newer = columns(&["a", "b"]);
        newer.policy.facts.row = Stamp::Through(20, 0);
        let mut query = columns(&["a"]);
        query.policy.facts.row = all.policy.facts.row;
        for key in ["b", "c", "d"] {
            cache.insert(&all, row(key, 1, &[("a", "old")]));
            cache.insert(&newer, row(key, 2, &[("b", "other")]));
        }
        let bounds = Interval {
            start: Cut::Before("b".into()),
            end: Cut::After("d".into()),
        };
        for (reversed, key) in [(false, "b"), (true, "d")] {
            let first = Interval::point(key.into());
            for budget in [1, 2] {
                let mut seen = Vec::new();
                let stop = cache
                    .visit_coverage(&query, &bounds, reversed, Some(1), budget, |item| {
                        let Coverage::Empty(interval, None) = item else {
                            panic!("stale result or wire hole")
                        };
                        seen.push(interval.clone());
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(seen, std::slice::from_ref(&first));
                assert_eq!(stop, CoverageEnd::Budget(first.far(reversed).clone(), 2));
            }
        }
    }

    #[test]
    fn budget_does_not_skip_overlapping_candidates_or_trust_a_stale_gaps_far_end() {
        let mut cache = Resident::new(16 * 1024);
        let mut all = scope(Projection::All);
        all.policy.facts.gap = Stamp::Through(10, 0);
        cache.gap(&all, range("a", "z"));
        let mut subset = scope(Projection::Columns(vec!["v".into()]));
        cache.gap(&subset, range("k", "m"));
        let bounds = range("b", "y");
        for reversed in [false, true] {
            for stale in [false, true] {
                subset.policy.facts.gap = Stamp::Through(if stale { 11 } else { 10 }, 0);
                let mut missing = Vec::new();
                let stop = cache
                    .visit_coverage(&subset, &bounds, reversed, None, 1, |item| {
                        if let Coverage::Missing(gap) = item {
                            missing.push(gap);
                        }
                        Ok(())
                    })
                    .unwrap();
                let prefix = if reversed {
                    range("m", "y")
                } else {
                    range("b", "k")
                };
                assert_eq!(stop, CoverageEnd::Budget(prefix.far(reversed).clone(), 1));
                assert_eq!(missing, if stale { vec![prefix] } else { vec![] });
            }
        }
    }

    #[test]
    fn sparse_as_of_searches_pay_for_their_independent_indexes() {
        let mut cache = Resident::new(64 * 1024);
        let query = |id| {
            scope(Projection::AsOf {
                identity: vec![id; 32],
                end_micros: 100,
            })
        };
        let bounds = range("a", "z");
        for id in 0..64 {
            cache.gap(&query(id), bounds.clone());
        }
        // Sixty-four independent tree roots alone need more than 64 KiB.
        assert!(cache.coverage(&query(0), &bounds).is_empty());
        assert_eq!(
            cache.coverage(&query(63), &bounds),
            [(bounds.clone(), false)]
        );

        // Facts sharing one filter need only one root.
        let mut cache = Resident::new(64 * 1024);
        let all = scope(Projection::All);
        for id in 0..64u8 {
            cache.gap(&all, Interval::point(Bytes::from(vec![id])));
        }
        assert_eq!(
            cache
                .coverage(
                    &all,
                    &Interval {
                        start: Cut::Min,
                        end: Cut::Max
                    }
                )
                .len(),
            64
        );
    }

    #[test]
    fn as_of_reuse_checks_identity_timestamp_and_gap_progress_separately() {
        let mut cache = Resident::new(8192);
        let query = |identity, end_micros, progress| {
            let mut s = scope(Projection::AsOf {
                identity: vec![identity],
                end_micros,
            });
            s.policy.facts.gap = Stamp::Through(progress, 0);
            s
        };
        let key = Bytes::from("k");
        let original = query(1, 1001, 90);
        cache.gap(&original, range("a", "k"));
        cache.insert(&original, row("k", 800, &[("deleted", "")]));
        let scan = range("b", "z");
        let point = Interval::point(key.clone());
        assert_eq!(
            cache.coverage(&query(1, 801, 90), &scan),
            vec![(range("b", "k"), false), (point.clone(), true)]
        );
        assert_eq!(
            cache.coverage(&query(1, 800, 90), &scan),
            vec![(range("b", "k"), false)]
        );
        assert!(cache.lookup(&query(1, 800, 90), &key).is_none());
        assert_eq!(
            cache
                .lookup(&query(1, 801, 90), &key)
                .unwrap()
                .unwrap()
                .timestamp,
            800
        );
        assert_eq!(
            cache.coverage(&query(1, 1001, 91), &scan),
            vec![(point, true)]
        );
        for other in [
            query(1, 1002, 90),
            query(0, 801, 90),
            query(2, 801, 90),
            scope(Projection::Exact(vec![1])),
            scope(Projection::All),
        ] {
            assert!(cache.coverage(&other, &scan).is_empty());
            assert!(cache.lookup(&other, &key).is_none());
        }
    }

    #[test]
    fn page_limits_count_only_matching_rows_in_scan_order() {
        let mut cache = Resident::new(8192);
        let all = scope(Projection::All);
        let only_a = scope(Projection::Columns(vec!["a".into()]));
        let scan = range("a", "z");
        cache.gap(&all, range("d", "e"));
        cache.gap(&all, range("a", "b"));
        cache.gap(&all, range("g", "z"));
        for (key, qualifier) in [("b", "b"), ("c", "a"), ("e", "a"), ("f", "b")] {
            cache.insert(&all, row(key, 1, &[(qualifier, "v")]));
        }
        assert_eq!(
            cache.coverage_for_page(&only_a, &scan, false, Some(1)),
            vec![
                (range("a", "b"), false),
                (Interval::point("b".into()), false),
                (Interval::point("c".into()), true),
            ]
        );
        assert_eq!(
            cache.coverage_for_page(&only_a, &scan, true, Some(1)),
            vec![
                (range("g", "z"), false),
                (Interval::point("f".into()), false),
                (Interval::point("e".into()), true),
            ]
        );

        // Neither page used the middle gap, so it remains first for eviction.
        cache.capacity = cache.weight();
        cache.gap(&all, range("0", "1"));
        assert!(cache.coverage(&all, &range("d", "e")).is_empty());
    }

    #[test]
    fn as_of_indexes_share_one_page_limit_and_count_each_match_once() {
        let mut cache = Resident::new(8192);
        let query = |end_micros| {
            scope(Projection::AsOf {
                identity: vec![1],
                end_micros,
            })
        };
        cache.insert(&query(100), row("b", 90, &[("a", "v")]));
        cache.insert(&query(100), row("d", 50, &[("a", "v")]));
        cache.insert(&query(110), row("c", 40, &[("a", "v")]));
        cache.insert(&query(110), row("d", 50, &[("a", "v")]));
        cache.insert(&query(110), row("e", 30, &[("a", "v")]));
        let scan = range("a", "z");
        for (reversed, expected) in [(false, ["c", "d", "e"]), (true, ["e", "d", "c"])] {
            for limit in 1..=3 {
                assert_eq!(
                    cache.coverage_for_page(&query(80), &scan, reversed, Some(limit)),
                    expected[..limit as usize]
                        .iter()
                        .map(|&key| (Interval::point(key.into()), true))
                        .collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn overlapping_gaps_coalesce_by_observed_progress_not_request_bound() {
        let mut cache = Resident::new(8192);
        let mut s = scope(Projection::All);
        for (required, interval) in [(80, range("a", "d")), (90, range("c", "f"))] {
            s.policy.facts.gap = Stamp::Bounded {
                observed: 100,
                required,
            };
            cache.gap(&s, interval);
        }
        s.policy.facts.gap = Stamp::Through(100, 0);
        cache.gap(&s, range("e", "z"));
        assert_eq!(
            cache.coverage(&s, &range("a", "z")),
            vec![(range("a", "z"), false)]
        );
    }

    #[test]
    fn refreshing_a_subrange_preserves_older_gap_proofs_on_both_sides() {
        let mut cache = Resident::new(8192);
        let mut earlier = scope(Projection::All);
        earlier.policy.facts.gap = Stamp::Through(100, 0);
        let mut later = scope(Projection::All);
        later.policy.facts.gap = Stamp::Through(110, 0);
        let whole = range("a", "z");
        cache.gap(&earlier, whole.clone());
        cache.gap(&later, range("c", "m"));
        cache.gap(&earlier, whole.clone());
        assert_eq!(
            cache.coverage(&later, &whole),
            vec![(range("c", "m"), false)]
        );
        assert_eq!(
            cache.coverage(&earlier, &whole),
            vec![
                (range("a", "c"), false),
                (range("c", "m"), false),
                (range("m", "z"), false),
            ]
        );
    }

    #[test]
    fn late_gap_fills_holes_without_downgrading_newer_proofs() {
        let mut cache = Resident::new(8192);
        let mut s = scope(Projection::All);
        s.policy.facts.gap = Stamp::Through(20, 0);
        cache.gap(&s, range("f", "m"));
        cache.gap(&s, range("m", "t"));
        let whole = range("a", "z");
        s.policy.facts.gap = Stamp::Through(10, 0);
        cache.gap(&s, whole.clone());
        assert_eq!(
            cache.coverage(&s, &whole),
            vec![
                (range("a", "f"), false),
                (range("f", "t"), false),
                (range("t", "z"), false),
            ]
        );
        s.policy.facts.gap = Stamp::Through(20, 0);
        assert_eq!(cache.coverage(&s, &whole), vec![(range("f", "t"), false)]);
    }

    #[test]
    fn late_gap_upgrades_weaker_overlaps_on_both_sides_of_a_newer_proof() {
        let mut cache = Resident::new(8192);
        let mut s = scope(Projection::All);
        let whole = range("a", "z");
        s.policy.facts.gap = Stamp::Through(10, 0);
        cache.gap(&s, whole.clone());
        s.policy.facts.gap = Stamp::Through(20, 0);
        cache.gap(&s, range("f", "m"));
        s.policy.facts.gap = Stamp::Through(15, 0);
        cache.gap(&s, range("c", "t"));
        assert_eq!(
            cache.coverage(&s, &whole),
            vec![
                (range("c", "f"), false),
                (range("f", "m"), false),
                (range("m", "t"), false),
            ]
        );
        s.policy.facts.gap = Stamp::Through(20, 0);
        assert_eq!(cache.coverage(&s, &whole), vec![(range("f", "m"), false)]);
        s.policy.facts.gap = Stamp::Through(10, 0);
        for outer in [range("a", "c"), range("t", "z")] {
            assert_eq!(cache.coverage(&s, &outer), vec![(outer, false)]);
        }
    }

    #[test]
    fn late_gap_reuses_weaker_entries_at_capacity_without_evicting_newer_proofs() {
        let mut cache = Resident::new(8192);
        let mut s = scope(Projection::All);
        s.policy.facts.gap = Stamp::Through(20, 0);
        cache.gap(&s, range("c", "f"));
        cache.gap(&s, range("m", "t"));
        s.policy.facts.gap = Stamp::Through(10, 0);
        cache.gap(&s, range("f", "m"));
        cache.capacity = cache.weight();

        let whole = range("a", "z");
        s.policy.facts.gap = Stamp::Through(15, 0);
        cache.gap(&s, whole.clone());
        assert_eq!(
            cache.coverage(&s, &whole),
            vec![
                (range("c", "f"), false),
                (range("f", "m"), false),
                (range("m", "t"), false),
            ]
        );
        s.policy.facts.gap = Stamp::Through(20, 0);
        assert_eq!(
            cache.coverage(&s, &whole),
            vec![(range("c", "f"), false), (range("m", "t"), false)]
        );
    }

    #[test]
    fn older_gap_fragments_do_not_evict_a_refresh() {
        let mut cache = Resident::new(8192);
        let mut s = scope(Projection::All);
        s.policy.facts.gap = Stamp::Through(1, 0);
        cache.gap(&s, range("a", "z"));
        cache.capacity = cache.weight();
        s.policy.facts.gap = Stamp::Through(2, 0);
        cache.gap(&s, range("c", "m"));
        assert_eq!(
            cache.coverage(&s, &range("a", "z")),
            vec![(range("c", "m"), false)]
        );
    }

    #[test]
    fn broad_gap_requires_both_default_and_overridden_progress() {
        let mut cache = Resident::new(8192);
        let whole = range("a", "z");
        let key = Bytes::from("k");
        let point = Interval::point(key.clone());
        let mut base = scope(Projection::All);
        base.policy.facts.gap = Stamp::Through(10, 0);
        cache.gap(&base, whole.clone());

        let mut query = scope(Projection::All);
        query
            .policy
            .overrides
            .insert(key.clone(), base.policy.facts.clone());
        assert!(cache.coverage(&query, &whole).is_empty());
        assert_eq!(cache.coverage(&query, &point), [(point.clone(), false)]);

        query.policy.facts.gap = base.policy.facts.gap;
        query.policy.overrides.get_mut(&key).unwrap().gap = Stamp::Through(11, 0);
        assert!(cache.coverage(&query, &whole).is_empty());
        assert!(cache.coverage(&query, &point).is_empty());
        query.policy.overrides.get_mut(&key).unwrap().gap = Stamp::Volatile;
        cache.gap(&query, whole.clone());
        assert!(cache.coverage(&query, &whole).is_empty());
        assert!(cache.coverage(&query, &point).is_empty());
    }

    #[test]
    fn singleton_absence_and_presence_keep_the_first_equal_observation() {
        let key = Bytes::from("k");
        let point = Interval::point(key.clone());
        let mut active = scope(Projection::All);
        let stamp = Stamp::Bounded {
            observed: 10,
            required: 9,
        };
        active.policy.overrides.insert(
            key.clone(),
            Facts {
                row: stamp,
                gap: stamp,
            },
        );
        for present in [false, true] {
            let mut cache = Resident::new(8192);
            for insert in [present, !present] {
                if insert {
                    cache.insert(&active, row("k", 10, &[("q", "v")]));
                } else {
                    cache.gap(&active, point.clone());
                }
            }
            assert_eq!(cache.coverage(&active, &point), [(point.clone(), present)]);
            let sealed = scope(Projection::All);
            assert!(cache.coverage(&sealed, &point).is_empty());
            cache.insert(&sealed, row("k", 11, &[("q", "final")]));
            cache.gap(&active, point.clone());
            assert_eq!(cache.lookup(&sealed, &key).unwrap().unwrap().timestamp, 11);
        }
    }

    #[test]
    fn newer_refresh_wins_even_when_the_older_request_covers_its_bound() {
        let mut cache = Resident::new(8192);
        let key = Bytes::from("k");
        let active = |observed, required| {
            let mut s = scope(Projection::Exact(vec![1]));
            let stamp = Stamp::Bounded { observed, required };
            s.policy.overrides.insert(
                key.clone(),
                Facts {
                    row: stamp,
                    gap: stamp,
                },
            );
            s
        };
        cache.insert(&active(100, 80), row("k", 100, &[("a", "100")]));
        cache.insert(&active(90, 80), row("k", 90, &[("a", "90")]));
        assert_eq!(
            cache
                .lookup(&active(101, 100), &key)
                .unwrap()
                .unwrap()
                .timestamp,
            100
        );
        assert!(cache.lookup(&active(101, 101), &key).is_none());
        let sealed = scope(Projection::Exact(vec![1]));
        assert!(cache.lookup(&sealed, &key).is_none());
        cache.insert(&sealed, row("k", 102, &[("a", "102")]));
        cache.insert(&active(101, 101), row("k", 101, &[("a", "101")]));
        assert_eq!(cache.lookup(&sealed, &key).unwrap().unwrap().timestamp, 102);
    }

    #[test]
    fn evicting_a_match_leaves_a_hole_between_surviving_gaps() {
        let mut cache = Resident::new(8192);
        let s = scope(Projection::All);
        let key = Bytes::from("k");
        let held = row("k", 1, &[("a", "v")]);
        cache.insert(&s, held.clone());
        let left = range("a", "k");
        let right = Interval {
            start: Cut::After(key.clone()),
            end: Cut::Before("z".into()),
        };
        cache.gap(&s, left.clone());
        cache.gap(&s, right.clone());
        // Allow the second table's index, but only one row across both tables.
        cache.capacity = cache.weight() + INDEX_ROOT;
        let mut other = scope(Projection::All);
        other.table = "other".into();
        cache.insert(&other, row("k", 2, &[("a", "w")]));
        assert!(cache.lookup(&s, &key).is_none());
        assert_eq!(
            cache.coverage(&s, &range("a", "z")),
            vec![(left, false), (right, false)]
        );
        assert_eq!(cache.lookup(&other, &key).unwrap().unwrap().timestamp, 2);
        assert_eq!(held.cells[0].1, "v");
        assert!(cache.weight() <= cache.capacity);
    }

    #[test]
    fn stale_gaps_cannot_hide_an_insert_or_reappear_after_eviction() {
        let mut cache = Resident::new(8192);
        let mut early = scope(Projection::All);
        early.policy.facts.gap = Stamp::Through(1, 0);
        let key = Bytes::from("k");
        let point = Interval::point(key.clone());
        cache.gap(&early, range("a", "z"));
        assert_eq!(cache.coverage(&early, &point), vec![(point.clone(), false)]);
        cache.insert(&early, row("k", 1, &[("a", "v")]));
        cache.gap(&early, range("a", "z"));
        assert_eq!(cache.coverage(&early, &point), vec![(point.clone(), true)]);
        cache.capacity = cache.weight();
        cache.insert(&early, row("m", 2, &[("a", "w")]));
        assert!(cache.coverage(&early, &point).is_empty());
    }

    #[test]
    fn oversized_match_invalidates_a_weaker_gap_without_becoming_resident() {
        let mut cache = Resident::new(8192);
        let mut s = scope(Projection::Exact(vec![1]));
        s.policy.facts.gap = Stamp::Through(1, 0);
        let point = Interval::point("k".into());
        cache.gap(&s, range("a", "z"));
        assert_eq!(cache.coverage(&s, &point), vec![(point.clone(), false)]);
        cache.capacity = cache.weight();
        let cells = vec![("a".into(), Bytes::from(vec![0; cache.capacity]))];
        cache.insert(&s, Row::new(("k".into(), cells, 1), &s.stats));
        assert!(cache.coverage(&s, &point).is_empty());
    }

    #[test]
    fn merged_match_invalidates_its_original_projection_gap() {
        let mut cache = Resident::new(8192);
        let mut b = columns(&["b"]);
        b.policy.facts.gap = Stamp::Through(1, 0);
        let key = Bytes::from("k");
        let point = Interval::point(key.clone());
        cache.gap(&b, range("a", "z"));
        cache.insert(&columns(&["a"]), row("k", 1, &[("a", "1")]));
        assert_eq!(cache.coverage(&b, &point), vec![(point.clone(), false)]);
        cache.insert(&b, row("k", 1, &[("b", "2")]));
        cache.gap(&b, range("a", "z"));
        assert_eq!(cache.coverage(&b, &point), vec![(point.clone(), true)]);
        cache.evict_rows(&b.table, &key, &key);
        assert!(cache.coverage(&b, &point).is_empty());
    }

    #[test]
    fn reused_slots_keep_gap_and_row_recency_independent() {
        let mut cache = Resident::new(8192);
        let all = scope(Projection::All);
        let first = range("a", "b");
        let second = range("c", "d");
        cache.gap(&all, first.clone());
        cache.gap(&all, second.clone());
        cache.insert(&all, row("k", 1, &[("q", "v")]));
        cache.limit_to_current_weight();

        assert_eq!(cache.coverage(&all, &first), [(first.clone(), false)]);
        cache.gap(&all, range("e", "f"));
        assert!(cache.coverage(&all, &second).is_empty());
        assert!(cache.lookup(&all, &"k".into()).is_some());
        cache.gap(&all, second.clone());
        assert!(cache.coverage(&all, &first).is_empty());
        assert_eq!(cache.coverage(&all, &second), [(second, false)]);
        assert!(cache.lookup(&all, &"k".into()).is_some());
        assert_eq!(cache.weight(), cache.capacity);
    }

    #[test]
    fn mixed_size_churn_reuses_peak_slot_storage() {
        let mut cache = Resident::new(64 * 1024);
        let all = scope(Projection::All);
        let key = |n: u16| Bytes::copy_from_slice(&n.to_be_bytes());
        let mut peak = None;
        for _ in 0..4 {
            for n in 0..512 {
                cache.gap(&all, Interval::point(key(n)));
            }
            let gaps = cache.lru.len();
            let capacity = cache.lru.capacity();
            assert_eq!(capacity, *peak.get_or_insert(capacity));
            assert!(capacity <= 2 * gaps);
            assert_eq!(
                cache.weight(),
                INDEX_ROOT
                    + gaps as usize * (Resident::metadata_weight(&all, &Projection::All) + 4)
            );
            for n in 512..544 {
                let cells = vec![("q".into(), Bytes::from(vec![0; 8192]))];
                cache.insert(&all, Row::new((key(n), cells, 1), &all.stats));
            }
            assert!(cache.weight() <= cache.capacity);
            assert!(cache.lookup(&all, &key(543)).is_some());
            assert!(cache.lookup(&all, &key(512)).is_none());
            assert!(cache.coverage(&all, &Interval::point(key(511))).is_empty());
            assert_eq!(cache.lru.capacity(), capacity);
            assert_eq!(
                cache.index(&all, &Projection::All).unwrap().len(),
                cache.lru.len() as usize
            );
            eprintln!(
                "gaps={gaps} rows={} slots={capacity} unused_slot_bytes={} weight={}",
                cache.lru.len(),
                (capacity - cache.lru.len()) as usize * SLOT_WEIGHT,
                cache.weight()
            );
        }
    }

    #[test]
    fn byte_limit_counts_metadata_without_evicting_for_oversized_entries() {
        let mut cache = Resident::new(8192);
        let s = scope(Projection::All);
        let first = row("a", 1, &[("q", "1")]);
        let weak = Arc::downgrade(&first);
        cache.insert(&s, first);
        cache.insert(&s, row("b", 2, &[("q", "2")]));
        cache.capacity = cache.weight();
        assert!(cache.lookup(&s, &"b".into()).is_some());
        let held = cache.lookup(&s, &"a".into()).unwrap().unwrap();
        cache.insert(&s, row("c", 3, &[("q", "3")]));
        assert!(cache.lookup(&s, &"b".into()).is_none());
        let huge = scope(Projection::Exact(vec![0; cache.capacity]));
        cache.insert(&huge, row("d", 4, &[("q", "4")]));
        cache.gap(&huge, range("d", "z"));
        assert!(cache.coverage(&huge, &range("a", "z")).is_empty());
        assert_eq!(cache.weight(), cache.capacity);
        assert!(cache.lookup(&s, &"a".into()).is_some());
        assert!(cache.lookup(&s, &"c".into()).is_some());
        cache.clear();
        assert_eq!(cache.weight(), 0);
        assert!(weak.upgrade().is_some());
        drop(held);
        assert!(weak.upgrade().is_none());
    }
}
