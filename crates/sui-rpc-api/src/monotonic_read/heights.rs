// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Each method group's height, and the task that refreshes them on the fullnode.

use std::sync::Arc;

use mysten_common::ZipDebugEqIteratorExt;
use sui_types::storage::CheckpointIndexes;
use sui_types::storage::RpcStateReader;
use sui_types::storage::error::Kind as StorageErrorKind;
use sui_types::storage::error::Result as StorageResult;
use tokio::sync::watch;

use super::MethodGroup;
use super::MonotonicReadMetrics;
use crate::reader::NotReadyCause;

/// What a method group's opted-in requests can be admitted at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupHeight {
    /// Requests whose floor is at or below this checkpoint are admitted.
    Ready(u64),
    /// Requests are refused with `UNAVAILABLE` / `NOT_READY` until the state clears.
    NotReady(NotReadyCause),
}

/// The receivers of every method group's height. Each group has its own `watch` channel, so a
/// change wakes only the requests waiting on that group. A group is [`NotReadyCause::Starting`]
/// until its first publish.
#[derive(Clone)]
pub struct GroupHeights {
    pub tip: watch::Receiver<GroupHeight>,
    pub history: watch::Receiver<GroupHeight>,
    pub live: watch::Receiver<GroupHeight>,
    /// The highest checkpoint the subscription service has delivered, since a new subscription
    /// starts after it.
    pub streams: watch::Receiver<GroupHeight>,
    pub simulation: watch::Receiver<GroupHeight>,
    /// The highest executed checkpoint (A) on the fullnode.
    pub non_ledger: watch::Receiver<GroupHeight>,
}

impl GroupHeights {
    /// The receiver of `group`'s height.
    pub fn get(&self, group: MethodGroup) -> &watch::Receiver<GroupHeight> {
        match group {
            MethodGroup::Tip => &self.tip,
            MethodGroup::History => &self.history,
            MethodGroup::Live => &self.live,
            MethodGroup::Streams => &self.streams,
            MethodGroup::Simulation => &self.simulation,
            MethodGroup::NonLedger => &self.non_ledger,
        }
    }
}

/// Heights whose every group reads `publisher`.
#[cfg(test)]
impl From<&watch::Sender<GroupHeight>> for GroupHeights {
    fn from(publisher: &watch::Sender<GroupHeight>) -> Self {
        Self {
            tip: publisher.subscribe(),
            history: publisher.subscribe(),
            live: publisher.subscribe(),
            streams: publisher.subscribe(),
            simulation: publisher.subscribe(),
            non_ledger: publisher.subscribe(),
        }
    }
}

/// The heights the fullnode's heights task computes from the node's stores: every group's but
/// Streams', which the subscription service publishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StoreHeights {
    tip: GroupHeight,
    history: GroupHeight,
    live: GroupHeight,
    simulation: GroupHeight,
    non_ledger: GroupHeight,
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
    /// W: the execution watermark, read last, `None` when no checkpoint bounds live state. Not a
    /// height any group waits on; the refresh records how far it leads the History height.
    execution_watermark: Option<u64>,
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
    /// height read here only grows, so reading A after them gives it the best chance to have
    /// caught up. W is read after A.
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
        let execution_watermark = reader.get_execution_watermark()?;
        Ok(Self {
            executed,
            execution_watermark,
            indexes,
        })
    }

    /// Each group's height, never above A: until the executor writes A, reads of the latest
    /// checkpoint still answer from below it.
    fn group_heights(&self) -> StoreHeights {
        use GroupHeight::*;

        let executed = self.executed;
        // Without the rpc indexes, the wait layer refuses every method that needs them (all of
        // Live included) before it reads a height, and everything else waits on A.
        let Some(indexes) = self.indexes else {
            let executed = Ready(executed);
            return StoreHeights {
                tip: executed,
                history: executed,
                live: executed,
                simulation: executed,
                non_ledger: executed,
            };
        };

        let index_empty = NotReady(NotReadyCause::IndexEmpty);
        let up_to_executed = |checkpoint: u64| checkpoint.min(executed);
        // Reads of the latest checkpoint answer at min(A, B), and simulation selects gas from the
        // owned-object index.
        let live_tip = indexes.live_indexed.map_or(index_empty, |live_indexed| {
            Ready(up_to_executed(live_indexed))
        });
        // History waits on C however far C trails, so a floor at or below C is served. Only a
        // restore backfill refuses: rows below the restore checkpoint are still missing.
        let history = match indexes.indexed {
            _ if indexes.restore_backfill_pending => NotReady(NotReadyCause::RestoreBackfill),
            None => index_empty,
            Some(indexed) => Ready(up_to_executed(indexed)),
        };
        // With the snapshot window off, live reads read current state, which is at or above B.
        let live = match indexes.newest_snapshot {
            NewestSnapshot::Disabled => live_tip,
            NewestSnapshot::Empty => index_empty,
            NewestSnapshot::At(checkpoint) => Ready(up_to_executed(checkpoint)),
        };

        StoreHeights {
            tip: live_tip,
            history,
            live,
            simulation: live_tip,
            non_ledger: Ready(executed),
        }
    }
}

/// The wait layer's view of a fullnode's stores.
pub(crate) struct FullnodeStore(pub Arc<dyn RpcStateReader>);

impl super::layer::MonotonicReadStore for FullnodeStore {
    fn execution_watermark(&self) -> Result<Option<u64>, String> {
        self.0.get_execution_watermark().map_err(|e| e.to_string())
    }

    fn checkpoint_summary(&self, checkpoint: u64) -> Option<super::layer::StampSummary> {
        self.0
            .get_checkpoint_by_sequence_number(checkpoint)
            .map(|summary| super::layer::StampSummary {
                epoch: summary.epoch(),
                timestamp_ms: summary.timestamp_ms,
                ends_epoch: summary.end_of_epoch_data.is_some(),
            })
    }

    fn group_height_now(&self, group: MethodGroup) -> Option<GroupHeight> {
        let select: fn(&StoreHeights) -> GroupHeight = match group {
            MethodGroup::Tip => |heights| heights.tip,
            MethodGroup::History => |heights| heights.history,
            MethodGroup::Live => |heights| heights.live,
            MethodGroup::Simulation => |heights| heights.simulation,
            MethodGroup::NonLedger => |heights| heights.non_ledger,
            MethodGroup::Streams => return None,
        };
        let heights = FullnodeSources::read(self.0.as_ref()).ok()?.group_heights();
        Some(select(&heights))
    }
}

/// What wakes the fullnode's heights task. Each height changes only after one of them does, so
/// the task never polls. Every refresh re-reads every source, so each covers what the others
/// miss.
#[derive(Clone)]
pub struct HeightChanges {
    /// The highest executed checkpoint (A), changed after its watermark is written.
    pub executed_checkpoint: watch::Receiver<u64>,
    /// The checkpoint every rpc-store pipeline in the snapshot cohort has committed, changed
    /// after the snapshot at it is taken (C and the newest snapshot). `None` on a node without
    /// the rpc indexes. Commits below the cohort's frontier (history pipelines catching up) do
    /// not change it. What they move (C while they catch up, and whether a restore backfill is
    /// pending) is picked up on the next change of another source, at most a checkpoint later
    /// while the chain advances.
    pub index_progress: Option<watch::Receiver<Option<u64>>>,
    /// One receiver per live-object pipeline, changed after each of its commits; empty on a node
    /// without the rpc indexes. The task refreshes when the lowest of them, B, changes. B can
    /// reach a checkpoint before the rest of the snapshot cohort commits it. Tip and Simulation
    /// wait on min(A, B), and Live waits on B when the snapshot window is off, so without this
    /// they would trail what reads of the latest checkpoint already answer at until the cohort
    /// finishes the checkpoint. A live commit that leaves B unchanged refreshes nothing. A
    /// receiver is `None` until its pipeline commits after the node starts, so until every
    /// pipeline has, every live commit refreshes.
    pub live_index_commits: Vec<watch::Receiver<Option<u64>>>,
}

/// Spawns the task that refreshes every group's height but Streams' from `reader` once at start
/// and then on every change `changes` reports. Returns the receivers of every group's height, with
/// `streams` as the Streams group's. The task stops once every receiver of the heights it
/// publishes is dropped. A failed read keeps the last published heights: answers stay correct as
/// of the old heights, and requests above them are refused once their wait times out.
pub(crate) fn spawn_fullnode_heights_task(
    reader: Arc<dyn RpcStateReader>,
    changes: HeightChanges,
    streams: watch::Receiver<GroupHeight>,
    metrics: Option<Arc<MonotonicReadMetrics>>,
) -> GroupHeights {
    spawn_heights_task(
        move || FullnodeSources::read(reader.as_ref()),
        changes,
        streams,
        metrics,
    )
}

/// [`spawn_fullnode_heights_task`], reading the stores with `read_sources`.
fn spawn_heights_task(
    read_sources: impl Fn() -> StorageResult<FullnodeSources> + Send + 'static,
    changes: HeightChanges,
    streams: watch::Receiver<GroupHeight>,
    metrics: Option<Arc<MonotonicReadMetrics>>,
) -> GroupHeights {
    // History before Tip: a request the Tip send wakes reads the History height when it is
    // admitted (`AdmittedFloor`), so it sees History from the same refresh.
    let publishers: [watch::Sender<GroupHeight>; 5] =
        std::array::from_fn(|_| watch::Sender::new(GroupHeight::NotReady(NotReadyCause::Starting)));
    let [history, tip, live, simulation, non_ledger] =
        publishers.each_ref().map(|publisher| publisher.subscribe());
    let heights = GroupHeights {
        tip,
        history,
        live,
        streams,
        simulation,
        non_ledger,
    };
    let HeightChanges {
        executed_checkpoint,
        index_progress,
        mut live_index_commits,
    } = changes;
    let mut executed_checkpoint = Some(executed_checkpoint);
    let mut index_progress = index_progress;
    let mut live_committed = lowest_committed(&live_index_commits);
    tokio::spawn(async move {
        let mut refreshed_once = false;
        let mut last_read_failed = false;
        loop {
            match read_sources() {
                Ok(sources) => {
                    let StoreHeights {
                        tip,
                        history,
                        live,
                        simulation,
                        non_ledger,
                    } = sources.group_heights();
                    let refreshed = [history, tip, live, simulation, non_ledger];
                    for (publisher, refreshed) in publishers.iter().zip_debug_eq(refreshed) {
                        publisher.send_if_modified(|height| {
                            let modified = *height != refreshed;
                            *height = refreshed;
                            modified
                        });
                    }
                    if let Some(metrics) = &metrics {
                        metrics.observe_refresh();
                        if let GroupHeight::Ready(history) = history
                            && let Some(execution_watermark) = sources.execution_watermark
                        {
                            metrics.observe_execution_watermark_history_gap(
                                execution_watermark.saturating_sub(history),
                            );
                        }
                    }
                    refreshed_once = true;
                    last_read_failed = false;
                }
                // Until the first checkpoint executes, the executed checkpoint is missing and every
                // group stays not ready (`starting`), which is expected on a new network. A missing
                // entry after the first refresh is a real failure.
                Err(e) if !refreshed_once && e.kind() == StorageErrorKind::Missing => {
                    tracing::debug!("monotonic-read heights wait for the first checkpoint: {e}");
                }
                // Only the first failure in a row is worth a warning; the refresh metric shows
                // how long it lasts.
                Err(e) if !last_read_failed => {
                    tracing::warn!("failed to refresh monotonic-read heights: {e}");
                    last_read_failed = true;
                }
                Err(e) => tracing::debug!("failed to refresh monotonic-read heights: {e}"),
            }

            // Wait for a source to change. Once every live pipeline has committed since the node
            // started, a live commit that leaves B where it was changes no height, so it does not
            // refresh.
            loop {
                tokio::select! {
                    () = async {
                        for publisher in &publishers {
                            publisher.closed().await;
                        }
                    } => return,
                    () = changed(&mut executed_checkpoint) => break,
                    () = changed(&mut index_progress) => break,
                    () = any_changed(&mut live_index_commits) => {
                        let now = lowest_committed(&live_index_commits);
                        if now.is_none() || now != live_committed {
                            live_committed = now;
                            break;
                        }
                    }
                }
            }
        }
    });
    heights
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

/// Waits for any of `sources` to change. Never resolves without sources, or once one's sender is
/// gone.
async fn any_changed<T>(sources: &mut Vec<watch::Receiver<T>>) {
    if sources.is_empty() {
        return std::future::pending().await;
    }
    let (changed, ..) =
        futures::future::select_all(sources.iter_mut().map(|source| Box::pin(source.changed())))
            .await;
    if changed.is_err() {
        sources.clear();
        std::future::pending::<()>().await;
    }
}

/// The lowest checkpoint `sources` report committed, `None` until each has committed one.
fn lowest_committed(sources: &[watch::Receiver<Option<u64>>]) -> Option<u64> {
    sources
        .iter()
        .map(|source| *source.borrow())
        .min()
        .flatten()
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
            execution_watermark: Some(executed),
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
        let heights = indexed(12, Some(11), Some(10), NewestSnapshot::At(9)).group_heights();
        assert_eq!(
            heights,
            StoreHeights {
                tip: Ready(11),
                history: Ready(10),
                live: Ready(9),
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
        let heights = indexed(9, Some(10), Some(10), NewestSnapshot::At(10)).group_heights();
        assert_eq!(
            heights,
            StoreHeights {
                tip: Ready(9),
                history: Ready(9),
                live: Ready(9),
                simulation: Ready(9),
                non_ledger: Ready(9),
            }
        );
        let heights = indexed(9, Some(10), Some(10), NewestSnapshot::Disabled).group_heights();
        assert_eq!(heights.live, Ready(9));
    }

    #[test]
    fn history_waits_on_its_indexes_however_far_they_trail() {
        let heights = indexed(30, Some(20), Some(5), NewestSnapshot::At(20)).group_heights();
        assert_eq!(heights.tip, Ready(20));
        assert_eq!(heights.history, Ready(5));

        // A history pipeline with no watermark yet, as after a restore before its seed.
        let heights = indexed(30, Some(20), None, NewestSnapshot::At(20)).group_heights();
        assert_eq!(heights.tip, Ready(20));
        assert_eq!(heights.history, NotReady(NotReadyCause::IndexEmpty));
    }

    #[test]
    fn restore_backfill_refuses_history() {
        let mut sources = indexed(30, Some(30), Some(30), NewestSnapshot::At(30));
        sources.indexes.as_mut().unwrap().restore_backfill_pending = true;
        let heights = sources.group_heights();
        assert_eq!(heights.tip, Ready(30));
        assert_eq!(heights.history, NotReady(NotReadyCause::RestoreBackfill));
    }

    #[test]
    fn live_waits_on_the_live_index_without_a_snapshot_window() {
        let heights = indexed(12, Some(11), Some(10), NewestSnapshot::Disabled).group_heights();
        assert_eq!(heights.live, Ready(11));

        let heights = indexed(12, Some(11), Some(10), NewestSnapshot::Empty).group_heights();
        assert_eq!(heights.live, NotReady(NotReadyCause::IndexEmpty));
    }

    #[test]
    fn empty_live_index_is_not_ready() {
        let heights = indexed(3, None, None, NewestSnapshot::Disabled).group_heights();
        let index_empty = NotReady(NotReadyCause::IndexEmpty);
        assert_eq!(
            heights,
            StoreHeights {
                tip: index_empty,
                history: index_empty,
                live: index_empty,
                simulation: index_empty,
                non_ledger: Ready(3),
            }
        );
    }

    #[test]
    fn node_without_indexes_waits_on_the_executed_height() {
        let heights = FullnodeSources {
            executed: 7,
            execution_watermark: Some(7),
            indexes: None,
        }
        .group_heights();
        assert_eq!(
            heights,
            StoreHeights {
                tip: Ready(7),
                history: Ready(7),
                live: Ready(7),
                simulation: Ready(7),
                non_ledger: Ready(7),
            }
        );
    }

    /// The sources a heights task under test reads, and the signals that wake it.
    struct TaskUnderTest {
        sources: Arc<std::sync::Mutex<FullnodeSources>>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
        executed: watch::Sender<u64>,
        index_progress: watch::Sender<Option<u64>>,
        live_commits: Vec<watch::Sender<Option<u64>>>,
        heights: GroupHeights,
        _streams: watch::Sender<GroupHeight>,
    }

    impl TaskUnderTest {
        /// A node at A = 10 whose live indexes and every other rpc index have committed 9.
        fn spawn() -> Self {
            Self::spawn_with_live_commits([Some(9); 3])
        }

        /// [`Self::spawn`], with each live pipeline's commit signal at `live_commits`.
        fn spawn_with_live_commits(live_commits: [Option<u64>; 3]) -> Self {
            let sources = Arc::new(std::sync::Mutex::new(indexed(
                10,
                Some(9),
                Some(9),
                NewestSnapshot::Disabled,
            )));
            let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let executed = watch::Sender::new(10);
            let index_progress = watch::Sender::new(Some(9));
            let live_commits: Vec<_> = live_commits.into_iter().map(watch::Sender::new).collect();
            let streams = watch::Sender::new(Ready(0));
            let heights = spawn_heights_task(
                {
                    let sources = sources.clone();
                    let reads = reads.clone();
                    move || {
                        reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(*sources.lock().unwrap())
                    }
                },
                HeightChanges {
                    executed_checkpoint: executed.subscribe(),
                    index_progress: Some(index_progress.subscribe()),
                    live_index_commits: live_commits.iter().map(watch::Sender::subscribe).collect(),
                },
                streams.subscribe(),
                None,
            );
            Self {
                sources,
                reads,
                executed,
                index_progress,
                live_commits,
                heights,
                _streams: streams,
            }
        }

        /// Every live pipeline commits `checkpoint`; the rest of the snapshot cohort does not.
        fn live_indexes_commit(&self, checkpoint: u64) {
            self.sources
                .lock()
                .unwrap()
                .indexes
                .as_mut()
                .unwrap()
                .live_indexed = Some(checkpoint);
            for commits in &self.live_commits {
                commits.send_replace(Some(checkpoint));
            }
        }
    }

    /// Waits until `height` is `expected`, failing after a second of (paused) time.
    async fn published(height: &watch::Receiver<GroupHeight>, expected: GroupHeight) {
        let mut height = height.clone();
        let reached = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            height.wait_for(|height| *height == expected),
        )
        .await
        .is_ok();
        assert!(reached, "expected {expected:?}, got {:?}", *height.borrow());
    }

    /// The executor feeds the rpc indexes before it writes A, but the live indexes can commit a
    /// checkpoint after A's watermark is written, and before the snapshot cohort's history
    /// pipelines commit it. Reads of the latest checkpoint then already answer at min(A, B), and
    /// so does `x-sui-checkpoint-height` on responses to requests without the floor header, so
    /// Tip must follow the live commit rather than wait for the cohort.
    #[tokio::test(start_paused = true)]
    async fn tip_follows_a_live_index_commit_that_lands_after_the_executed_checkpoint() {
        let task = TaskUnderTest::spawn();
        published(&task.heights.tip, Ready(9)).await;

        task.live_indexes_commit(10);
        published(&task.heights.tip, Ready(10)).await;
        published(&task.heights.simulation, Ready(10)).await;
        // History waits for the cohort.
        assert_eq!(*task.heights.history.borrow(), Ready(9));

        task.sources
            .lock()
            .unwrap()
            .indexes
            .as_mut()
            .unwrap()
            .indexed = Some(10);
        task.index_progress.send_replace(Some(10));
        published(&task.heights.history, Ready(10)).await;

        // A, then the live indexes, as the executor feeds them.
        task.sources.lock().unwrap().executed = 11;
        task.executed.send_replace(11);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(*task.heights.tip.borrow(), Ready(10));
        task.live_indexes_commit(11);
        published(&task.heights.tip, Ready(11)).await;
    }

    /// Each live pipeline commits every checkpoint, but B moves only once all of them have, so
    /// the commits before the last refresh nothing.
    #[tokio::test(start_paused = true)]
    async fn live_commits_that_leave_the_live_height_refresh_nothing() {
        let task = TaskUnderTest::spawn();
        published(&task.heights.tip, Ready(9)).await;
        let reads = || task.reads.load(std::sync::atomic::Ordering::SeqCst);
        let reads_before = reads();

        for commits in &task.live_commits[..2] {
            commits.send_replace(Some(10));
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(reads(), reads_before);

        task.live_indexes_commit(10);
        published(&task.heights.tip, Ready(10)).await;
        assert_eq!(reads(), reads_before + 1);
    }

    /// After a restart, a live pipeline's commit signal is `None` until it commits again, so B
    /// cannot be computed from the signals. Until every pipeline has committed, each live commit
    /// refreshes, so Tip follows a lagging pipeline as it catches up.
    #[tokio::test(start_paused = true)]
    async fn live_commits_refresh_until_every_live_pipeline_has_committed() {
        let task = TaskUnderTest::spawn_with_live_commits([None, Some(9), Some(9)]);
        published(&task.heights.tip, Ready(9)).await;

        task.sources
            .lock()
            .unwrap()
            .indexes
            .as_mut()
            .unwrap()
            .live_indexed = Some(10);
        for commits in &task.live_commits[1..] {
            commits.send_replace(Some(10));
        }
        published(&task.heights.tip, Ready(10)).await;
    }
}
