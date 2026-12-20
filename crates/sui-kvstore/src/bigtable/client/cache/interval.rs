// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::cmp::Ordering;
use std::ops::Bound;

use bytes::Bytes;

use super::super::{EndKey, RowRange, StartKey, row_range};

/// A boundary between keys. Using half-open intervals avoids inventing a predecessor
/// or successor for an arbitrary byte string.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Cut {
    Min,
    Before(Bytes),
    After(Bytes),
    Max,
}

impl Ord for Cut {
    fn cmp(&self, other: &Self) -> Ordering {
        use Cut::*;
        match (self, other) {
            (Min, Min) | (Max, Max) => Ordering::Equal,
            (Min, _) | (_, Max) => Ordering::Less,
            (Max, _) | (_, Min) => Ordering::Greater,
            (Before(a), Before(b)) | (After(a), After(b)) => a.cmp(b),
            (Before(a), After(b)) => a.cmp(b).then(Ordering::Less),
            (After(a), Before(b)) => a.cmp(b).then(Ordering::Greater),
        }
    }
}

impl PartialOrd for Cut {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Interval {
    pub(super) start: Cut,
    pub(super) end: Cut,
}

impl From<RowRange> for Interval {
    fn from(range: RowRange) -> Self {
        Self {
            start: match range.start_key {
                None => Cut::Min,
                Some(StartKey::StartKeyClosed(key) | StartKey::StartKeyOpen(key))
                    if key.is_empty() =>
                {
                    Cut::Min
                }
                Some(StartKey::StartKeyClosed(key)) => Cut::Before(key),
                Some(StartKey::StartKeyOpen(key)) => Cut::After(key),
            },
            end: match range.end_key {
                None => Cut::Max,
                Some(EndKey::EndKeyClosed(key) | EndKey::EndKeyOpen(key)) if key.is_empty() => {
                    Cut::Max
                }
                Some(EndKey::EndKeyClosed(key)) => Cut::After(key),
                Some(EndKey::EndKeyOpen(key)) => Cut::Before(key),
            },
        }
    }
}

impl Interval {
    pub(super) fn point(key: Bytes) -> Self {
        Self {
            start: Cut::Before(key.clone()),
            end: Cut::After(key),
        }
    }

    pub(super) fn contains(&self, key: &Bytes) -> bool {
        self.start <= Cut::Before(key.clone()) && self.end >= Cut::After(key.clone())
    }

    pub(super) fn range(&self) -> RowRange {
        row_range(
            match &self.start {
                Cut::Min => Bound::Unbounded,
                Cut::Before(k) => Bound::Included(k.clone()),
                Cut::After(k) => Bound::Excluded(k.clone()),
                Cut::Max => unreachable!(),
            },
            match &self.end {
                Cut::Max => Bound::Unbounded,
                Cut::Before(k) => Bound::Excluded(k.clone()),
                Cut::After(k) => Bound::Included(k.clone()),
                Cut::Min => unreachable!(),
            },
        )
    }

    /// Consume the prefix traversed up to a returned key, excluding the key from the gap.
    pub(super) fn advance(&mut self, key: &Bytes, reversed: bool) -> Self {
        let mut gap = self.clone();
        if reversed {
            self.end = Cut::Before(key.clone());
            gap.start = Cut::After(key.clone());
        } else {
            self.start = Cut::After(key.clone());
            gap.end = Cut::Before(key.clone());
        }
        gap
    }
}
