// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Publishes the checkpoints a validator builds as soon as it builds them, before the network
//! certifies them, the ones it executes without having built them first, and each transaction as
//! soon as it executes.

use std::collections::VecDeque;
use std::sync::Arc;

use super::checkpoint_executor::load_executed_transactions;
use super::{CheckpointOutput, CheckpointStore};
use crate::authority::AuthorityState;
use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use async_trait::async_trait;
use mysten_common::ZipDebugEqIteratorExt;
use mysten_metrics::spawn_monitored_task;
use parking_lot::Mutex;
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
        .map(LocallyExecutedTransactionPublisher::next_sequence_number);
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
/// 1. [`Self::reserve`] claims a slot before any output is written to the
///    cache, so any dependent transaction claims a strictly higher sequence
///    number.
/// 2. The caller writes outputs to the cache concurrently.
/// 3. [`ExecutedTransactionSlot::publish`] fills the slot and drains ready
///    slots from the head into the non-blocking channel. Dropping an
///    unpublished slot cancels it so later slots never wedge; skipping its
///    sequence number surfaces as a gap to downstream consumers.
#[derive(Clone)]
pub struct LocallyExecutedTransactionPublisher {
    inner: Arc<LocallyExecutedTransactionPublisherInner>,
}

struct LocallyExecutedTransactionPublisherInner {
    state: Mutex<CommitQueue>,
    sender: mpsc::Sender<Arc<LocallyExecutedTransaction>>,
}

struct CommitQueue {
    head_seq: u64,
    next_seq: u64,
    slots: VecDeque<CommitSlotState>,
}

enum CommitSlotState {
    Pending,
    Ready(Arc<LocallyExecutedTransaction>),
    Cancelled,
}

pub(crate) struct ExecutedTransactionSlot {
    inner: Arc<LocallyExecutedTransactionPublisherInner>,
    sequence_number: u64,
    completed: bool,
}

impl LocallyExecutedTransactionPublisher {
    pub fn new(sender: mpsc::Sender<Arc<LocallyExecutedTransaction>>) -> Self {
        Self {
            inner: Arc::new(LocallyExecutedTransactionPublisherInner {
                state: Mutex::new(CommitQueue {
                    head_seq: 0,
                    next_seq: 0,
                    slots: VecDeque::new(),
                }),
                sender,
            }),
        }
    }

    /// Next sequence number that will be assigned to a newly reserved commit
    /// slot. Every transaction that already reserved a slot has a strictly
    /// smaller sequence number.
    pub fn next_sequence_number(&self) -> u64 {
        self.inner.state.lock().next_seq
    }

    /// Claims the next sequence number before writing transaction outputs to
    /// the cache. Returns `None` once the receiving subscription service has
    /// shut down.
    pub(crate) fn reserve(&self) -> Option<ExecutedTransactionSlot> {
        if self.inner.sender.is_closed() {
            return None;
        }
        let mut queue = self.inner.state.lock();
        let sequence_number = queue.next_seq;
        queue.next_seq += 1;
        queue.slots.push_back(CommitSlotState::Pending);
        Some(ExecutedTransactionSlot {
            inner: Arc::clone(&self.inner),
            sequence_number,
            completed: false,
        })
    }
}

impl LocallyExecutedTransactionPublisherInner {
    fn complete_slot(&self, sequence_number: u64, state: CommitSlotState) {
        let mut queue = self.state.lock();
        let offset = (sequence_number - queue.head_seq) as usize;
        queue.slots[offset] = state;
        while let Some(front) = queue.slots.front() {
            if matches!(front, CommitSlotState::Pending) {
                break;
            }
            let slot = queue.slots.pop_front().unwrap();
            queue.head_seq += 1;
            if let CommitSlotState::Ready(tx) = slot {
                match self.sender.try_send(tx) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(tx)) => warn!(
                        sequence_number = tx.sequence_number,
                        checkpoint = tx.checkpoint,
                        "locally executed transaction publisher is backed up; dropping transaction"
                    ),
                    Err(mpsc::error::TrySendError::Closed(_)) => {}
                }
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
        self.inner
            .complete_slot(self.sequence_number, CommitSlotState::Ready(tx));
    }
}

impl Drop for ExecutedTransactionSlot {
    fn drop(&mut self) {
        if !self.completed {
            self.inner
                .complete_slot(self.sequence_number, CommitSlotState::Cancelled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_types::effects::TransactionEffectsAPI;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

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
        let (sender, mut receiver) = mpsc::channel(8);
        let publisher = LocallyExecutedTransactionPublisher::new(sender);

        let slot0 = publisher.reserve().unwrap();
        let slot1 = publisher.reserve().unwrap();
        let slot2 = publisher.reserve().unwrap();
        assert_eq!(publisher.next_sequence_number(), 3);

        let (tx0, objs0) = dummy_executed_tx(0);
        let (tx1, objs1) = dummy_executed_tx(1);
        let (tx2, objs2) = dummy_executed_tx(2);
        let d0 = *tx0.effects.transaction_digest();
        let d1 = *tx1.effects.transaction_digest();
        let d2 = *tx2.effects.transaction_digest();

        // Out-of-order completion holds later slots behind the still-pending head.
        slot2.publish(10, tx2, objs2);
        assert!(receiver.try_recv().is_err());
        slot1.publish(10, tx1, objs1);
        assert!(receiver.try_recv().is_err());

        // Publishing the head drains all three strictly in reservation order.
        slot0.publish(9, tx0, objs0);
        let got: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();
        assert_eq!(got.len(), 3);
        assert_eq!(
            got.iter()
                .map(|t| (
                    t.sequence_number,
                    t.checkpoint,
                    *t.transaction.effects.transaction_digest()
                ))
                .collect::<Vec<_>>(),
            vec![(0, 9, d0), (1, 10, d1), (2, 10, d2)]
        );
    }

    #[test]
    fn dropped_slot_cancels_without_wedging_later_slots() {
        let (sender, mut receiver) = mpsc::channel(8);
        let publisher = LocallyExecutedTransactionPublisher::new(sender);

        let slot0 = publisher.reserve().unwrap();
        let slot1 = publisher.reserve().unwrap();
        let slot2 = publisher.reserve().unwrap();

        let (tx0, objs0) = dummy_executed_tx(0);
        let (tx2, objs2) = dummy_executed_tx(2);

        slot2.publish(5, tx2, objs2);
        drop(slot1);
        slot0.publish(5, tx0, objs0);

        let seqs: Vec<u64> = std::iter::from_fn(|| receiver.try_recv().ok())
            .map(|t| t.sequence_number)
            .collect();
        assert_eq!(seqs, vec![0, 2]);
    }

    #[test]
    fn full_channel_drops_without_blocking_and_exposes_sequence_gap() {
        let (sender, mut receiver) = mpsc::channel(1);
        let publisher = LocallyExecutedTransactionPublisher::new(sender);

        let (tx0, objs0) = dummy_executed_tx(0);
        let (tx1, objs1) = dummy_executed_tx(1);
        let (tx2, objs2) = dummy_executed_tx(2);

        publisher.reserve().unwrap().publish(1, tx0, objs0);
        // Channel capacity is 1, so seq 1 is dropped without blocking.
        publisher.reserve().unwrap().publish(1, tx1, objs1);

        let first = receiver.try_recv().unwrap();
        assert_eq!(first.sequence_number, 0);
        assert!(receiver.try_recv().is_err());

        // Next publish carries seq 2 so consumers detect the skipped seq 1.
        publisher.reserve().unwrap().publish(1, tx2, objs2);
        let next = receiver.try_recv().unwrap();
        assert_eq!(next.sequence_number, 2);
    }
}
