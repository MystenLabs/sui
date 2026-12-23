// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Result, ensure};

use super::Metrics;

pub(super) const UNIT: u64 = 64;
const WAYS: usize = 8;
const LENGTH_BITS: u32 = 14;
const POSITION_BITS: u32 = 42;
const END: u64 = (1 << POSITION_BITS) * UNIT;
pub(super) const MAX_RECORD: usize = (1 << LENGTH_BITS) * UNIT as usize;

/// High to low: absolute position in 64-byte units (42 bits), units minus one
/// (14 bits), fingerprint (8 bits). The first unit is reserved so zero is empty.
/// Stop appending at 256 TiB of logical writes. Never reconstruct a generation
/// from a physical offset: even an untouched slot may survive arbitrarily many wraps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Locator(u64);

impl Locator {
    pub(super) fn position(self) -> u64 {
        (self.0 >> (LENGTH_BITS + 8)) * UNIT
    }

    pub(super) fn len(self) -> usize {
        (((self.0 >> 8) & ((1 << LENGTH_BITS) - 1)) + 1) as usize * UNIT as usize
    }
}

/// The shadow pays for an independent tag in addition to the serving slot.
#[derive(Clone, Copy, Default)]
struct Entry<Tag> {
    locator: Locator,
    tag: Tag,
}

pub(super) struct Directory<Tag> {
    sets: Vec<[Entry<Tag>; WAYS]>,
    capacity: u64,
    cursor: u64,
    occupied: i64,
    metrics: Metrics,
}

impl<Tag> Directory<Tag> {
    // A client and its replacement can overlap while outstanding I/O drains.
    fn account_capacity(&self, delta: i64) {
        let bytes = self.sets.capacity() * size_of::<[Entry<Tag>; WAYS]>();
        self.metrics
            .add("capacity_bytes", delta * self.capacity as i64);
        self.metrics
            .add("slots", delta * (self.sets.len() * WAYS) as i64);
        self.metrics.add("directory_bytes", delta * bytes as i64);
    }
}

impl<Tag> Drop for Directory<Tag> {
    fn drop(&mut self) {
        self.metrics.add("occupied_slots", -self.occupied);
        self.metrics
            .add("logical_bytes", -((self.cursor - UNIT) as i64));
        self.account_capacity(-1);
    }
}

pub(super) fn validate(capacity: u64, budget: usize) -> Result<()> {
    ensure!(
        (UNIT..=1 << 40).contains(&capacity) && capacity.is_multiple_of(UNIT),
        "disk capacity-bytes must be a multiple of 64 between 64 bytes and 1 TiB"
    );
    ensure!(
        budget >= size_of::<[Locator; WAYS]>(),
        "disk index-capacity-bytes must be at least 64"
    );
    Ok(())
}

impl<Tag: Copy + Default + Eq> Directory<Tag> {
    pub(super) fn new(capacity: u64, budget: usize, metrics: &Metrics) -> Result<Self> {
        validate(capacity, budget)?;
        let count = budget / size_of::<[Locator; WAYS]>();
        let mut sets = Vec::new();
        sets.try_reserve_exact(count)?;
        sets.resize(count, [Entry::default(); WAYS]);
        let directory = Self {
            sets,
            capacity,
            cursor: UNIT,
            occupied: 0,
            metrics: metrics.clone(),
        };
        directory.account_capacity(1);
        Ok(directory)
    }

    fn index(&self, hash: u64) -> usize {
        (hash >> 8) as usize % self.sets.len()
    }

    pub(super) fn lookup(&self, hash: u64, tag: Tag) -> Option<Locator> {
        self.sets[self.index(hash)]
            .iter()
            .find(|entry| {
                entry.locator.0 as u8 == hash as u8 && entry.tag == tag && self.live(entry.locator)
            })
            .map(|entry| entry.locator)
    }

    fn live(&self, locator: Locator) -> bool {
        locator.0 != 0 && locator.position() >= self.cursor.saturating_sub(self.capacity)
    }

    /// Reserve before touching the file. Even a failed write permanently retires
    /// overlapping records. No record straddles the physical end of the file.
    pub(super) fn reserve(&mut self, hash: u64, len: usize) -> Option<Locator> {
        let metrics = &self.metrics;
        debug_assert!(len > 0 && len.is_multiple_of(UNIT as usize));
        if len > MAX_RECORD || len as u64 > self.capacity {
            metrics.count("oversize", 1);
            return None;
        }
        let len = len as u64;
        let tail = self.capacity - self.cursor % self.capacity;
        let padding = if len > tail { tail } else { 0 };
        let position = self.cursor + padding;
        if position + len > END {
            metrics.count("cursor_exhausted", 1);
            return None;
        }
        self.cursor = position + len;
        metrics.add("logical_bytes", (len + padding) as i64);
        metrics.count("padding_bytes", padding);
        Some(Locator(
            ((position / UNIT) << (LENGTH_BITS + 8)) | (((len / UNIT) - 1) << 8) | (hash & 255),
        ))
    }

    pub(super) fn publish(&mut self, hash: u64, tag: Tag, locator: Locator) {
        let metrics = &self.metrics;
        if !self.live(locator) {
            return;
        }
        let index = self.index(hash);
        let oldest = self.cursor.saturating_sub(self.capacity);
        let set = &mut self.sets[index];
        let mut expired = 0;
        for entry in &mut *set {
            if entry.locator.0 != 0 && entry.locator.position() < oldest {
                *entry = Entry::default();
                expired += 1;
            }
        }
        metrics.count("expired_slots", expired);
        // Only one candidate per fingerprint is reachable, even in the shadow.
        // Replace it before consuming a free slot or evicting the oldest record.
        let victim = set
            .iter_mut()
            .min_by_key(|entry| {
                let loc = entry.locator;
                (loc.0 == 0 || loc.0 as u8 != hash as u8, loc.position())
            })
            .unwrap();
        let displaced = victim.locator.0 != 0;
        *victim = Entry { locator, tag };
        metrics.count("displacements", displaced.into());
        let delta = i64::from(!displaced) - expired as i64;
        self.occupied += delta;
        metrics.add("occupied_slots", delta);
        metrics.count("inserts", 1);
        metrics.record(locator.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bit_budget_and_exhaustion() {
        assert_eq!(size_of::<Entry<()>>(), 8);
        assert_eq!(size_of::<Entry<u64>>(), 16);
        let metrics = Metrics::default();
        assert!(Directory::<()>::new(65, 64, &metrics).is_err());
        assert!(Directory::<()>::new(1 << 41, 64, &metrics).is_err());
        assert!(Directory::<()>::new(64, 63, &metrics).is_err());
        let mut dir = Directory::new(500 << 30, 64, &metrics).unwrap();
        assert!(dir.lookup(0, ()).is_none());
        let first = dir.reserve(0, 64).unwrap();
        dir.publish(0, (), first);
        assert_eq!(dir.lookup(0, ()).unwrap().len(), 64);
        dir.cursor = END - MAX_RECORD as u64;
        let last = dir.reserve(255, MAX_RECORD).unwrap();
        assert_eq!(last.position(), END - MAX_RECORD as u64);
        assert_eq!(last.len(), MAX_RECORD);
        assert!(dir.reserve(0, 64).is_none());
        assert!(dir.lookup(0, ()).is_none());
    }

    #[tokio::test]
    async fn collisions_padding_and_fifo() {
        let metrics = Metrics::default();
        let mut dir = Directory::new(12 * UNIT, 64, &metrics).unwrap();
        for tag in 0..9 {
            let loc = dir.reserve(tag, 64).unwrap();
            dir.publish(tag, tag, loc);
        }
        assert!(dir.lookup(0, 0).is_none());
        assert!(dir.lookup(1, 1).is_some());
        let next = dir.reserve(2, 192).unwrap();
        assert_eq!(next.position(), 12 * UNIT);
        assert!(dir.lookup(1, 1).is_none());
        assert!(dir.lookup(2, 2).is_some());
        dir.reserve(2, 64).unwrap();
        assert!(dir.lookup(2, 2).is_none());
    }

    #[tokio::test]
    async fn replacing_a_fingerprint_keeps_every_other_live_slot() {
        let metrics = Metrics::default();
        let mut directory = Directory::new(1024, 64, &metrics).unwrap();
        for key in 0..8 {
            let locator = directory.reserve(key, 64).unwrap();
            directory.publish(key, key, locator);
        }
        for key in [7, 263] {
            let locator = directory.reserve(key, 64).unwrap();
            directory.publish(key, key, locator);
            assert_eq!(directory.lookup(key, key), Some(locator));
            for other in 0..7 {
                assert!(directory.lookup(other, other).is_some());
            }
        }
        assert!(directory.lookup(7, 7).is_none());
    }

    #[tokio::test]
    async fn newer_fingerprint_collision_masks_a_live_shadow_hit() {
        let metrics = Metrics::default();
        let mut directory = Directory::new(1024, 64, &metrics).unwrap();
        let first = directory.reserve(1, 64).unwrap();
        directory.publish(1, 10, first);
        let second = directory.reserve(257, 64).unwrap();
        directory.publish(257, 20, second);
        assert!(directory.live(first));
        assert_eq!(directory.lookup(1, 10), None);
        assert_eq!(directory.lookup(257, 20), Some(second));
    }
}
