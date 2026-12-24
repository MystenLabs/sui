// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::{
    Arc, Weak,
    atomic::{AtomicU64, Ordering},
};

use consensus_config::Stake;
use consensus_types::block::Round;
use mysten_metrics::monitored_mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use parking_lot::Mutex;
use tokio::{
    sync::{SetOnce, watch},
    task::JoinHandle,
};
use tracing::{debug, info};

use crate::{
    CommitIndex, CommittedSubDag,
    block::VerifiedBlock,
    commit::load_commit_blocks_from_store,
    context::Context,
    error::{ConsensusError, ConsensusResult},
    storage::Store,
    task::spawn_blocking_join_error,
};

/// Creates the queue of finalized commits between consensus and the commit consumer.
pub fn commit_channel(name: &str) -> (CommitSender, CommitReceiver) {
    let (sender, receiver) = unbounded_channel(name);
    (
        CommitSender {
            sender,
            queued_bytes: Arc::new(AtomicU64::new(0)),
        },
        CommitReceiver {
            receiver,
            loading: None,
            stopped: false,
        },
    )
}

enum QueuedCommit {
    InMemory {
        commit: CommittedSubDag,
        _queued_bytes: QueuedBytes,
    },
    Stored(StoredCommit),
}

/// A queued commit whose blocks are only in the store.
struct StoredCommit {
    /// This commit has an empty list of blocks. `CommitReceiver::recv()` fills it from the store.
    commit: CommittedSubDag,
    /// This reference is weak so that queued commits do not keep the store open after consensus
    /// stops.
    store: Weak<dyn Store>,
}

/// A commit whose blocks are being read from the store.
struct LoadingCommit {
    commit: CommittedSubDag,
    read: JoinHandle<Vec<VerifiedBlock>>,
}

/// Accounts for the serialized blocks of one queued commit until it is dropped.
struct QueuedBytes {
    bytes: u64,
    total: Arc<AtomicU64>,
    context: Arc<Context>,
}

impl QueuedBytes {
    /// Takes over `bytes` that the caller has already added to `total`.
    fn reserved(bytes: u64, total: Arc<AtomicU64>, context: Arc<Context>) -> Self {
        context
            .metrics
            .node_metrics
            .commit_output_queued_bytes
            .add(bytes as i64);
        Self {
            bytes,
            total,
            context,
        }
    }
}

impl Drop for QueuedBytes {
    fn drop(&mut self) {
        // The gauge is reduced first, so that it does not exceed the limit when another commit
        // reserves the released bytes.
        self.context
            .metrics
            .node_metrics
            .commit_output_queued_bytes
            .sub(self.bytes as i64);
        self.total.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// Sends finalized commits to [`CommitReceiver`].
#[derive(Clone)]
pub struct CommitSender {
    sender: UnboundedSender<QueuedCommit>,
    queued_bytes: Arc<AtomicU64>,
}

impl CommitSender {
    /// Queues a commit for the consumer. The commit and its blocks must already be persisted in
    /// `store`, because the blocks are dropped from memory when the queue is over
    /// `max_commit_output_queue_bytes`.
    pub(crate) fn send(
        &self,
        mut commit: CommittedSubDag,
        store: &Arc<dyn Store>,
        context: &Arc<Context>,
    ) -> ConsensusResult<()> {
        let bytes = commit
            .blocks
            .iter()
            .map(|block| block.serialized().len() as u64)
            .sum::<u64>();
        let max_bytes = context.parameters.max_commit_output_queue_bytes;
        let reserved = self
            .queued_bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |queued| {
                queued
                    .checked_add(bytes)
                    .filter(|total| *total <= max_bytes)
            })
            .is_ok();
        let queued = if reserved {
            QueuedCommit::InMemory {
                commit,
                _queued_bytes: QueuedBytes::reserved(
                    bytes,
                    self.queued_bytes.clone(),
                    context.clone(),
                ),
            }
        } else {
            context
                .metrics
                .node_metrics
                .commit_output_queued_without_blocks
                .inc();
            commit.blocks = vec![];
            QueuedCommit::Stored(StoredCommit {
                commit,
                store: Arc::downgrade(store),
            })
        };
        self.sender
            .send(queued)
            .map_err(|_| ConsensusError::Shutdown)
    }

    pub(crate) async fn closed(&self) {
        self.sender.closed().await
    }
}

/// Receives finalized commits in commit order.
pub struct CommitReceiver {
    receiver: UnboundedReceiver<QueuedCommit>,
    /// The commit whose blocks are being read from the store. It stays here until the read
    /// completes, so that cancelling `recv()` neither loses the commit nor starts another read.
    loading: Option<LoadingCommit>,
    /// Set when a commit cannot be loaded because consensus has stopped. No later commit is
    /// returned after that, so that commits are never returned out of order.
    stopped: bool,
}

impl CommitReceiver {
    /// Returns the next commit, or `None` when there are no more commits to receive because
    /// consensus has stopped. Commits that were not received are replayed after restart.
    /// This method is cancel safe. It must be called within a Tokio runtime, because it reads
    /// blocks from the store on the blocking thread pool.
    pub async fn recv(&mut self) -> Option<CommittedSubDag> {
        if self.stopped {
            return None;
        }
        if self.loading.is_none() {
            let stored = match self.receiver.recv().await? {
                QueuedCommit::InMemory { commit, .. } => return Some(commit),
                QueuedCommit::Stored(stored) => stored,
            };
            let commit_ref = stored.commit.commit_ref;
            let Some(store) = stored.store.upgrade() else {
                info!("Consensus stopped before the blocks of commit {commit_ref} were read");
                self.stopped = true;
                return None;
            };
            let read = tokio::task::spawn_blocking(move || {
                let commit = store
                    .scan_commits((commit_ref.index..=commit_ref.index).into())
                    .expect("Scanning commits should not fail")
                    .pop()
                    .expect("Queued commit must be persisted");
                assert_eq!(commit.reference(), commit_ref);
                load_commit_blocks_from_store(store.as_ref(), &commit)
            });
            self.loading = Some(LoadingCommit {
                commit: stored.commit,
                read,
            });
        }

        let result = (&mut self.loading.as_mut()?.read).await;
        let LoadingCommit { mut commit, .. } = self.loading.take()?;
        match result {
            Ok(blocks) => {
                commit.blocks = blocks;
                Some(commit)
            }
            Err(error) => {
                spawn_blocking_join_error(error);
                self.stopped = true;
                None
            }
        }
    }
}

/// Arguments from commit consumer to this consensus instance.
#[derive(Clone)]
pub struct CommitConsumerArgs {
    pub(crate) replay_mode: ReplayMode,
    pub(crate) commit_sender: CommitSender,
    monitor: Arc<ConsumerMonitor>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ReplayMode {
    /// Replay from a consumer-supplied watermark without acknowledgement pacing.
    FromWatermark {
        /// Commit indices start at one. Replay starts at this index plus one;
        /// zero requests the entire epoch.
        replay_after_commit_index: CommitIndex,
        /// Consumer-supplied target for startup readiness.
        consumer_last_processed_commit_index: CommitIndex,
    },
    /// Replay the entire epoch, discovering the target from consensus storage.
    /// Only the finalized prefix is paced by application acknowledgements;
    /// the unfinalized tail and live consensus keep their existing flow control.
    FullEpochPaced,
}

impl CommitConsumerArgs {
    /// Requests replay after `replay_after_commit_index`, using the consumer's
    /// last processed index as the recovery target. This mode does not wait for
    /// application acknowledgements during startup.
    /// Commit indices start at one; use zero to replay from the first commit.
    pub fn new(
        replay_after_commit_index: CommitIndex,
        consumer_last_processed_commit_index: CommitIndex,
    ) -> (Self, CommitReceiver) {
        Self::new_with_replay_mode(ReplayMode::FromWatermark {
            replay_after_commit_index,
            consumer_last_processed_commit_index,
        })
    }

    /// Replays the epoch from its first commit into a consumer with no durable
    /// execution watermark. Consensus owns storage and delivers historical and
    /// live commits over the returned stream.
    ///
    /// This is an integration API for external consensus consumers that rebuild
    /// application state on restart. DO NOT REMOVE this entry point solely because it
    /// has no production callers in this workspace. Changes to this contract
    /// must account for downstream consumers.
    ///
    /// Consensus discovers the startup target from its store: the last stored
    /// commit when transaction voting is disabled, or the last finalized commit
    /// when voting is enabled. It waits for application acknowledgements between
    /// recovery batches. An unfinalized tail goes through normal finalization
    /// without waiting for application at startup, since it may need live consensus.
    /// Consequently, pacing bounds only the finalized prefix: if voting is enabled
    /// and no commits are finalized, the entire history is queued without pacing.
    ///
    /// The consumer must run before awaiting [`crate::ConsensusAuthority::start`]
    /// and call [`ConsumerMonitor::set_highest_handled_commit`] only after
    /// applying each commit. Waiting for startup before consuming would deadlock
    /// recovery. Use [`Self::monitor`] to observe readiness and committed-head
    /// progress without accessing storage.
    /// Startup panics if the consumer closes while recovery is waiting for an
    /// application acknowledgement.
    pub fn new_with_full_replay() -> (Self, CommitReceiver) {
        Self::new_with_replay_mode(ReplayMode::FullEpochPaced)
    }

    fn new_with_replay_mode(replay_mode: ReplayMode) -> (Self, CommitReceiver) {
        let (replay_after_commit_index, replay_target) = match replay_mode {
            ReplayMode::FromWatermark {
                replay_after_commit_index,
                consumer_last_processed_commit_index,
            } => (
                replay_after_commit_index,
                Some(consumer_last_processed_commit_index),
            ),
            ReplayMode::FullEpochPaced => (0, None),
        };
        let (commit_sender, commit_receiver) = commit_channel("consensus_commit_output");
        let monitor = Arc::new(ConsumerMonitor::new(
            replay_after_commit_index,
            replay_target,
        ));
        (
            Self {
                replay_mode,
                commit_sender,
                monitor,
            },
            commit_receiver,
        )
    }

    pub fn monitor(&self) -> Arc<ConsumerMonitor> {
        self.monitor.clone()
    }
}

/// Process-local committed head reported by consensus, independently of application progress.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitProgress {
    /// Latest committed index reported by consensus, independently of consumer progress.
    /// Recovery reports the stored head before replay, rather than each historical
    /// commit as it is delivered. Live commits advance this value afterwards.
    pub highest_committed_index: CommitIndex,
    /// Leader round associated with [`Self::highest_committed_index`], including
    /// the stored head during replay rather than the consumer's replay position.
    pub highest_committed_round: Round,
}

/// This node's view of committee progress. The round prober sets the round, stake and probe
/// time after every complete probe, and the commit syncer sets the quorum commit index. The
/// values are read-only and are not inputs to consensus.
///
/// The round prober runs only on validator nodes. On other nodes only `quorum_commit_index`
/// updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerProgress {
    /// Highest round over all authorities at which an authority's block was accepted by a
    /// quorum of stake, from the last complete probe.
    pub quorum_accepted_round: Round,
    /// Quorum commit index from the last commit syncer scheduling pass.
    pub quorum_commit_index: CommitIndex,
    /// Total stake of peers whose request succeeded in the last complete probe. It excludes
    /// this node.
    pub responsive_stake: Stake,
    /// Consensus clock time in milliseconds when the last complete probe finished. It is zero
    /// when no probe has completed.
    pub probed_at_ms: u64,
}

/// Tracks application progress, startup readiness, the consensus head, and peer progress.
///
/// External consumers observe the committed head, handled commits, and replay
/// target separately to monitor catch-up without reading consensus storage. Liveness
/// watchdogs use [`PeerProgress`] to interpret a pause in local commits.
/// DO NOT REMOVE these observation APIs solely because they have no callers in
/// this workspace. They support the external integration described by
/// [`CommitConsumerArgs::new_with_full_replay`].
pub struct ConsumerMonitor {
    replay_target: SetOnce<CommitIndex>,
    committed: watch::Sender<CommitProgress>,
    handled: watch::Sender<CommitIndex>,
    peer_progress: Mutex<PeerProgress>,
}

impl ConsumerMonitor {
    pub(crate) fn new(
        replay_after_commit_index: CommitIndex,
        replay_target: Option<CommitIndex>,
    ) -> Self {
        Self {
            replay_target: SetOnce::new_with(replay_target),
            committed: watch::Sender::new(CommitProgress {
                highest_committed_index: 0,
                highest_committed_round: 0,
            }),
            handled: watch::Sender::new(replay_after_commit_index),
            peer_progress: Mutex::new(PeerProgress::default()),
        }
    }

    /// Returns the consensus head, independently of consumer acknowledgements.
    pub fn progress(&self) -> CommitProgress {
        *self.committed.borrow()
    }

    /// Subscribes to consensus head changes only. To observe application progress
    /// and target discovery, also use [`Self::subscribe_handled_commit`] and
    /// [`Self::wait_for_replay_target`].
    pub fn subscribe_progress(&self) -> watch::Receiver<CommitProgress> {
        self.committed.subscribe()
    }

    /// Returns the fixed startup target. With [`CommitConsumerArgs::new_with_full_replay`],
    /// `None` means storage has not been inspected and `Some(0)` means there is no
    /// finalized startup work. With [`CommitConsumerArgs::new`], the consumer-supplied
    /// last processed index is available immediately.
    pub fn replay_target(&self) -> Option<CommitIndex> {
        self.replay_target.get().copied()
    }

    /// Waits for target discovery, without waiting for the consumer to apply it.
    pub async fn wait_for_replay_target(&self) -> CommitIndex {
        *self.replay_target.wait().await
    }

    pub(crate) fn set_replay_target(&self, target: CommitIndex) {
        self.replay_target
            .set(target)
            .expect("startup replay target must be set only once");
    }

    pub(crate) fn report_committed(&self, index: CommitIndex, round: Round) {
        self.committed.send_if_modified(|progress| {
            if index <= progress.highest_committed_index {
                return false;
            }
            progress.highest_committed_index = index;
            progress.highest_committed_round = round;
            true
        });
    }

    pub fn highest_handled_commit(&self) -> CommitIndex {
        *self.handled.borrow()
    }

    /// Subscribes to consumer acknowledgements, independently of consensus progress.
    pub fn subscribe_handled_commit(&self) -> watch::Receiver<CommitIndex> {
        self.handled.subscribe()
    }

    /// Acknowledge application, after the consumer has finished processing the commit.
    pub fn set_highest_handled_commit(&self, highest_handled_commit: CommitIndex) {
        debug!("Highest handled commit set to {}", highest_handled_commit);
        self.handled.send_replace(highest_handled_commit);
    }

    /// Returns this node's latest view of committee progress. See [`PeerProgress`].
    pub fn peer_progress(&self) -> PeerProgress {
        *self.peer_progress.lock()
    }

    pub(crate) fn report_probe(
        &self,
        quorum_accepted_round: Round,
        responsive_stake: Stake,
        probed_at_ms: u64,
    ) {
        let mut progress = self.peer_progress.lock();
        progress.quorum_accepted_round = quorum_accepted_round;
        progress.responsive_stake = responsive_stake;
        progress.probed_at_ms = probed_at_ms;
    }

    pub(crate) fn report_quorum_commit_index(&self, quorum_commit_index: CommitIndex) {
        self.peer_progress.lock().quorum_commit_index = quorum_commit_index;
    }

    pub(crate) async fn wait_for_handled(&self, target: CommitIndex) {
        let mut handled = self.subscribe_handled_commit();
        loop {
            if *handled.borrow_and_update() >= target {
                return;
            }
            handled.changed().await.unwrap();
        }
    }

    /// Waits until the consumer has applied the startup replay target, including
    /// target discovery for full replay. An undiscovered target is not an empty
    /// database.
    pub async fn replay_to_consumer_last_processed_commit_complete(&self) {
        let target = self.wait_for_replay_target().await;
        self.wait_for_handled(target).await;
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use futures::FutureExt as _;
    use rstest::rstest;
    use tokio::time::timeout;

    use super::*;
    use crate::{
        storage::{WriteBatch, mem_store::MemStore},
        test_dag_builder::DagBuilder,
    };

    #[tokio::test]
    async fn test_consumer_monitor() {
        let monitor = ConsumerMonitor::new(0, Some(10));
        assert_eq!(monitor.highest_handled_commit(), 0);
        monitor.set_highest_handled_commit(100);
        assert_eq!(monitor.highest_handled_commit(), 100);
        monitor
            .replay_to_consumer_last_processed_commit_complete()
            .await;
    }

    #[tokio::test]
    async fn full_replay_waits_for_storage_and_for_the_consumer() {
        let (args, _receiver) = CommitConsumerArgs::new_with_full_replay();
        let monitor = args.monitor();
        assert!(
            timeout(
                Duration::from_millis(20),
                monitor.replay_to_consumer_last_processed_commit_complete()
            )
            .await
            .is_err()
        );
        monitor.set_replay_target(5);
        monitor.set_highest_handled_commit(4);
        assert!(
            timeout(
                Duration::from_millis(20),
                monitor.replay_to_consumer_last_processed_commit_complete()
            )
            .await
            .is_err()
        );
        monitor.set_highest_handled_commit(5);
        timeout(
            Duration::from_secs(1),
            monitor.replay_to_consumer_last_processed_commit_complete(),
        )
        .await
        .unwrap();
    }

    #[rstest]
    #[case(0)]
    #[case(5)]
    #[tokio::test]
    async fn acknowledged_full_replay_waits_for_target_discovery(#[case] target: CommitIndex) {
        let (args, _receiver) = CommitConsumerArgs::new_with_full_replay();
        let monitor = args.monitor();
        assert_eq!(monitor.replay_target(), None);
        let ready = monitor.replay_to_consumer_last_processed_commit_complete();
        tokio::pin!(ready);
        assert!(futures::poll!(&mut ready).is_pending());

        monitor.set_highest_handled_commit(target);
        assert!(futures::poll!(&mut ready).is_pending());
        monitor.set_replay_target(target);
        timeout(Duration::from_secs(1), ready).await.unwrap();
    }

    #[rstest]
    #[case::discovered_empty(true, 0)]
    #[case::discovered_nonempty(true, 5)]
    #[case::supplied_empty(false, 0)]
    #[case::supplied_nonempty(false, 5)]
    #[tokio::test]
    #[should_panic(expected = "startup replay target must be set only once")]
    async fn replay_target_cannot_be_set_twice(
        #[case] full_replay: bool,
        #[case] target: CommitIndex,
    ) {
        let (args, _receiver) = if full_replay {
            CommitConsumerArgs::new_with_full_replay()
        } else {
            CommitConsumerArgs::new(0, target)
        };
        let monitor = args.monitor();
        if full_replay {
            monitor.set_replay_target(target);
        }
        assert_eq!(monitor.replay_target(), Some(target));
        assert_eq!(monitor.wait_for_replay_target().await, target);
        monitor.set_replay_target(target);
    }

    #[tokio::test]
    async fn committed_handled_and_target_notifications_are_independent() {
        let (args, _receiver) = CommitConsumerArgs::new_with_full_replay();
        let monitor = args.monitor();
        let mut committed = monitor.subscribe_progress();
        let mut handled = monitor.subscribe_handled_commit();
        let target = monitor.wait_for_replay_target();
        tokio::pin!(target);
        assert!(futures::poll!(&mut target).is_pending());

        monitor.report_committed(20, 50);
        timeout(Duration::from_secs(1), committed.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            *committed.borrow_and_update(),
            CommitProgress {
                highest_committed_index: 20,
                highest_committed_round: 50,
            }
        );
        assert!(!handled.has_changed().unwrap());
        assert!(futures::poll!(&mut target).is_pending());

        monitor.set_highest_handled_commit(2);
        timeout(Duration::from_secs(1), handled.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*handled.borrow_and_update(), 2);
        assert!(!committed.has_changed().unwrap());
        assert!(futures::poll!(&mut target).is_pending());

        monitor.set_replay_target(5);
        assert_eq!(timeout(Duration::from_secs(1), target).await.unwrap(), 5);
        assert!(!committed.has_changed().unwrap());
        assert!(!handled.has_changed().unwrap());
        assert_eq!(monitor.replay_target(), Some(5));
        assert_eq!(monitor.highest_handled_commit(), 2);

        monitor.report_committed(19, 49);
        monitor.report_committed(20, 50);
        assert!(!committed.has_changed().unwrap());
        assert_eq!(monitor.progress(), *committed.borrow());
    }

    #[tokio::test]
    async fn committed_head_advances_independently_of_a_stalled_consumer() {
        let monitor = ConsumerMonitor::new(0, Some(0));
        monitor.report_committed(20, 50);
        monitor.set_highest_handled_commit(2);
        monitor.report_committed(21, 52);
        monitor.report_committed(19, 49);
        assert_eq!(monitor.highest_handled_commit(), 2);
        assert_eq!(monitor.progress().highest_committed_index, 21);
        assert_eq!(monitor.progress().highest_committed_round, 52);
    }

    #[tokio::test]
    async fn peer_progress_stores_latest_samples() {
        let monitor = ConsumerMonitor::new(0, Some(0));
        assert_eq!(monitor.peer_progress(), PeerProgress::default());
        let committed = monitor.subscribe_progress();
        let handled = monitor.subscribe_handled_commit();

        monitor.report_probe(30, 7_500, 1_000);
        monitor.report_quorum_commit_index(12);
        assert_eq!(
            monitor.peer_progress(),
            PeerProgress {
                quorum_accepted_round: 30,
                quorum_commit_index: 12,
                responsive_stake: 7_500,
                probed_at_ms: 1_000,
            }
        );

        // Lower values replace higher ones.
        monitor.report_probe(20, 0, 2_000);
        monitor.report_quorum_commit_index(3);
        assert_eq!(
            monitor.peer_progress(),
            PeerProgress {
                quorum_accepted_round: 20,
                quorum_commit_index: 3,
                responsive_stake: 0,
                probed_at_ms: 2_000,
            }
        );

        // Peer progress does not notify the committed head or handled commit subscribers.
        assert!(!committed.has_changed().unwrap());
        assert!(!handled.has_changed().unwrap());
    }

    fn queue_fixture(
        max_queued_commits: u64,
    ) -> (
        Arc<Context>,
        Arc<dyn Store>,
        Vec<CommittedSubDag>,
        CommitSender,
        CommitReceiver,
    ) {
        let mut context = Context::new_for_test(4).0;
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let mut builder = DagBuilder::new(Arc::new(context.clone()));
        builder.layers(1..=8).build();
        let (commits, trusted_commits): (Vec<_>, Vec<_>) =
            builder.get_sub_dag_and_commits(2..=6).into_iter().unzip();
        store
            .write(
                WriteBatch::default()
                    .blocks(builder.all_blocks())
                    .commits(trusted_commits),
            )
            .unwrap();
        let max_commit_bytes = commits.iter().map(serialized_bytes).max().unwrap();
        context.parameters.max_commit_output_queue_bytes = max_queued_commits * max_commit_bytes;
        let (sender, receiver) = commit_channel("test_commit_output");
        (Arc::new(context), store, commits, sender, receiver)
    }

    fn serialized_bytes(commit: &CommittedSubDag) -> u64 {
        commit
            .blocks
            .iter()
            .map(|block| block.serialized().len() as u64)
            .sum()
    }

    #[tokio::test]
    async fn test_commit_queue_limits_bytes_and_preserves_commits() {
        let (context, store, commits, sender, mut receiver) = queue_fixture(2);
        let metrics = &context.metrics.node_metrics;
        let limit = context.parameters.max_commit_output_queue_bytes;

        for commit in &commits {
            sender.send(commit.clone(), &store, &context).unwrap();
            assert!(sender.queued_bytes.load(Ordering::Relaxed) <= limit);
        }
        assert!(metrics.commit_output_queued_without_blocks.get() > 0);
        assert!(metrics.commit_output_queued_bytes.get() > 0);

        for commit in &commits {
            assert_eq!(receiver.recv().await.as_ref(), Some(commit));
        }
        assert_eq!(sender.queued_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.commit_output_queued_bytes.get(), 0);

        let queued_without_blocks = metrics.commit_output_queued_without_blocks.get();
        sender.send(commits[0].clone(), &store, &context).unwrap();
        assert_eq!(
            metrics.commit_output_queued_without_blocks.get(),
            queued_without_blocks
        );
        drop(receiver);
        assert_eq!(sender.queued_bytes.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn test_commit_over_queue_limit_is_queued_without_blocks() {
        let (context, store, commits, sender, mut receiver) = queue_fixture(0);
        assert!(!commits[0].blocks.is_empty());
        sender.send(commits[0].clone(), &store, &context).unwrap();

        let Some(QueuedCommit::Stored(stored)) = receiver.receiver.recv().await else {
            panic!("Commit over the limit must be queued without blocks");
        };
        assert_eq!(stored.commit.commit_ref, commits[0].commit_ref);
        assert!(stored.commit.blocks.is_empty());
    }

    #[tokio::test]
    async fn test_commit_receiver_cancelled_read_keeps_commit() {
        let (context, store, commits, sender, mut receiver) = queue_fixture(0);
        for commit in &commits {
            sender.send(commit.clone(), &store, &context).unwrap();
        }

        // Start the first read on a runtime whose only blocking thread is occupied, so that the
        // read cannot complete before `recv()` is cancelled.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let runtime_handle = runtime.handle().clone();
        let blocker = runtime_handle.spawn_blocking(move || blocked.recv());
        let entered = runtime_handle.enter();
        assert!(receiver.recv().now_or_never().is_none());
        drop(entered);
        assert!(receiver.loading.is_some());
        release.send(()).unwrap();
        blocker.await.unwrap().unwrap();

        for commit in &commits {
            assert_eq!(receiver.recv().await.as_ref(), Some(commit));
        }
        runtime.shutdown_background();
    }

    #[tokio::test]
    async fn test_commit_receiver_ends_when_read_is_cancelled_by_shutdown() {
        let (context, store, commits, sender, mut receiver) = queue_fixture(0);
        for commit in &commits {
            sender.send(commit.clone(), &store, &context).unwrap();
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let runtime_handle = runtime.handle().clone();
        runtime.shutdown_background();
        let entered = runtime_handle.enter();
        assert!(receiver.recv().await.is_none());
        drop(entered);

        // The later commits can be read on the live runtime, but must not be returned.
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test]
    async fn test_commit_receiver_ends_when_store_is_closed() {
        let (context, store, commits, sender, mut receiver) = queue_fixture(0);
        sender.send(commits[0].clone(), &store, &context).unwrap();
        drop(store);
        assert!(receiver.recv().await.is_none());
        assert!(receiver.recv().await.is_none());
    }
}
