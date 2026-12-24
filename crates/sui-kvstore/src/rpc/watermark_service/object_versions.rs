// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use prometheus::IntCounter;
use prometheus::IntCounterVec;
use prometheus::IntGaugeVec;
use prometheus::Registry;
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_counter_with_registry;
use prometheus::register_int_gauge_vec_with_registry;
use sui_types::base_types::ObjectID;

use crate::rpc::proto::v1alpha::NoVersionAdvance;
use crate::rpc::proto::v1alpha::ObjectVersionChanges;
use crate::rpc::proto::v1alpha::ObjectVersionReset;
use crate::rpc::proto::v1alpha::subscribe_object_versions_response::Coverage;

/// Identifies the semantics of the rows in `object_versions_by_checkpoint`.
pub const OBJECT_VERSION_SCHEMA_VERSION: u32 = 1;

/// Leave room for watermarks and framing below the default 4 MiB gRPC decode limit.
pub const MAX_CHANGE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_CHANGE_CHECKPOINTS: u64 = 300;

// About a minute of replay at five checkpoints per second, with headroom for bursts of IDs.
const MAX_REPLAY_CHECKPOINTS: usize = 300;
const MAX_REPLAY_BYTES: usize = 4 * 1024 * 1024;
const MAX_STAGED_CHECKPOINTS: usize = 512;
const MAX_STAGED_BYTES: usize = 8 * 1024 * 1024;

/// A single writer's checkpoint changes, shared by its processor, relay and subscribers.
#[derive(Clone)]
pub struct ObjectVersionUpdates(Arc<Updates>);

struct Updates {
    history: Mutex<History>,
    retained_bytes: IntGaugeVec,
    checkpoints: IntGaugeVec,
    losses: IntCounterVec,
    replay_evictions: IntCounter,
    frames: IntCounterVec,
    sent_bytes: IntCounter,
}

#[derive(Default)]
struct History {
    /// Processing may finish out of order. An explicit empty value proves no rows changed.
    staged: BTreeMap<u64, Bytes>,
    staged_bytes: usize,
    /// The contiguous suffix ending at `through`. Missing input breaks the suffix.
    replay: VecDeque<Bytes>,
    replay_bytes: usize,
    through: Option<u64>,
}

impl ObjectVersionUpdates {
    pub fn new(registry: &Registry) -> anyhow::Result<Self> {
        Ok(Self(Arc::new(Updates {
            history: Mutex::default(),
            retained_bytes: register_int_gauge_vec_with_registry!(
                "kvstore_object_version_retained_bytes",
                "Packed ID bytes held by the writer",
                &["buffer"],
                registry
            )?,
            checkpoints: register_int_gauge_vec_with_registry!(
                "kvstore_object_version_retained_checkpoints",
                "Checkpoints held by the writer, including empty checkpoints",
                &["buffer"],
                registry
            )?,
            losses: register_int_counter_vec_with_registry!(
                "kvstore_object_version_history_losses_total",
                "Dropped checkpoints and discontinuities in object-version history",
                &["reason"],
                registry
            )?,
            replay_evictions: register_int_counter_with_registry!(
                "kvstore_object_version_replay_evictions_total",
                "Checkpoints retired from the bounded replay window",
                registry
            )?,
            frames: register_int_counter_vec_with_registry!(
                "kvstore_object_version_frames_total",
                "Object-version response frames by coverage or reset reason",
                &["reason"],
                registry
            )?,
            sent_bytes: register_int_counter_with_registry!(
                "kvstore_object_version_sent_bytes_total",
                "Packed ID bytes emitted across object-version subscriptions",
                registry
            )?,
        })))
    }

    /// Stage the complete set of version row keys before the processor hands off its rows.
    /// No subscriber sees this checkpoint until the durable watermark covers it.
    pub fn stage<'a>(&self, checkpoint: u64, ids: impl ExactSizeIterator<Item = &'a ObjectID>) {
        // Cohort replay can start below this pipeline's stored watermark. Skip
        // packing those IDs, then recheck at insertion in case the relay advanced.
        if self
            .0
            .history
            .lock()
            .through
            .is_some_and(|through| checkpoint <= through)
        {
            return;
        }
        if ids.len() > MAX_CHANGE_BYTES / ObjectID::LENGTH {
            self.0.losses.with_label_values(&["oversize"]).inc();
            return;
        }
        let mut packed = Vec::with_capacity(ids.len() * ObjectID::LENGTH);
        for id in ids {
            packed.extend_from_slice(id.as_ref());
        }

        let mut history = self.0.history.lock();
        if history.through.is_some_and(|through| checkpoint <= through) {
            return;
        }
        history.staged_bytes += packed.len();
        if let Some(previous) = history.staged.insert(checkpoint, packed.into()) {
            history.staged_bytes -= previous.len();
        }
        while history.staged.len() > MAX_STAGED_CHECKPOINTS
            || history.staged_bytes > MAX_STAGED_BYTES
        {
            let Some((_, ids)) = history.staged.pop_first() else {
                break;
            };
            history.staged_bytes -= ids.len();
            self.0.losses.with_label_values(&["staging_eviction"]).inc();
        }
        self.0
            .record_size("staging", history.staged.len(), history.staged_bytes);
    }

    #[cfg(test)]
    pub(crate) fn staged_ids(&self, checkpoint: u64) -> Vec<ObjectID> {
        self.0.history.lock().staged[&checkpoint]
            .chunks_exact(ObjectID::LENGTH)
            .map(|bytes| ObjectID::from_bytes(bytes).unwrap())
            .collect()
    }

    /// The durable relay calls this before notifying subscribers. Walk only staged checkpoints:
    /// a stored watermark can be arbitrarily far ahead of the available history.
    pub(super) fn advance(&self, durable: u64) {
        let mut history = self.0.history.lock();
        if history.through.is_some_and(|through| durable <= through) {
            return;
        }
        while let Some(entry) = history.staged.first_entry() {
            let checkpoint = *entry.key();
            if checkpoint > durable {
                break;
            }
            let ids = entry.remove();
            history.staged_bytes -= ids.len();
            if history
                .through
                .is_some_and(|prev| prev.checked_add(1) != Some(checkpoint))
            {
                history.break_continuity(&self.0);
            }
            history.through = Some(checkpoint);
            history.replay_bytes += ids.len();
            history.replay.push_back(ids);
            while history.replay.len() > MAX_REPLAY_CHECKPOINTS
                || history.replay_bytes > MAX_REPLAY_BYTES
            {
                let Some(ids) = history.replay.pop_front() else {
                    break;
                };
                history.replay_bytes -= ids.len();
                self.0.replay_evictions.inc();
            }
        }
        if history.through != Some(durable) {
            history.break_continuity(&self.0);
            history.through = Some(durable);
        }
        self.0
            .record_size("staging", history.staged.len(), history.staged_bytes);
        self.0
            .record_size("replay", history.replay.len(), history.replay_bytes);
    }

    /// Sample exactly (from, through], even if the relay advanced after the subscriber sampled
    /// the watermarks. Release the lock before concatenating or yielding anything to gRPC.
    fn replay(&self, from: u64, through: u64) -> Result<Bytes, &'static str> {
        let count = through.checked_sub(from).ok_or("missing_history")?;
        if count > MAX_CHANGE_CHECKPOINTS {
            return Err("checkpoint_limit");
        }
        let history = self.0.history.lock();
        let offset = history
            .through
            .and_then(|last| last.checked_sub(through))
            .ok_or("missing_history")?;
        if offset > history.replay.len() as u64 {
            return Err("missing_history");
        }
        let end = history.replay.len() - offset as usize;
        let start = end.checked_sub(count as usize).ok_or("missing_history")?;
        if count == 1 {
            return Ok(history.replay[start].clone());
        }
        let len: usize = history.replay.range(start..end).map(Bytes::len).sum();
        if len > MAX_CHANGE_BYTES {
            return Err("byte_limit");
        }
        let chunks: Vec<_> = history.replay.range(start..end).cloned().collect();
        drop(history);
        let mut packed = Vec::with_capacity(len);
        for ids in chunks {
            packed.extend_from_slice(&ids);
        }
        Ok(packed.into())
    }

    pub(super) fn coverage(&self, cursor: Option<u64>, through: u64) -> Coverage {
        let reset_reason = if let Some(from) = cursor {
            if from == through {
                self.0.frames.with_label_values(&["unchanged"]).inc();
                return Coverage::NoVersionAdvance(NoVersionAdvance {});
            }
            match self.replay(from, through) {
                Ok(ids) => {
                    self.0.frames.with_label_values(&["changes"]).inc();
                    self.0.sent_bytes.inc_by(ids.len() as u64);
                    return Coverage::Changes(ObjectVersionChanges {
                        from_exclusive: Some(from),
                        through_inclusive: Some(through),
                        packed_ids: Some(ids),
                    });
                }
                Err(reason) => reason,
            }
        } else {
            "initial"
        };
        self.0.frames.with_label_values(&[reset_reason]).inc();
        Coverage::Reset(ObjectVersionReset {
            through_inclusive: Some(through),
        })
    }
}

impl History {
    fn break_continuity(&mut self, updates: &Updates) {
        if self.through.is_some() {
            updates.losses.with_label_values(&["missing_input"]).inc();
        }
        self.replay.clear();
        self.replay_bytes = 0;
    }
}

impl Updates {
    fn record_size(&self, buffer: &str, checkpoints: usize, bytes: usize) {
        self.retained_bytes
            .with_label_values(&[buffer])
            .set(bytes as i64);
        self.checkpoints
            .with_label_values(&[buffer])
            .set(checkpoints as i64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn updates() -> ObjectVersionUpdates {
        ObjectVersionUpdates::new(&Registry::new()).unwrap()
    }

    fn assert_reset(updates: &ObjectVersionUpdates, from: u64, through: u64) {
        assert_eq!(
            updates.coverage(Some(from), through),
            Coverage::Reset(ObjectVersionReset {
                through_inclusive: Some(through)
            })
        );
    }

    #[tokio::test]
    async fn only_contiguous_suffix_survives_staging_and_replay_evictions() {
        let updates = updates();
        updates.advance(0);
        let end = MAX_STAGED_CHECKPOINTS as u64 + 1;
        for cp in (1..=end).rev() {
            updates.stage(cp, std::iter::empty());
        }
        updates.advance(2);
        assert_reset(&updates, 0, 2);
        assert_eq!(updates.replay(1, 2).unwrap(), Bytes::new());

        updates.advance(end);
        let floor = end - MAX_REPLAY_CHECKPOINTS as u64;
        assert_reset(&updates, floor - 1, floor + 1);
        assert_eq!(updates.replay(floor, end).unwrap(), Bytes::new());
        // A late duplicate cannot overwrite the history of a durable checkpoint.
        updates.stage(end, [ObjectID::new([7; 32])].iter());
        assert_eq!(updates.replay(end - 1, end).unwrap(), Bytes::new());
    }

    #[tokio::test]
    async fn missing_input_and_large_watermark_jumps_never_create_empty_coverage() {
        let updates = updates();
        updates.advance(0);
        updates.stage(1, std::iter::empty());
        updates.advance(u64::MAX - 1);
        assert_reset(&updates, u64::MAX - 2, u64::MAX - 1);
        assert_reset(&updates, 0, u64::MAX - 1);
        updates.stage(u64::MAX, [ObjectID::new([8; 32])].iter());
        updates.advance(u64::MAX);
        assert_eq!(
            updates.replay(u64::MAX - 1, u64::MAX).unwrap(),
            Bytes::from_static(&[8; 32])
        );
        assert_reset(&updates, u64::MAX - 2, u64::MAX);
    }

    #[tokio::test]
    async fn byte_bounds_reject_oversize_checkpoints_and_ranges_without_truncation() {
        let updates = updates();
        let id = ObjectID::new([9; 32]);
        let limit = MAX_CHANGE_BYTES / ObjectID::LENGTH;
        updates.stage(1, std::iter::repeat_n(&id, limit + 1));
        updates.advance(1);
        assert_reset(&updates, 0, 1);

        let staged = (MAX_STAGED_BYTES / MAX_CHANGE_BYTES) as u64;
        let end = 2 + staged;
        for cp in 2..=end {
            updates.stage(cp, std::iter::repeat_n(&id, limit));
        }
        updates.advance(2);
        assert_reset(&updates, 1, 2);
        updates.advance(end);
        assert_eq!(
            updates.replay(end - 1, end).unwrap().len(),
            MAX_CHANGE_BYTES
        );
        assert_reset(&updates, end - 2, end);
        let floor = end - (MAX_REPLAY_BYTES / MAX_CHANGE_BYTES) as u64;
        assert_reset(&updates, floor - 1, floor);
        assert_eq!(
            updates.replay(floor, floor + 1).unwrap().len(),
            MAX_CHANGE_BYTES
        );
    }
}
