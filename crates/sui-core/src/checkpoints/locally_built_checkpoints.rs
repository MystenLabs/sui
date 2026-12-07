// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Publishes the checkpoints a validator builds as soon as it builds them, before the network
//! certifies them, the ones it executes without having built them first, and each transaction as
//! soon as it executes.

use super::checkpoint_executor::load_executed_transactions;
use super::{CheckpointOutput, CheckpointStore};
use crate::authority::AuthorityState;
use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use async_trait::async_trait;
use mysten_common::ZipDebugEqIteratorExt;
use mysten_metrics::spawn_monitored_task;
use parking_lot::Mutex;
use prometheus::{IntCounter, Registry, register_int_counter_vec_with_registry};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use sui_types::error::{SuiErrorKind, SuiResult};
use sui_types::full_checkpoint_content::{
    ExecutedTransaction, LocallyBuiltCheckpoint, LocallyExecutedTransaction, ObjectSet,
};
use sui_types::messages_checkpoint::{
    CheckpointContents, CheckpointSequenceNumber, CheckpointSummary,
};
use tokio::sync::{broadcast, mpsc};
use tracing::warn;

/// Checkpoints that can wait to be loaded and published. Neither the checkpoint builder nor the
/// executor waits for the publisher: a checkpoint that does not fit is dropped, which
/// subscribers see as a gap.
const MAX_PENDING_CHECKPOINTS: usize = 128;

/// Hands the summary of every checkpoint this validator builds or executes to a background task,
/// which loads the checkpoint's contents and full data and broadcasts it to subscribers. A
/// checkpoint reaches the task twice, once when built and once when executed after
/// certification; it is published the first time. Clones share the task, which stops once every
/// clone is dropped.
#[derive(Clone)]
pub struct LocallyBuiltCheckpointPublisher {
    sender: mpsc::Sender<CheckpointSummary>,
}

impl LocallyBuiltCheckpointPublisher {
    /// Published checkpoints have strictly increasing sequence numbers. Checkpoints up to
    /// `highest_executed_checkpoint`, the highest checkpoint this node had executed when it
    /// started, are never published: after a restart the builder can rebuild checkpoints this
    /// node already executed, and their objects may already be pruned. Checkpoints rebuilt above
    /// it are published, so a client that connects right after a restart can receive checkpoints
    /// that were already streamed before it.
    pub fn spawn(
        state: Arc<AuthorityState>,
        highest_executed_checkpoint: Option<CheckpointSequenceNumber>,
        subscribers: broadcast::Sender<Arc<LocallyBuiltCheckpoint>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(MAX_PENDING_CHECKPOINTS);
        spawn_monitored_task!(publish_checkpoints(
            receiver,
            state,
            highest_executed_checkpoint,
            subscribers,
        ));
        Self { sender }
    }

    /// Wraps `output` so that every checkpoint it handles is also published.
    pub fn wrap_output(&self, output: Box<dyn CheckpointOutput>) -> Box<dyn CheckpointOutput> {
        Box::new(PublishLocallyBuiltCheckpoint {
            output,
            publisher: self.clone(),
        })
    }

    pub(crate) fn publish(&self, summary: &CheckpointSummary) {
        match self.sender.try_send(summary.clone()) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => warn!(
                checkpoint = summary.sequence_number,
                "locally built checkpoint publisher is backed up; dropping checkpoint"
            ),
            Err(mpsc::error::TrySendError::Closed(_)) => warn!(
                checkpoint = summary.sequence_number,
                "locally built checkpoint publisher stopped; dropping checkpoint"
            ),
        }
    }
}

struct PublishLocallyBuiltCheckpoint {
    output: Box<dyn CheckpointOutput>,
    publisher: LocallyBuiltCheckpointPublisher,
}

#[async_trait]
impl CheckpointOutput for PublishLocallyBuiltCheckpoint {
    async fn checkpoint_created(
        &self,
        summary: &CheckpointSummary,
        contents: &CheckpointContents,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        checkpoint_store: &Arc<CheckpointStore>,
    ) -> SuiResult {
        // The wrapped output runs first, so a validator submits its checkpoint signature before
        // spending anything on publishing.
        self.output
            .checkpoint_created(summary, contents, epoch_store, checkpoint_store)
            .await?;
        self.publisher.publish(summary);
        Ok(())
    }
}

async fn publish_checkpoints(
    mut receiver: mpsc::Receiver<CheckpointSummary>,
    state: Arc<AuthorityState>,
    mut last_published: Option<CheckpointSequenceNumber>,
    subscribers: broadcast::Sender<Arc<LocallyBuiltCheckpoint>>,
) {
    while let Some(summary) = receiver.recv().await {
        let sequence_number = summary.sequence_number;
        if last_published.is_some_and(|last| sequence_number <= last) {
            continue;
        }
        // Set before loading, so a checkpoint that fails to load is skipped rather than retried.
        last_published = Some(sequence_number);

        match load_locally_built_checkpoint(&state, summary).await {
            Ok(checkpoint) => {
                // A send error only means that the subscription service has stopped.
                let _ = subscribers.send(Arc::new(checkpoint));
            }
            Err(error) => warn!(
                checkpoint = sequence_number,
                ?error,
                "failed to load locally built checkpoint; subscribers will see a gap"
            ),
        }
    }
}

/// Waits until every transaction in the checkpoint has executed, then reads its contents,
/// transactions, effects, events, and objects. The builder includes the epoch's advance-epoch
/// transaction without executing it; the checkpoint executor executes it after the network
/// certifies the epoch's last checkpoint. Every other transaction has executed by the time its
/// checkpoint is built, so this only waits on the last checkpoint of an epoch, which is therefore
/// published after certification.
async fn load_locally_built_checkpoint(
    state: &AuthorityState,
    summary: CheckpointSummary,
) -> SuiResult<LocallyBuiltCheckpoint> {
    let contents: CheckpointContents = state.get_checkpoint_contents(summary.content_digest)?;
    let tx_digests: Vec<_> = contents.iter().map(|digests| digests.transaction).collect();

    let cache = state.get_transaction_cache_reader();
    let effects = cache
        .notify_read_executed_effects_may_fail(
            "LocallyBuiltCheckpointPublisher::load_checkpoint",
            &tx_digests,
        )
        .await?;
    // Read the next sequence number after every transaction's effects are in
    // the cache: every transaction in this checkpoint that executed in this
    // process reserved its slot before writing outputs, so its sequence number
    // is strictly less than this barrier.
    let executed_tx_barrier = state
        .locally_executed_transaction_publisher()
        .map(|publisher| publisher.next_sequence_number());
    let transactions = cache
        .multi_get_transaction_blocks(&tx_digests)
        .into_iter()
        .zip_debug_eq(&tx_digests)
        .map(|(transaction, digest)| {
            transaction.ok_or_else(|| SuiErrorKind::TransactionNotFound { digest: *digest }.into())
        })
        .collect::<SuiResult<Vec<_>>>()?;

    let (transactions, object_set) = load_executed_transactions(
        transactions.iter().map(|transaction| transaction.data()),
        &effects,
        state.get_object_store().as_ref(),
        cache.as_ref(),
    )?;

    Ok(LocallyBuiltCheckpoint {
        summary,
        contents,
        transactions,
        object_set,
        executed_tx_barrier,
    })
}

/// Publishes each transaction a validator executes as soon as its outputs are
/// written to the execution cache, in causal completion order: if transaction B
/// reads an output written by transaction A, A is always published before B.
///
/// Ordering without serializing cache writes uses three steps per commit:
/// 1. `Self::reserve` claims a slot before any output is written to the
///    cache, so any dependent transaction claims a strictly higher sequence
///    number.
/// 2. The caller writes outputs to the cache concurrently.
/// 3. `ExecutedTransactionSlot::publish` fills the slot and drains ready
///    slots from the head into the non-blocking channel. Dropping an
///    unpublished slot cancels it so later slots never wedge; skipping its
///    sequence number surfaces as a gap to downstream consumers.
pub struct LocallyExecutedTransactionPublisher {
    state: Mutex<CommitQueue>,
    sender: mpsc::Sender<Arc<LocallyExecutedTransaction>>,
    /// Shared with `SubscriptionService`: zero means no per-transaction
    /// subscriber is active, so execution skips `ObjectSet` building, cloning,
    /// and `CommitQueue` locking.
    active_subscribers: Arc<AtomicUsize>,
    /// Lowest checkpoint for which no transaction has reached the publish
    /// decision in this process (or been pre-committed before startup). Forms
    /// a `SeqCst` Dekker pair with `active_subscribers`: execution advances
    /// this before loading `active_subscribers`, while admission increments
    /// `active_subscribers` before loading this value into `min_checkpoint`.
    next_untouched_checkpoint: Arc<AtomicU64>,
    /// Next sequence number (`CommitQueue::head_seq`) past all slots drained
    /// out of the queue (pushed to `sender`, dropped, or `Cancelled`), stored
    /// with `Release` after `try_send` so `SubscriptionService` can tell a
    /// dropped tail apart from an in-flight slot once the channel is empty.
    drained_seq: Arc<AtomicU64>,
    /// Total transactions dropped due to channel backpressure (while full or
    /// draining back to half capacity), used to rate-limit drop warnings
    /// outside `self.state.lock()`.
    dropped_full_count: AtomicU64,
    dropped_full_metric: IntCounter,
    dropped_cancelled_metric: IntCounter,
}

struct CommitQueue {
    head_seq: u64,
    slots: VecDeque<CommitSlotState>,
    /// Set when `try_send` hits a full channel. While set, ready slots are
    /// dropped without entering the channel until at least half of its
    /// capacity is free, so an overload produces one contiguous sequence gap
    /// rather than many interleaved holes.
    dropping: bool,
}

enum CommitSlotState {
    Pending,
    Ready(Arc<LocallyExecutedTransaction>),
    Cancelled,
}

pub(crate) struct ExecutedTransactionSlot {
    publisher: Arc<LocallyExecutedTransactionPublisher>,
    sequence_number: u64,
    completed: bool,
}

impl LocallyExecutedTransactionPublisher {
    pub fn new(
        sender: mpsc::Sender<Arc<LocallyExecutedTransaction>>,
        active_subscribers: Arc<AtomicUsize>,
        next_untouched_checkpoint: Arc<AtomicU64>,
        drained_seq: Arc<AtomicU64>,
        registry: &Registry,
    ) -> Arc<Self> {
        let drops_total = register_int_counter_vec_with_registry!(
            "subscription_executed_tx_drops_total",
            "Total locally executed transactions dropped by the validator publisher before reaching the subscription dispatcher, by reason.",
            &["reason"],
            registry,
        )
        .unwrap();
        let dropped_full_metric = drops_total.with_label_values(&["mailbox_full"]);
        let dropped_cancelled_metric = drops_total.with_label_values(&["cancelled"]);
        Arc::new(Self {
            state: Mutex::new(CommitQueue {
                head_seq: 0,
                slots: VecDeque::new(),
                dropping: false,
            }),
            sender,
            active_subscribers,
            next_untouched_checkpoint,
            drained_seq,
            dropped_full_count: AtomicU64::new(0),
            dropped_full_metric,
            dropped_cancelled_metric,
        })
    }

    /// Next sequence number that will be assigned to a newly reserved commit
    /// slot. Every transaction that already reserved a slot has a strictly
    /// smaller sequence number.
    pub fn next_sequence_number(&self) -> u64 {
        let queue = self.state.lock();
        queue.head_seq + queue.slots.len() as u64
    }

    /// Records that `checkpoint` has reached the publish decision and returns
    /// whether any transaction or event subscriber is active.
    ///
    /// Both operations use `SeqCst` to pair with subscriber admission, which
    /// increments `active_subscribers` before reading `next_untouched_checkpoint`.
    /// The `load(SeqCst) < target` fast-path avoids cross-core RMW contention
    /// after the first transaction of a checkpoint while preserving the
    /// `SeqCst` total-order Dekker invariant.
    pub(crate) fn should_publish(&self, checkpoint: CheckpointSequenceNumber) -> bool {
        let target = checkpoint.saturating_add(1);
        if self.next_untouched_checkpoint.load(Ordering::SeqCst) < target {
            self.next_untouched_checkpoint
                .fetch_max(target, Ordering::SeqCst);
        }
        self.active_subscribers.load(Ordering::SeqCst) > 0
    }

    /// Claims the next sequence number before writing transaction outputs to
    /// the cache.
    pub(crate) fn reserve(self: &Arc<Self>) -> ExecutedTransactionSlot {
        let mut queue = self.state.lock();
        let sequence_number = queue.head_seq + queue.slots.len() as u64;
        queue.slots.push_back(CommitSlotState::Pending);
        ExecutedTransactionSlot {
            publisher: Arc::clone(self),
            sequence_number,
            completed: false,
        }
    }

    fn complete_slot(&self, sequence_number: u64, state: CommitSlotState) {
        let resume_free_capacity = self.sender.max_capacity() / 2;
        let mut dropped_full = 0u64;
        let mut dropped_cancelled = 0u64;
        let mut first_dropped = None;
        {
            let mut queue = self.state.lock();
            let offset = (sequence_number - queue.head_seq) as usize;
            queue.slots[offset] = state;
            let mut advanced = false;
            while let Some(front) = queue.slots.front() {
                if matches!(front, CommitSlotState::Pending) {
                    break;
                }
                let slot = queue.slots.pop_front().unwrap();
                queue.head_seq += 1;
                advanced = true;
                match slot {
                    CommitSlotState::Ready(tx) => {
                        if queue.dropping {
                            if self.sender.is_closed() {
                                queue.dropping = false;
                                continue;
                            }
                            if self.sender.capacity() < resume_free_capacity {
                                first_dropped.get_or_insert((tx.sequence_number, tx.checkpoint));
                                dropped_full += 1;
                                continue;
                            }
                            queue.dropping = false;
                        }
                        match self.sender.try_send(tx) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(tx)) => {
                                queue.dropping = true;
                                first_dropped.get_or_insert((tx.sequence_number, tx.checkpoint));
                                dropped_full += 1;
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {}
                        }
                    }
                    CommitSlotState::Cancelled => {
                        dropped_cancelled += 1;
                    }
                    CommitSlotState::Pending => unreachable!(),
                }
            }
            if advanced {
                self.drained_seq.store(queue.head_seq, Ordering::Release);
            }
        }
        if dropped_cancelled > 0 {
            self.dropped_cancelled_metric.inc_by(dropped_cancelled);
        }
        if let Some((sequence_number, checkpoint)) = first_dropped {
            self.dropped_full_metric.inc_by(dropped_full);
            const DROP_LOG_INTERVAL: u64 = 1024;
            let prev = self
                .dropped_full_count
                .fetch_add(dropped_full, Ordering::Relaxed);
            let total = prev + dropped_full;
            if prev == 0 || prev / DROP_LOG_INTERVAL != (total - 1) / DROP_LOG_INTERVAL {
                warn!(
                    sequence_number,
                    checkpoint,
                    dropped_batch = dropped_full,
                    total_dropped = total,
                    "locally executed transaction publisher is backed up; dropping transactions"
                );
            }
        }
    }
}

impl ExecutedTransactionSlot {
    pub(crate) fn publish(
        mut self,
        checkpoint: CheckpointSequenceNumber,
        transaction: ExecutedTransaction,
        object_set: ObjectSet,
    ) {
        self.completed = true;
        let tx = Arc::new(LocallyExecutedTransaction {
            sequence_number: self.sequence_number,
            checkpoint,
            transaction,
            object_set,
        });
        self.publisher
            .complete_slot(self.sequence_number, CommitSlotState::Ready(tx));
    }
}

impl Drop for ExecutedTransactionSlot {
    fn drop(&mut self) {
        if !self.completed {
            self.publisher
                .complete_slot(self.sequence_number, CommitSlotState::Cancelled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_types::effects::TransactionEffectsAPI;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    struct TestPublisher {
        publisher: Arc<LocallyExecutedTransactionPublisher>,
        receiver: mpsc::Receiver<Arc<LocallyExecutedTransaction>>,
        active: Arc<AtomicUsize>,
        next_untouched: Arc<AtomicU64>,
        drained_seq: Arc<AtomicU64>,
        registry: Registry,
    }

    fn test_publisher(capacity: usize, active_count: usize) -> TestPublisher {
        let (sender, receiver) = mpsc::channel(capacity);
        let active = Arc::new(AtomicUsize::new(active_count));
        let next_untouched = Arc::new(AtomicU64::new(0));
        let drained_seq = Arc::new(AtomicU64::new(0));
        let registry = Registry::new();
        let publisher = LocallyExecutedTransactionPublisher::new(
            sender,
            Arc::clone(&active),
            Arc::clone(&next_untouched),
            Arc::clone(&drained_seq),
            &registry,
        );
        TestPublisher {
            publisher,
            receiver,
            active,
            next_untouched,
            drained_seq,
            registry,
        }
    }

    fn drops_metric(registry: &Registry, reason: &str) -> u64 {
        registry
            .gather()
            .into_iter()
            .find(|family| family.name() == "subscription_executed_tx_drops_total")
            .expect("subscription_executed_tx_drops_total registered")
            .get_metric()
            .iter()
            .find(|metric| {
                metric
                    .get_label()
                    .iter()
                    .any(|label| label.name() == "reason" && label.value() == reason)
            })
            .unwrap_or_else(|| panic!("missing reason={reason} series"))
            .get_counter()
            .value() as u64
    }

    fn dummy_executed_tx(sender_idx: u8) -> (ExecutedTransaction, ObjectSet) {
        let checkpoint = TestCheckpointBuilder::new(1)
            .start_transaction(sender_idx)
            .finish_transaction()
            .build_checkpoint();
        (
            checkpoint.transactions.into_iter().next().unwrap(),
            checkpoint.object_set,
        )
    }

    #[test]
    fn publisher_preserves_reservation_order_under_out_of_order_completion() {
        let mut fixture = test_publisher(8, 1);

        let slot0 = fixture.publisher.reserve();
        let slot1 = fixture.publisher.reserve();
        let slot2 = fixture.publisher.reserve();
        assert_eq!(fixture.publisher.next_sequence_number(), 3);

        let (tx0, objs0) = dummy_executed_tx(0);
        let (tx1, objs1) = dummy_executed_tx(1);
        let (tx2, objs2) = dummy_executed_tx(2);
        let d0 = *tx0.effects.transaction_digest();
        let d1 = *tx1.effects.transaction_digest();
        let d2 = *tx2.effects.transaction_digest();

        // Out-of-order completion holds later slots behind the still-pending head.
        slot2.publish(10, tx2, objs2);
        assert!(fixture.receiver.try_recv().is_err());
        slot1.publish(10, tx1, objs1);
        assert!(fixture.receiver.try_recv().is_err());

        // Publishing the head drains all three strictly in reservation order.
        slot0.publish(9, tx0, objs0);
        let got: Vec<_> = std::iter::from_fn(|| fixture.receiver.try_recv().ok()).collect();
        assert_eq!(got.len(), 3);
        assert_eq!(
            got.iter()
                .map(|tx| (
                    tx.sequence_number,
                    tx.checkpoint,
                    *tx.transaction.effects.transaction_digest()
                ))
                .collect::<Vec<_>>(),
            vec![(0, 9, d0), (1, 10, d1), (2, 10, d2)]
        );
    }

    #[test]
    fn dropped_slot_cancels_without_wedging_later_slots() {
        let mut fixture = test_publisher(8, 1);

        let slot0 = fixture.publisher.reserve();
        let slot1 = fixture.publisher.reserve();
        let slot2 = fixture.publisher.reserve();

        let (tx0, objs0) = dummy_executed_tx(0);
        let (tx2, objs2) = dummy_executed_tx(2);

        slot2.publish(5, tx2, objs2);
        drop(slot1);
        slot0.publish(5, tx0, objs0);

        let seqs: Vec<u64> = std::iter::from_fn(|| fixture.receiver.try_recv().ok())
            .map(|tx| tx.sequence_number)
            .collect();
        assert_eq!(seqs, vec![0, 2]);
        assert_eq!(fixture.drained_seq.load(Ordering::Acquire), 3);
        assert_eq!(drops_metric(&fixture.registry, "cancelled"), 1);
        assert_eq!(drops_metric(&fixture.registry, "mailbox_full"), 0);
    }

    #[test]
    fn full_channel_drops_without_blocking_and_exposes_sequence_gap() {
        let mut fixture = test_publisher(1, 1);

        let (tx0, objs0) = dummy_executed_tx(0);
        let (tx1, objs1) = dummy_executed_tx(1);
        let (tx2, objs2) = dummy_executed_tx(2);

        fixture.publisher.reserve().publish(1, tx0, objs0);
        // Channel capacity is 1, so seq 1 is dropped without blocking.
        fixture.publisher.reserve().publish(1, tx1, objs1);

        let first = fixture.receiver.try_recv().unwrap();
        assert_eq!(first.sequence_number, 0);
        assert!(fixture.receiver.try_recv().is_err());

        // Next publish carries seq 2 so consumers detect the skipped seq 1.
        fixture.publisher.reserve().publish(1, tx2, objs2);
        let next = fixture.receiver.try_recv().unwrap();
        assert_eq!(next.sequence_number, 2);
        assert_eq!(fixture.drained_seq.load(Ordering::Acquire), 3);
    }

    #[test]
    fn full_channel_drops_contiguously_until_low_water_mark() {
        // Capacity 4 resumes sending once at least 2 slots are free.
        let mut fixture = test_publisher(4, 1);

        for idx in 0..4 {
            let (tx, objs) = dummy_executed_tx(idx);
            fixture.publisher.reserve().publish(1, tx, objs);
        }
        // Seq 4 hits a full channel and starts a contiguous drop run.
        let (tx4, objs4) = dummy_executed_tx(4);
        fixture.publisher.reserve().publish(1, tx4, objs4);
        assert_eq!(drops_metric(&fixture.registry, "mailbox_full"), 1);
        assert_eq!(drops_metric(&fixture.registry, "cancelled"), 0);

        // One free slot is below the low-water mark, so seq 5 is dropped even
        // though `try_send` would have succeeded.
        assert_eq!(fixture.receiver.try_recv().unwrap().sequence_number, 0);
        let (tx5, objs5) = dummy_executed_tx(5);
        fixture.publisher.reserve().publish(1, tx5, objs5);
        assert_eq!(drops_metric(&fixture.registry, "mailbox_full"), 2);
        // Two free slots reach the low-water mark, so seq 6 is sent.
        assert_eq!(fixture.receiver.try_recv().unwrap().sequence_number, 1);
        let (tx6, objs6) = dummy_executed_tx(6);
        fixture.publisher.reserve().publish(1, tx6, objs6);
        assert!(!fixture.publisher.state.lock().dropping);

        let seqs: Vec<u64> = std::iter::from_fn(|| fixture.receiver.try_recv().ok())
            .map(|tx| tx.sequence_number)
            .collect();
        assert_eq!(seqs, vec![2, 3, 6]);
        assert_eq!(fixture.drained_seq.load(Ordering::Acquire), 7);
    }

    #[test]
    fn closed_channel_clears_dropping_state_without_counting_full_drops() {
        let mut fixture = test_publisher(4, 1);

        for idx in 0..5 {
            let (tx, objs) = dummy_executed_tx(idx);
            fixture.publisher.reserve().publish(1, tx, objs);
        }
        assert_eq!(
            fixture.publisher.dropped_full_count.load(Ordering::Relaxed),
            1
        );
        assert!(fixture.publisher.state.lock().dropping);

        // `close()` leaves the 4 buffered slots occupied (`capacity() == 0`),
        // exercising the `is_closed()` check while `dropping` is active.
        fixture.receiver.close();
        let (tx5, objs5) = dummy_executed_tx(5);
        fixture.publisher.reserve().publish(1, tx5, objs5);

        assert!(!fixture.publisher.state.lock().dropping);
        assert_eq!(drops_metric(&fixture.registry, "mailbox_full"), 1);
        assert_eq!(drops_metric(&fixture.registry, "cancelled"), 0);
        assert_eq!(fixture.drained_seq.load(Ordering::Acquire), 6);
    }

    #[test]
    fn should_publish_advances_next_untouched_checkpoint_even_when_idle() {
        let fixture = test_publisher(8, 0);

        assert!(!fixture.publisher.should_publish(6));
        assert_eq!(fixture.next_untouched.load(Ordering::SeqCst), 7);
        // Lower checkpoint never moves next_untouched backwards.
        assert!(!fixture.publisher.should_publish(4));
        assert_eq!(fixture.next_untouched.load(Ordering::SeqCst), 7);

        fixture.active.store(1, Ordering::SeqCst);
        assert!(fixture.publisher.should_publish(7));
        assert_eq!(fixture.next_untouched.load(Ordering::SeqCst), 8);
    }
}
