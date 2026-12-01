// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Each method group's height, and the task that refreshes them on the fullnode.

use std::sync::Arc;

use sui_types::storage::CheckpointIndexes;
use sui_types::storage::RpcStateReader;
use sui_types::storage::error::Result as StorageResult;
use tokio::sync::watch;

use super::MethodGroup;
use super::MonotonicReadMetrics;
use crate::RpcError;
use crate::reader::NotReadyCause;
use crate::reader::NotServedHereCause;
use crate::reader::not_ready;
use crate::reader::not_served_here;

/// What a method group's opted-in requests can be admitted at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupHeight {
    /// Requests whose floor is at or below this checkpoint are admitted.
    Ready(u64),
    /// Requests are refused with `UNAVAILABLE` / `NOT_READY` until the state clears.
    NotReady(NotReadyCause),
    /// Requests are refused with `UNIMPLEMENTED` / `NOT_SERVED_HERE`.
    NotServedHere(NotServedHereCause),
}

impl GroupHeight {
    /// The refusal for a request to a group that is not [`Self::Ready`].
    pub(super) fn refusal(self, group: MethodGroup) -> Option<RpcError> {
        match self {
            Self::Ready(_) => None,
            Self::NotReady(cause) => Some(not_ready(
                cause,
                format!(
                    "this replica cannot serve {} requests that carry {} yet ({}); retry, \
                     preferably on another replica",
                    group.as_str(),
                    super::X_SUI_MIN_CHECKPOINT,
                    cause.as_str(),
                ),
            )),
            Self::NotServedHere(cause) => Some(not_served_here(
                cause,
                format!(
                    "this server does not serve {} requests that carry {} ({})",
                    group.as_str(),
                    super::X_SUI_MIN_CHECKPOINT,
                    cause.as_str(),
                ),
            )),
        }
    }
}

/// One published value: each waiting group's height. [`MethodGroup::Execution`] never waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupHeights {
    pub tip: GroupHeight,
    pub history: GroupHeight,
    pub live: GroupHeight,
    pub streams: GroupHeight,
    pub simulation: GroupHeight,
    pub non_ledger: GroupHeight,
}

/// Creates the two sides of the heights opted-in requests wait for: one `watch` channel per
/// group, so a waiter wakes only when its own group's height changes. Every group is
/// [`NotReadyCause::Starting`] until the first publish. `has_rpc_indexes` says whether methods
/// that need the rpc indexes can be served; without them, their opted-in requests are refused
/// with `NOT_SERVED_HERE` (`no_rpc_indexes`).
pub fn published_heights(has_rpc_indexes: bool) -> (HeightPublisher, PublishedHeights) {
    let starting = || watch::channel(GroupHeight::NotReady(NotReadyCause::Starting));
    let (tip, tip_rx) = starting();
    let (history, history_rx) = starting();
    let (live, live_rx) = starting();
    let (streams, streams_rx) = starting();
    let (simulation, simulation_rx) = starting();
    let (non_ledger, non_ledger_rx) = starting();
    (
        HeightPublisher {
            tip,
            history,
            live,
            streams,
            simulation,
            non_ledger,
        },
        PublishedHeights {
            has_rpc_indexes,
            tip: tip_rx,
            history: history_rx,
            live: live_rx,
            streams: streams_rx,
            simulation: simulation_rx,
            non_ledger: non_ledger_rx,
        },
    )
}

/// The write side of [`published_heights`].
pub struct HeightPublisher {
    tip: watch::Sender<GroupHeight>,
    history: watch::Sender<GroupHeight>,
    live: watch::Sender<GroupHeight>,
    streams: watch::Sender<GroupHeight>,
    simulation: watch::Sender<GroupHeight>,
    non_ledger: watch::Sender<GroupHeight>,
}

impl HeightPublisher {
    /// Publishes `heights`, waking only the waiters of groups whose height changed.
    pub fn publish(&self, heights: GroupHeights) {
        for (sender, height) in [
            (&self.tip, heights.tip),
            (&self.history, heights.history),
            (&self.live, heights.live),
            (&self.streams, heights.streams),
            (&self.simulation, heights.simulation),
            (&self.non_ledger, heights.non_ledger),
        ] {
            sender.send_if_modified(|current| {
                let modified = *current != height;
                *current = height;
                modified
            });
        }
    }

    /// Resolves once every [`PublishedHeights`] is dropped, when nothing reads the heights
    /// anymore. Every `PublishedHeights` holds a receiver of each group, so one group's channel
    /// closes exactly when they are all gone.
    pub async fn closed(&self) {
        self.tip.closed().await
    }
}

/// The read side of [`published_heights`], held by the wait layer.
#[derive(Clone)]
pub struct PublishedHeights {
    has_rpc_indexes: bool,
    tip: watch::Receiver<GroupHeight>,
    history: watch::Receiver<GroupHeight>,
    live: watch::Receiver<GroupHeight>,
    streams: watch::Receiver<GroupHeight>,
    simulation: watch::Receiver<GroupHeight>,
    non_ledger: watch::Receiver<GroupHeight>,
}

impl PublishedHeights {
    pub fn has_rpc_indexes(&self) -> bool {
        self.has_rpc_indexes
    }

    /// A receiver of `group`'s height, `None` for [`MethodGroup::Execution`], which never waits.
    pub fn subscribe(&self, group: MethodGroup) -> Option<watch::Receiver<GroupHeight>> {
        let receiver = match group {
            MethodGroup::Tip => &self.tip,
            MethodGroup::History => &self.history,
            MethodGroup::Live => &self.live,
            MethodGroup::Streams => &self.streams,
            MethodGroup::Simulation => &self.simulation,
            MethodGroup::NonLedger => &self.non_ledger,
            MethodGroup::Execution => return None,
        };
        Some(receiver.clone())
    }
}

/// The newest snapshot of the live-object indexes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewestSnapshot {
    /// The snapshot window is 0, so the node takes none.
    Disabled,
    /// The window is on but holds no snapshot yet.
    Empty,
    At(u64),
}

/// The fullnode's heights as read from its stores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FullnodeSources {
    /// A: the highest executed checkpoint.
    executed: u64,
    /// `None` on a node without the rpc indexes.
    indexes: Option<IndexSources>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IndexSources {
    /// B: the highest checkpoint every live-object index has committed.
    live_indexed: Option<u64>,
    /// C: the highest checkpoint every rpc index, live and history, has committed.
    indexed: Option<u64>,
    /// A restore left the history indexes backfilling below the restore checkpoint.
    restore_backfill_pending: bool,
    newest_snapshot: NewestSnapshot,
}

impl FullnodeSources {
    /// Reads the indexes before the executed checkpoint. The rpc indexes are fed from the
    /// executor before it writes its executed watermark, so C and B can briefly lead A; every
    /// height read here only grows, so reading A last gives it the best chance to have caught up.
    fn read(reader: &dyn RpcStateReader) -> StorageResult<Self> {
        let indexes = reader
            .indexes()
            .map(|indexes| -> StorageResult<_> {
                let restore_backfill_pending = indexes.is_history_backfill_pending()?;
                let indexed = indexes.get_highest_indexed_checkpoint_seq_number()?;
                let live_indexed = indexes.get_highest_live_indexed_checkpoint_seq_number()?;
                let newest_snapshot = match reader.indexes_at_checkpoint(None) {
                    CheckpointIndexes::Disabled => NewestSnapshot::Disabled,
                    CheckpointIndexes::Available { checkpoint, .. } => {
                        NewestSnapshot::At(checkpoint)
                    }
                    CheckpointIndexes::Empty | CheckpointIndexes::Unavailable { .. } => {
                        NewestSnapshot::Empty
                    }
                };
                Ok(IndexSources {
                    live_indexed,
                    indexed,
                    restore_backfill_pending,
                    newest_snapshot,
                })
            })
            .transpose()?;
        let executed = reader.get_highest_executed_checkpoint_seq_number()?;
        Ok(Self { executed, indexes })
    }

    /// Each group's height, never above A: until the executor writes A, reads of the latest
    /// checkpoint still answer from below it. History is catching up when a restore backfill is
    /// pending, or C trails min(A, B) by more than `max_lag`: Tip then falls back to min(A, B)
    /// and History refuses.
    fn group_heights(&self, max_lag: u64) -> GroupHeights {
        use GroupHeight::*;

        let executed = self.executed;
        let Some(indexes) = self.indexes else {
            return GroupHeights {
                tip: Ready(executed),
                history: Ready(executed),
                live: NotServedHere(NotServedHereCause::NoRpcIndexes),
                streams: Ready(executed),
                simulation: Ready(executed),
                non_ledger: Ready(executed),
            };
        };

        let index_empty = NotReady(NotReadyCause::IndexEmpty);
        let up_to_executed = |checkpoint: u64| checkpoint.min(executed);
        let indexed = indexes.indexed.map(up_to_executed);
        let live_tip = indexes.live_indexed.map(up_to_executed);
        let history_catching_up = indexes.restore_backfill_pending
            || match (indexed, live_tip) {
                (Some(indexed), Some(live_tip)) => indexed.saturating_add(max_lag) < live_tip,
                _ => true,
            };

        let tip = match (indexed, live_tip) {
            (Some(indexed), _) if !history_catching_up => Ready(indexed),
            (_, Some(live_tip)) => Ready(live_tip),
            (_, None) => index_empty,
        };
        let history = match indexed {
            _ if indexes.restore_backfill_pending => NotReady(NotReadyCause::RestoreBackfill),
            None => index_empty,
            Some(_) if history_catching_up => NotReady(NotReadyCause::HistoryCatchingUp),
            Some(indexed) => Ready(indexed),
        };
        // With the snapshot window off, live reads read current state, which is at or above B.
        let live = match indexes.newest_snapshot {
            NewestSnapshot::Disabled => live_tip.map_or(index_empty, Ready),
            NewestSnapshot::Empty => index_empty,
            NewestSnapshot::At(checkpoint) => Ready(up_to_executed(checkpoint)),
        };

        // Streams start from the live indexes, and simulation selects gas from the owned-object
        // index.
        let live_tip_height = live_tip.map_or(index_empty, Ready);
        GroupHeights {
            tip,
            history,
            live,
            streams: live_tip_height,
            simulation: live_tip_height,
            non_ledger: Ready(executed),
        }
    }
}

/// What wakes the fullnode's heights task. Each height changes only after one of them does, so
/// the task never polls. Every wake re-reads every source, so either covers what the other misses.
#[derive(Clone)]
pub struct HeightChanges {
    /// The highest executed checkpoint (A), changed after its watermark is written.
    pub executed_checkpoint: watch::Receiver<u64>,
    /// The checkpoint every rpc-store pipeline in the snapshot cohort has committed, changed
    /// after the snapshot at it is taken (B, C and the newest snapshot). `None` on a node without
    /// the rpc indexes. Commits below the cohort's frontier (history pipelines catching up, or a
    /// required live pipeline catching up after a restart) do not change it. What they move (C
    /// or B while they catch up, and whether a restore backfill is pending) is picked up on the
    /// next change of either source, at most a checkpoint later while the chain advances.
    pub index_progress: Option<watch::Receiver<Option<u64>>>,
}

/// Spawns the task that refreshes `publisher` from `reader` once at start and then on every
/// change `changes` reports, until every [`PublishedHeights`] is dropped. A failed read keeps the
/// last published value: answers stay correct as of the old heights, and requests above them are
/// refused once their wait times out.
pub(crate) fn spawn_fullnode_heights_task(
    reader: Arc<dyn RpcStateReader>,
    publisher: HeightPublisher,
    changes: HeightChanges,
    max_lag: u64,
    metrics: Option<Arc<MonotonicReadMetrics>>,
) {
    let HeightChanges {
        executed_checkpoint,
        index_progress,
    } = changes;
    let mut executed_checkpoint = Some(executed_checkpoint);
    let mut index_progress = index_progress;
    tokio::spawn(async move {
        let mut last_read_failed = false;
        loop {
            match FullnodeSources::read(reader.as_ref()) {
                Ok(sources) => {
                    publisher.publish(sources.group_heights(max_lag));
                    if let Some(metrics) = &metrics {
                        metrics.observe_refresh();
                    }
                    last_read_failed = false;
                }
                // Only the first failure in a row is worth a warning; the refresh metric shows
                // how long it lasts.
                Err(e) if !last_read_failed => {
                    tracing::warn!("failed to refresh monotonic-read heights: {e}");
                    last_read_failed = true;
                }
                Err(e) => tracing::debug!("failed to refresh monotonic-read heights: {e}"),
            }

            tokio::select! {
                _ = publisher.closed() => return,
                () = changed(&mut executed_checkpoint) => {}
                () = changed(&mut index_progress) => {}
            }
        }
    });
}

/// Waits for `source` to change. A `watch` keeps only its latest value, so changes made while the
/// task was refreshing wake it once. Never resolves without a source, or once its sender is gone.
async fn changed<T>(source: &mut Option<watch::Receiver<T>>) {
    let Some(receiver) = source else {
        return std::future::pending().await;
    };
    if receiver.changed().await.is_err() {
        *source = None;
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::GroupHeight::*;
    use super::*;

    fn indexed(
        executed: u64,
        live_indexed: Option<u64>,
        indexed: Option<u64>,
        newest_snapshot: NewestSnapshot,
    ) -> FullnodeSources {
        FullnodeSources {
            executed,
            indexes: Some(IndexSources {
                live_indexed,
                indexed,
                restore_backfill_pending: false,
                newest_snapshot,
            }),
        }
    }

    #[test]
    fn caught_up_node_waits_on_the_indexed_height() {
        let heights = indexed(12, Some(11), Some(10), NewestSnapshot::At(9)).group_heights(1);
        assert_eq!(
            heights,
            GroupHeights {
                tip: Ready(10),
                history: Ready(10),
                live: Ready(9),
                streams: Ready(11),
                // Gas selection reads the owned-object index, so simulation waits for it.
                simulation: Ready(11),
                non_ledger: Ready(12),
            }
        );
    }

    /// The executor feeds the rpc indexes before it writes its executed watermark, so they can
    /// lead A. A request admitted above A would be answered from below its floor by reads of the
    /// latest checkpoint, which stop at A.
    #[test]
    fn indexes_ahead_of_the_executed_checkpoint_wait_for_it() {
        let heights = indexed(9, Some(10), Some(10), NewestSnapshot::At(10)).group_heights(1);
        assert_eq!(
            heights,
            GroupHeights {
                tip: Ready(9),
                history: Ready(9),
                live: Ready(9),
                streams: Ready(9),
                simulation: Ready(9),
                non_ledger: Ready(9),
            }
        );
        let heights = indexed(9, Some(10), Some(10), NewestSnapshot::Disabled).group_heights(1);
        assert_eq!(heights.live, Ready(9));
    }

    #[test]
    fn history_catching_up_moves_tip_to_the_live_tip_and_refuses_history() {
        let heights = indexed(30, Some(20), Some(5), NewestSnapshot::At(20)).group_heights(1);
        assert_eq!(heights.tip, Ready(20));
        assert_eq!(heights.history, NotReady(NotReadyCause::HistoryCatchingUp));

        // A history pipeline with no watermark yet, as after a restore before its seed.
        let heights = indexed(30, Some(20), None, NewestSnapshot::At(20)).group_heights(1);
        assert_eq!(heights.tip, Ready(20));
        assert_eq!(heights.history, NotReady(NotReadyCause::IndexEmpty));
    }

    #[test]
    fn restore_backfill_refuses_history() {
        let mut sources = indexed(30, Some(30), Some(30), NewestSnapshot::At(30));
        sources.indexes.as_mut().unwrap().restore_backfill_pending = true;
        let heights = sources.group_heights(1);
        assert_eq!(heights.tip, Ready(30));
        assert_eq!(heights.history, NotReady(NotReadyCause::RestoreBackfill));
    }

    #[test]
    fn live_waits_on_the_live_index_without_a_snapshot_window() {
        let heights = indexed(12, Some(11), Some(10), NewestSnapshot::Disabled).group_heights(1);
        assert_eq!(heights.live, Ready(11));

        let heights = indexed(12, Some(11), Some(10), NewestSnapshot::Empty).group_heights(1);
        assert_eq!(heights.live, NotReady(NotReadyCause::IndexEmpty));
    }

    #[test]
    fn empty_live_index_is_not_ready() {
        let heights = indexed(3, None, None, NewestSnapshot::Disabled).group_heights(1);
        let index_empty = NotReady(NotReadyCause::IndexEmpty);
        assert_eq!(
            heights,
            GroupHeights {
                tip: index_empty,
                history: index_empty,
                live: index_empty,
                streams: index_empty,
                simulation: index_empty,
                non_ledger: Ready(3),
            }
        );
    }

    #[test]
    fn node_without_indexes_waits_on_the_executed_height() {
        let heights = FullnodeSources {
            executed: 7,
            indexes: None,
        }
        .group_heights(1);
        assert_eq!(
            heights,
            GroupHeights {
                tip: Ready(7),
                history: Ready(7),
                live: NotServedHere(NotServedHereCause::NoRpcIndexes),
                streams: Ready(7),
                simulation: Ready(7),
                non_ledger: Ready(7),
            }
        );
    }
}
