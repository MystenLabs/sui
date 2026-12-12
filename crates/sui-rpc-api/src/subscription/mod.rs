// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::metrics::SubscriptionMetrics;
use crate::monotonic_read::GroupHeight;
use crate::reader::NotReadyCause;
use futures::{StreamExt, stream::FuturesUnordered};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use sui_inverted_index::BitmapQuery;
use sui_types::full_checkpoint_content::Checkpoint;
use sui_types::full_checkpoint_content::ExecutedTransaction;
use sui_types::full_checkpoint_content::LocallyBuiltCheckpoint;
use sui_types::full_checkpoint_content::LocallyExecutedTransaction;
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::messages_checkpoint::CheckpointSummary;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::sleep;
use tracing::info;
use tracing::trace;
use tracing::warn;

mod matcher;

const CHECKPOINT_MAILBOX_SIZE: usize = 1024;
/// Bound on the per-transaction executed stream channel from `AuthorityState`
/// into the validator subscription service.
const EXECUTED_TRANSACTION_MAILBOX_SIZE: usize = 16_384;
/// Amortizes admission select/receive overhead while bounding how many
/// requests can delay the next checkpoint poll.
const ADMISSION_TURN_LIMIT: usize = 128;
/// Maximum consecutive executed-transaction updates processed before polling
/// waiting subscriber admissions, preventing sustained TPS from starving
/// registration.
const EXECUTED_TX_TURN_LIMIT: usize = 128;
const SUBSCRIPTION_CHANNEL_SIZE: usize = 256;
/// Bound on a per-transaction subscriber's channel (one update per matching
/// transaction rather than per checkpoint) and on its pre-start buffer.
pub(crate) const PER_TX_SUBSCRIPTION_CHANNEL_SIZE: usize = 4_096;
const DEFAULT_MAX_SUBSCRIBERS: usize = 1024;
/// Bound on each shard task's mailbox (registrations, checkpoint fan-out,
/// and lag teardowns from the dispatcher).
const SHARD_MAILBOX_SIZE: usize = 64;
/// Bound on each shard task's mailbox when per-transaction fan-out is active.
const PER_TX_SHARD_MAILBOX_SIZE: usize = 4_096;
/// Default for [`SubscriptionService::build`]'s `watermark_interval`: ~5
/// seconds at mainnet checkpoint cadence.
const DEFAULT_WATERMARK_INTERVAL: u32 = 25;

/// Default for [`SubscriptionService::build`]'s `shards`: the host's
/// available parallelism, floor 1.
fn default_shards() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
}

/// Poll interval while waiting for the index to catch up to a checkpoint
/// before delivering it (see [`IndexedCheckpointFn`]).
const INDEX_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// Upper bound on how long delivery of a single checkpoint waits for the
/// index. A healthy index catches up in milliseconds; the bound just keeps
/// a stalled indexer from wedging the subscription stream forever.
const INDEX_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Minimum interval between executed-transaction stream gap warnings; gaps in
/// between are counted and reported with the next warning.
const EXECUTED_GAP_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Reads the highest checkpoint the index has committed (the embedded
/// rpc-store's live-cohort watermark), or `None` if it has indexed nothing
/// yet. When supplied to [`SubscriptionService::build`], the service holds a
/// checkpoint back until the index has committed it, so a client that
/// observes a checkpoint (e.g. via `execute_transaction_and_wait_for_checkpoint`)
/// can immediately read that checkpoint's indexed state.
pub type IndexedCheckpointFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Which item stream a subscriber asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SubscriptionKind {
    Checkpoints,
    Transactions,
    Events,
}

impl SubscriptionKind {
    pub(crate) fn metric_label(self) -> &'static str {
        match self {
            Self::Checkpoints => "checkpoint",
            Self::Transactions => "transaction",
            Self::Events => "event",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionTerminationReason {
    ClientClosed,
    FellBehind,
    SourceLag,
    /// The locally built checkpoint stream or validator executed-transaction
    /// stream broke sequence or completed a checkpoint with missing
    /// transactions (see
    /// [`SubscriptionService::build_for_locally_built_checkpoints`]).
    SourceGap,
    ServiceShutdown,
}

impl SubscriptionTerminationReason {
    fn metric_label(self) -> &'static str {
        match self {
            Self::ClientClosed => "client_closed",
            Self::FellBehind => "fell_behind",
            Self::SourceLag => "source_lag",
            Self::SourceGap => "source_gap",
            Self::ServiceShutdown => "service_shutdown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionRegistrationError {
    AtCapacity,
    ServiceUnavailable,
}

/// Shared bounded per-subscriber buffer and termination latch.
///
/// Storing the buffer here lets shard-initiated termination clear and drop
/// buffered updates immediately upon eviction rather than waiting for the
/// gRPC stream task to poll `recv()` (which does not happen while HTTP/2
/// flow control is stalled).
struct SubscriberQueue {
    capacity: usize,
    updates: Mutex<VecDeque<SubscriptionUpdate>>,
    closed: OnceLock<SubscriptionTerminationReason>,
    notify: Notify,
}

impl SubscriberQueue {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            updates: Mutex::new(VecDeque::new()),
            closed: OnceLock::new(),
            notify: Notify::new(),
        })
    }

    /// Marks this subscriber closed with `reason` (if still open), drops any
    /// buffered updates outside the lock, and wakes the receiver.
    fn terminate(&self, reason: SubscriptionTerminationReason) {
        let dropped = {
            let mut updates = self.updates.lock().unwrap();
            let _ = self.closed.set(reason);
            std::mem::take(&mut *updates)
        };
        self.notify.notify_one();
        drop(dropped);
    }
}

/// Shard-side handle for delivering updates into a subscriber's bounded queue.
pub(crate) struct SubscriberSender {
    queue: Arc<SubscriberQueue>,
}

impl SubscriberSender {
    pub(crate) fn is_closed(&self) -> bool {
        self.queue.closed.get().is_some()
    }

    pub(crate) fn try_send(
        &self,
        update: SubscriptionUpdate,
    ) -> Result<(), SubscriptionTerminationReason> {
        let should_notify = {
            let mut updates = self.queue.updates.lock().unwrap();
            if self.queue.closed.get().is_some() {
                return Err(SubscriptionTerminationReason::ClientClosed);
            }
            if updates.len() >= self.queue.capacity {
                return Err(SubscriptionTerminationReason::FellBehind);
            }
            let was_empty = updates.is_empty();
            updates.push_back(update);
            was_empty
        };
        if should_notify {
            self.queue.notify.notify_one();
        }
        Ok(())
    }
}

pub(crate) fn subscriber_channel(capacity: usize) -> (SubscriberSender, SubscriptionReceiver) {
    let queue = SubscriberQueue::new(capacity);
    (
        SubscriberSender {
            queue: Arc::clone(&queue),
        },
        SubscriptionReceiver { queue },
    )
}

pub(crate) struct SubscriptionLifecycleGuard {
    kind: SubscriptionKind,
    filtered: bool,
    reservation: SubscriberReservation,
    /// For validator per-transaction subscribers: this shard's resident
    /// per-transaction count. `Some` also means `Drop` decrements
    /// `reservation.counters.total_tx_and_event` with `SeqCst` (pairing with
    /// admission's Dekker step 1).
    shard_executed: Option<Arc<AtomicUsize>>,
    inflight_subscribers: prometheus::IntGauge,
    terminations_total: prometheus::IntCounterVec,
    termination_reason: SubscriptionTerminationReason,
    queue: Arc<SubscriberQueue>,
}

impl SubscriptionLifecycleGuard {
    pub(crate) fn new(
        kind: SubscriptionKind,
        filtered: bool,
        reservation: SubscriberReservation,
        metrics: &SubscriptionMetrics,
        shard_executed: Option<Arc<AtomicUsize>>,
        sender: &SubscriberSender,
    ) -> Self {
        reservation.increment_resident_counts(kind, filtered);
        let inflight_subscribers = metrics
            .inflight_subscribers
            .with_label_values(&[kind.metric_label(), if filtered { "true" } else { "false" }]);
        inflight_subscribers.inc();

        Self {
            kind,
            filtered,
            reservation,
            shard_executed,
            inflight_subscribers,
            terminations_total: metrics.terminations_total.clone(),
            termination_reason: SubscriptionTerminationReason::ServiceShutdown,
            queue: Arc::clone(&sender.queue),
        }
    }

    /// Finalizes the subscription now, recording `reason` instead of the
    /// default `service_shutdown`: consuming `self` runs `Drop`, which
    /// decrements the counts/gauge, records the termination counter, and
    /// clears any buffered updates on the subscriber's queue.
    pub(crate) fn terminate(mut self, reason: SubscriptionTerminationReason) {
        self.termination_reason = reason;
    }
}

impl Drop for SubscriptionLifecycleGuard {
    fn drop(&mut self) {
        self.queue.terminate(self.termination_reason);
        self.reservation
            .decrement_resident_counts(self.kind, self.filtered);
        if let Some(shard_executed) = &self.shard_executed {
            self.reservation
                .counters
                .total_tx_and_event
                .fetch_sub(1, Ordering::SeqCst);
            shard_executed.fetch_sub(1, Ordering::Relaxed);
        }
        self.inflight_subscribers.dec();
        self.terminations_total
            .with_label_values(&[
                self.kind.metric_label(),
                self.termination_reason.metric_label(),
            ])
            .inc();
    }
}

/// Per-subscriber stream receiver returned by
/// [`SubscriptionServiceHandle::register_subscription`].
///
/// Shard-initiated termination (`FellBehind`, `SourceGap`, `SourceLag`,
/// `ServiceShutdown`) clears buffered updates immediately on eviction and
/// surfaces the termination reason on the next [`Self::recv`] or
/// `check_terminated` call.
pub struct SubscriptionReceiver {
    queue: Arc<SubscriberQueue>,
}

impl SubscriptionReceiver {
    /// Returns the termination reason if the shard has already dropped this
    /// subscriber.
    pub(crate) fn check_terminated(&self) -> Option<SubscriptionTerminationReason> {
        self.queue.closed.get().copied()
    }

    /// Receives the next update, or returns the termination reason once the
    /// shard evicts or shuts down this subscriber.
    pub async fn recv(&mut self) -> Result<SubscriptionUpdate, SubscriptionTerminationReason> {
        loop {
            tokio::task::coop::consume_budget().await;
            {
                let mut updates = self.queue.updates.lock().unwrap();
                if let Some(reason) = self.check_terminated() {
                    return Err(reason);
                }
                if let Some(update) = updates.pop_front() {
                    return Ok(update);
                }
            }
            // Single-consumer (`&mut self`): any `0 -> 1` push or `terminate()`
            // after the lock release above calls `notify_one()`, which either
            // wakes this waiter or stores a permit for it, so no wakeup can be
            // lost.
            self.queue.notify.notified().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Result<SubscriptionUpdate, mpsc::error::TryRecvError> {
        let mut updates = self.queue.updates.lock().unwrap();
        if self.check_terminated().is_some() {
            return Err(mpsc::error::TryRecvError::Disconnected);
        }
        updates.pop_front().ok_or(mpsc::error::TryRecvError::Empty)
    }
}

impl Drop for SubscriptionReceiver {
    fn drop(&mut self) {
        self.queue
            .terminate(SubscriptionTerminationReason::ClientClosed);
    }
}

/// What a subscriber asked for. `query: None` = unfiltered (stream
/// everything).
pub struct SubscriptionSpec {
    pub kind: SubscriptionKind,
    pub query: Option<BitmapQuery>,
}

impl SubscriptionSpec {
    /// Whether this subscription begins with a progress-only start frame
    /// establishing its entry boundary: every transaction and event
    /// subscription, plus filtered checkpoint subscriptions. Unfiltered
    /// checkpoint subscriptions emit only checkpoint payloads.
    pub(crate) fn needs_start_frame(&self) -> bool {
        match self.kind {
            SubscriptionKind::Checkpoints => self.query.is_some(),
            SubscriptionKind::Transactions | SubscriptionKind::Events => true,
        }
    }
}

/// The last checkpoint the subscription service has already moved past.
///
/// When supplied as `initial_tip` to [`SubscriptionService::build`], the first
/// checkpoint published on the broadcast stream must be `checkpoint + 1` with
/// transaction lower bound equal to `network_total_transactions`. Knowing this
/// boundary up front lets the service emit a subscriber's initial progress
/// frame on registration without waiting for the next checkpoint. When an
/// `indexed_checkpoint` gate is also configured and has not yet committed
/// `checkpoint`, the initial tip is withheld so subscribers do not observe a
/// watermark for an unindexed checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubscriptionTip {
    pub checkpoint: u64,
    pub network_total_transactions: u64,
}

impl SubscriptionTip {
    pub fn from_summary(summary: &CheckpointSummary) -> Self {
        Self {
            checkpoint: summary.sequence_number,
            network_total_transactions: summary.network_total_transactions,
        }
    }
}

/// Updates delivered to a subscriber. An initial progress frame is emitted at
/// registration when the service already knows its checkpoint tip, or before
/// the first live checkpoint otherwise.
pub enum SubscriptionUpdate {
    Matched(MatchedCheckpoint),
    /// One transaction (or its matched events) delivered as soon as this node
    /// executed it, before its checkpoint finished building. `watermark_tip`
    /// is the latest completed checkpoint whose transactions have all been
    /// emitted; `None` while the subscriber's entry checkpoint executes ahead
    /// of the preceding checkpoint's completion (or before the first checkpoint
    /// completes after a gap).
    ExecutedTransaction {
        transaction: Arc<LocallyExecutedTransaction>,
        matches: ExecutedTransactionMatches,
        watermark_tip: Option<SubscriptionTip>,
    },
    /// An initial tick identifies the safe position immediately before
    /// subscription entry: `checkpoint` is the entry checkpoint minus one and
    /// `tx_hi` is the entry checkpoint's transaction lower bound. A periodic
    /// tick identifies a fully processed `checkpoint`; `tx_hi` is its
    /// `network_total_transactions` (the exclusive transaction upper bound).
    WatermarkTick {
        checkpoint: u64,
        tx_hi: u64,
    },
}

/// Match payload for one [`LocallyExecutedTransaction`].
pub enum ExecutedTransactionMatches {
    /// Transaction subscription: the transaction matched (or is unfiltered).
    Transaction,
    /// Event subscription: matched event indices within the transaction, ascending.
    Events(Vec<u32>),
    /// Event subscription without a filter: every event in the transaction matched.
    AllEvents,
}

impl ExecutedTransactionMatches {
    /// Matched event indices of an event-subscription payload, ascending;
    /// `None` for transaction payloads.
    pub fn event_indices<'a>(
        &'a self,
        tx: &'a ExecutedTransaction,
    ) -> Option<Box<dyn Iterator<Item = u32> + Send + 'a>> {
        match self {
            Self::Events(evs) => Some(Box::new(evs.iter().copied())),
            Self::AllEvents => {
                let count = tx.events.as_ref().map(|e| e.data.len()).unwrap_or(0) as u32;
                Some(Box::new(0..count))
            }
            Self::Transaction => None,
        }
    }
}

pub struct MatchedCheckpoint {
    pub checkpoint: SubscriptionCheckpoint,
    pub matches: SubscriptionMatches,
}

/// A checkpoint the subscription service streams to its subscribers.
#[derive(Clone)]
pub enum SubscriptionCheckpoint {
    /// Certified by a quorum of validators and executed by this node.
    Certified(Arc<Checkpoint>),
    /// Built by this validator before the network certified it, so it has no
    /// quorum signature.
    LocallyBuilt(Arc<LocallyBuiltCheckpoint>),
}

impl SubscriptionCheckpoint {
    pub fn summary(&self) -> &CheckpointSummary {
        match self {
            Self::Certified(checkpoint) => checkpoint.summary.data(),
            Self::LocallyBuilt(checkpoint) => &checkpoint.summary,
        }
    }

    pub fn transactions(&self) -> &[ExecutedTransaction] {
        match self {
            Self::Certified(checkpoint) => &checkpoint.transactions,
            Self::LocallyBuilt(checkpoint) => &checkpoint.transactions,
        }
    }

    pub fn object_set(&self) -> &ObjectSet {
        match self {
            Self::Certified(checkpoint) => &checkpoint.object_set,
            Self::LocallyBuilt(checkpoint) => &checkpoint.object_set,
        }
    }

    pub fn executed_tx_barrier(&self) -> Option<u64> {
        match self {
            Self::Certified(_) => None,
            Self::LocallyBuilt(checkpoint) => checkpoint.executed_tx_barrier,
        }
    }
}

impl From<Arc<Checkpoint>> for SubscriptionCheckpoint {
    fn from(checkpoint: Arc<Checkpoint>) -> Self {
        Self::Certified(checkpoint)
    }
}

impl From<Arc<LocallyBuiltCheckpoint>> for SubscriptionCheckpoint {
    fn from(checkpoint: Arc<LocallyBuiltCheckpoint>) -> Self {
        Self::LocallyBuilt(checkpoint)
    }
}

/// The broadcast stream a [`SubscriptionService`] reads checkpoints from.
enum CheckpointMailbox {
    Certified(broadcast::Receiver<Arc<Checkpoint>>),
    LocallyBuilt(broadcast::Receiver<Arc<LocallyBuiltCheckpoint>>),
}

impl CheckpointMailbox {
    /// Cancel-safe, like [`broadcast::Receiver::recv`].
    async fn recv(&mut self) -> Result<SubscriptionCheckpoint, broadcast::error::RecvError> {
        match self {
            Self::Certified(receiver) => receiver.recv().await.map(SubscriptionCheckpoint::from),
            Self::LocallyBuilt(receiver) => receiver.recv().await.map(SubscriptionCheckpoint::from),
        }
    }
}

/// Kind-specific match payload. Indices are within-checkpoint and ascending.
pub enum SubscriptionMatches {
    /// Checkpoint subscription: the checkpoint matched (some tx satisfied the
    /// filter, or the subscription is unfiltered).
    Checkpoint,
    /// Transaction subscription: matched transaction indices, run-length
    /// encoded as half-open ranges -- ascending, non-overlapping, and
    /// maximally coalesced. Bounds the payload at O(runs) for
    /// densely-matching filters (e.g. unanchored negation).
    Transactions(Vec<std::ops::Range<u32>>),
    /// Transaction subscription without a filter: every transaction in the
    /// checkpoint matched. O(1) representation of "all"; never constructed
    /// for a checkpoint with no transactions.
    AllTransactions,
    /// Event subscription: per matched transaction index, matched event
    /// indices.
    Events(Vec<(u32, Vec<u32>)>),
    /// Event subscription without a filter: every event in the checkpoint
    /// matched. O(1) representation of "all"; never constructed for a
    /// checkpoint with no events.
    AllEvents,
}

impl SubscriptionMatches {
    /// Matched transaction indices of a transaction-subscription payload,
    /// ascending; `None` for other payload kinds. `tx_count` is the
    /// checkpoint's transaction count, used to expand
    /// [`Self::AllTransactions`].
    pub fn transaction_indices(
        &self,
        tx_count: u32,
    ) -> Option<Box<dyn Iterator<Item = u32> + Send + '_>> {
        match self {
            Self::Transactions(ranges) => Some(Box::new(ranges.iter().flat_map(Clone::clone))),
            Self::AllTransactions => Some(Box::new(0..tx_count)),
            _ => None,
        }
    }

    /// Matched `(transaction index, event index)` pairs of an
    /// event-subscription payload, ascending; `None` for other payload
    /// kinds. `checkpoint` is used to expand [`Self::AllEvents`].
    pub fn event_indices<'a>(
        &'a self,
        checkpoint: &'a SubscriptionCheckpoint,
    ) -> Option<Box<dyn Iterator<Item = (u32, u32)> + Send + 'a>> {
        match self {
            Self::Events(txs) => Some(Box::new(
                txs.iter()
                    .flat_map(|(tx, evs)| evs.iter().map(move |&ev| (*tx, ev))),
            )),
            Self::AllEvents => Some(Box::new(
                checkpoint
                    .transactions()
                    .iter()
                    .enumerate()
                    .flat_map(|(tx_idx, tx)| {
                        let event_count =
                            tx.events.as_ref().map(|e| e.data.len()).unwrap_or(0) as u32;
                        (0..event_count).map(move |ev| (tx_idx as u32, ev))
                    }),
            )),
            _ => None,
        }
    }
}

struct SubscriptionRequest {
    spec: SubscriptionSpec,
    response_sender: oneshot::Sender<SubscriptionReceiver>,
    reservation: SubscriberReservation,
}

/// Every request owns a reservation, so pending plus resident subscriptions
/// remain bounded by the configured subscriber limit without a transport bound.
#[allow(clippy::disallowed_methods)]
fn subscription_admission_channel() -> (
    mpsc::UnboundedSender<SubscriptionRequest>,
    mpsc::UnboundedReceiver<SubscriptionRequest>,
) {
    mpsc::unbounded_channel()
}

enum AdmissionState {
    Accepting,
    WaitingForShard(SubscriptionRequest),
    Closed,
}

enum SubscriptionServiceEvent {
    ExecutedTransaction(Option<Arc<LocallyExecutedTransaction>>),
    Checkpoint(Result<SubscriptionCheckpoint, broadcast::error::RecvError>),
    AdmissionRequest(SubscriptionRequest),
    AdmissionClosed,
    ShardCapacity {
        shard: usize,
        permit: mpsc::OwnedPermit<ShardMsg>,
    },
    AdmissionCanceled,
}

#[derive(Clone)]
pub struct SubscriptionServiceHandle {
    admission_sender: mpsc::UnboundedSender<SubscriptionRequest>,
    counters: Arc<SubscriberCounts>,
    metrics: SubscriptionMetrics,
    /// The Streams group's height for `x-sui-min-checkpoint`: see
    /// [`SubscriptionService::delivered_height`].
    pub(crate) delivered_height: watch::Receiver<GroupHeight>,
}

impl SubscriptionServiceHandle {
    pub async fn register_subscription(
        &self,
        spec: SubscriptionSpec,
    ) -> Result<SubscriptionReceiver, SubscriptionRegistrationError> {
        let reservation = match self.counters.try_reserve() {
            Some(reservation) => reservation,
            None => {
                trace!(
                    "failed to register new subscriber: hit maximum number of subscribers {}",
                    self.counters.limit
                );
                return Err(SubscriptionRegistrationError::AtCapacity);
            }
        };

        let (response_sender, response_receiver) = oneshot::channel();
        let request = SubscriptionRequest {
            spec,
            response_sender,
            reservation,
        };
        self.admission_sender
            .send(request)
            .map_err(|_| SubscriptionRegistrationError::ServiceUnavailable)?;

        response_receiver
            .await
            .map_err(|_| SubscriptionRegistrationError::ServiceUnavailable)
    }

    pub(crate) fn stream_metrics(
        &self,
        kind: SubscriptionKind,
    ) -> crate::metrics::SubscriptionStreamMetrics {
        self.metrics.stream_metrics(kind.metric_label())
    }
}

/// Shared subscription admission and lifecycle accounting.
///
/// `reserved` is the admission authority and counts pending, in-flight, and
/// resident subscriptions. `total`, `total_checkpoints`, `total_tx_and_event`
/// (validator per-transaction subscribers only, managed with `SeqCst` Dekker
/// pairing), and the per-space filtered counters track resident subscriptions
/// through their lifecycle.
pub(crate) struct SubscriberCounts {
    limit: usize,
    reserved: AtomicUsize,
    total: AtomicUsize,
    total_checkpoints: AtomicUsize,
    total_tx_and_event: Arc<AtomicUsize>,
    filtered_tx: AtomicUsize,
    filtered_checkpoints: AtomicUsize,
    filtered_transactions: AtomicUsize,
    filtered_event: AtomicUsize,
}

impl SubscriberCounts {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            reserved: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            total_checkpoints: AtomicUsize::new(0),
            total_tx_and_event: Arc::new(AtomicUsize::new(0)),
            filtered_tx: AtomicUsize::new(0),
            filtered_checkpoints: AtomicUsize::new(0),
            filtered_transactions: AtomicUsize::new(0),
            filtered_event: AtomicUsize::new(0),
        }
    }

    fn try_reserve(self: &Arc<Self>) -> Option<SubscriberReservation> {
        self.reserved
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |reserved| {
                (reserved < self.limit).then_some(reserved + 1)
            })
            .ok()?;
        Some(SubscriberReservation {
            counters: Arc::clone(self),
        })
    }

    #[cfg(test)]
    fn reserved(&self) -> usize {
        self.reserved.load(Ordering::Relaxed)
    }
}
pub(crate) struct SubscriberReservation {
    counters: Arc<SubscriberCounts>,
}

impl SubscriberReservation {
    fn increment_resident_counts(&self, kind: SubscriptionKind, filtered: bool) {
        self.counters.total.fetch_add(1, Ordering::Relaxed);
        if matches!(kind, SubscriptionKind::Checkpoints) {
            self.counters
                .total_checkpoints
                .fetch_add(1, Ordering::Relaxed);
        }
        if filtered {
            match kind {
                SubscriptionKind::Checkpoints => {
                    self.counters.filtered_tx.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .filtered_checkpoints
                        .fetch_add(1, Ordering::Relaxed);
                }
                SubscriptionKind::Transactions => {
                    self.counters.filtered_tx.fetch_add(1, Ordering::Relaxed);
                    self.counters
                        .filtered_transactions
                        .fetch_add(1, Ordering::Relaxed);
                }
                SubscriptionKind::Events => {
                    self.counters.filtered_event.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    fn decrement_resident_counts(&self, kind: SubscriptionKind, filtered: bool) {
        self.counters.total.fetch_sub(1, Ordering::Relaxed);
        if matches!(kind, SubscriptionKind::Checkpoints) {
            self.counters
                .total_checkpoints
                .fetch_sub(1, Ordering::Relaxed);
        }
        if filtered {
            match kind {
                SubscriptionKind::Checkpoints => {
                    self.counters.filtered_tx.fetch_sub(1, Ordering::Relaxed);
                    self.counters
                        .filtered_checkpoints
                        .fetch_sub(1, Ordering::Relaxed);
                }
                SubscriptionKind::Transactions => {
                    self.counters.filtered_tx.fetch_sub(1, Ordering::Relaxed);
                    self.counters
                        .filtered_transactions
                        .fetch_sub(1, Ordering::Relaxed);
                }
                SubscriptionKind::Events => {
                    self.counters.filtered_event.fetch_sub(1, Ordering::Relaxed);
                }
            }
        }
    }
}
impl Drop for SubscriberReservation {
    fn drop(&mut self) {
        let previous = self.counters.reserved.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(previous > 0, "subscriber reservation count underflow");
    }
}

/// Channels and coordination atomics connecting a validator's checkpoint and
/// execution publishers to its [`SubscriptionService`].
pub struct ValidatorSubscriptionChannels {
    pub checkpoint_sender: broadcast::Sender<Arc<LocallyBuiltCheckpoint>>,
    pub executed_tx_sender: mpsc::Sender<Arc<LocallyExecutedTransaction>>,
    pub active_tx_and_event_subscribers: Arc<AtomicUsize>,
    pub next_untouched_checkpoint: Arc<AtomicU64>,
    pub drained_seq: Arc<AtomicU64>,
}

struct ExecutedTxMailbox {
    receiver: mpsc::Receiver<Arc<LocallyExecutedTransaction>>,
    weak_sender: mpsc::WeakSender<Arc<LocallyExecutedTransaction>>,
}

/// Scrape-time Prometheus collector for the validator executed-transaction
/// mailbox occupancy and dispatcher sequence lag.
///
/// Holding a `WeakSender` keeps shutdown semantics intact while reporting live
/// occupancy and sequence lag even when the dispatcher task is stalled.
struct ExecutedTxQueueCollector {
    mailbox_sender: mpsc::WeakSender<Arc<LocallyExecutedTransaction>>,
    drained_seq: Arc<AtomicU64>,
    next_executed_tx_seq: Arc<AtomicU64>,
    mailbox_len: prometheus::IntGauge,
    dispatcher_lag: prometheus::IntGauge,
}

impl ExecutedTxQueueCollector {
    fn new(
        mailbox_sender: mpsc::WeakSender<Arc<LocallyExecutedTransaction>>,
        drained_seq: Arc<AtomicU64>,
        next_executed_tx_seq: Arc<AtomicU64>,
    ) -> Self {
        Self {
            mailbox_sender,
            drained_seq,
            next_executed_tx_seq,
            mailbox_len: prometheus::IntGauge::new(
                "subscription_executed_tx_mailbox_len",
                "Current number of locally executed transactions buffered in the subscription service mailbox.",
            )
            .unwrap(),
            dispatcher_lag: prometheus::IntGauge::new(
                "subscription_executed_tx_dispatcher_lag",
                "Sequence lag between the executed-transaction publisher's drained sequence and the subscription dispatcher's next expected sequence.",
            )
            .unwrap(),
        }
    }
}

impl prometheus::core::Collector for ExecutedTxQueueCollector {
    fn desc(&self) -> Vec<&prometheus::core::Desc> {
        let mut descs = self.mailbox_len.desc();
        descs.extend(self.dispatcher_lag.desc());
        descs
    }

    fn collect(&self) -> Vec<prometheus::proto::MetricFamily> {
        let mailbox_len = self.mailbox_sender.upgrade().map_or(0, |sender| {
            sender.max_capacity().saturating_sub(sender.capacity())
        });
        self.mailbox_len.set(mailbox_len as i64);

        let lag = self
            .drained_seq
            .load(Ordering::Acquire)
            .saturating_sub(self.next_executed_tx_seq.load(Ordering::Acquire));
        self.dispatcher_lag.set(lag as i64);

        let mut families = self.mailbox_len.collect();
        families.extend(self.dispatcher_lag.collect());
        families
    }
}

enum ShardMsg {
    /// A checkpoint plus its pre-extracted dimension keys.
    Checkpoint(SubscriptionCheckpoint, Arc<matcher::CheckpointKeys>),
    /// One locally executed transaction plus its pre-extracted dimension keys.
    ExecutedTransaction(
        Arc<LocallyExecutedTransaction>,
        Arc<matcher::TransactionKeys>,
    ),
    /// Marks `tip.checkpoint` resolved on the per-transaction executed stream.
    /// When `complete` is false, any subscriber expecting `tip.checkpoint`
    /// (`min_checkpoint <= tip.checkpoint`) is dropped with `SourceGap`.
    ExecutedCheckpointComplete {
        tip: SubscriptionTip,
        next_untouched_checkpoint: u64,
        complete: bool,
    },
    /// An admitted checkpoint-driven subscriber.
    Register {
        spec: SubscriptionSpec,
        sender: SubscriberSender,
        guard: SubscriptionLifecycleGuard,
        needs_start_frame: bool,
    },
    /// An admitted validator per-transaction subscriber.
    RegisterExecuted {
        spec: SubscriptionSpec,
        sender: SubscriberSender,
        guard: SubscriptionLifecycleGuard,
        needs_start_frame: bool,
        entry: Option<matcher::ExecutedTxEntry>,
    },
    /// Drop every subscriber on this shard with the supplied bounded reason.
    Clear(SubscriptionTerminationReason),
    /// Drop per-transaction subscribers on this shard that have emitted a
    /// frame with `SourceGap`, and reset unstarted ones to await the next
    /// completed checkpoint, leaving checkpoint subscribers untouched.
    ClearExecuted,
}

/// One worker task owning a partition of the subscribers: it evaluates their
/// filters against pre-extracted keys and delivers their updates.
struct SubscriptionShard {
    mailbox: mpsc::Receiver<ShardMsg>,
    matcher: matcher::SubscriptionMatcher,
    /// Dedicated matcher for validator per-transaction `Transactions` and
    /// `Events` subscribers (remains empty on fullnodes).
    executed_matcher: matcher::ExecutedSubscriptionMatcher,
    /// Checkpoints a subscriber may go without any frame before a standalone
    /// watermark tick is delivered (see `RpcConfig::subscription_watermark_interval`).
    watermark_interval: u32,
}

impl SubscriptionShard {
    async fn run(mut self) {
        while let Some(msg) = self.mailbox.recv().await {
            self.handle_msg(msg);
        }
        self.matcher
            .clear(SubscriptionTerminationReason::ServiceShutdown);
        self.executed_matcher
            .clear(SubscriptionTerminationReason::ServiceShutdown);
    }

    fn handle_msg(&mut self, msg: ShardMsg) {
        match msg {
            ShardMsg::Register {
                spec,
                sender,
                guard,
                needs_start_frame,
            } => {
                self.matcher.insert(spec, sender, guard, needs_start_frame);
            }
            ShardMsg::RegisterExecuted {
                spec,
                sender,
                guard,
                needs_start_frame,
                entry,
            } => {
                self.executed_matcher
                    .insert(spec, sender, guard, needs_start_frame, entry);
            }
            ShardMsg::Checkpoint(checkpoint, keys) => {
                self.matcher
                    .dispatch_with_keys(&checkpoint, &keys, self.watermark_interval);
            }
            ShardMsg::ExecutedTransaction(tx, keys) => {
                self.executed_matcher.dispatch_transaction(&tx, &keys);
            }
            ShardMsg::ExecutedCheckpointComplete {
                tip,
                next_untouched_checkpoint,
                complete,
            } => {
                self.executed_matcher.dispatch_checkpoint_complete(
                    tip,
                    next_untouched_checkpoint,
                    self.watermark_interval,
                    complete,
                );
            }
            ShardMsg::Clear(reason) => {
                self.matcher.clear(reason);
                self.executed_matcher.clear(reason);
            }
            ShardMsg::ClearExecuted => {
                self.executed_matcher.clear_started();
            }
        }
    }

    /// Synchronously process every message already in the mailbox: a
    /// test-only stand-in for the spawned `run` loop that keeps the actor
    /// tests deterministic.
    #[cfg(test)]
    fn drain(&mut self) {
        while let Ok(msg) = self.mailbox.try_recv() {
            self.handle_msg(msg);
        }
    }
}

/// Sends `msg` to a shard without consuming Tokio coop budget when the shard
/// mailbox has capacity, falling back to an async wait under backpressure.
async fn send_to_shard(shard: &mpsc::Sender<ShardMsg>, msg: ShardMsg) {
    if let Err(err) = shard.try_send(msg) {
        shard
            .send(err.into_inner())
            .await
            .expect("subscription shard terminated unexpectedly");
    }
}

/// Receives the next locally executed transaction when per-tx mode is active,
/// or stays pending forever when `mailbox` is `None`. Cancel-safe.
async fn recv_executed_tx(
    mailbox: &mut Option<mpsc::Receiver<Arc<LocallyExecutedTransaction>>>,
) -> Option<Arc<LocallyExecutedTransaction>> {
    match mailbox {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

pub struct SubscriptionService {
    // Broadcast receiver for the checkpoints this service streams: certified
    // checkpoints published by the Checkpoint Executor, or locally built ones
    // published by a validator's checkpoint builder.
    //
    // Publishers send non-blocking, so a slow service can fall behind and
    // observe `RecvError::Lagged`; checkpoints delivered between lags arrive
    // in-order.
    checkpoint_mailbox: CheckpointMailbox,
    /// Per-transaction executed stream fed by `AuthorityState` on validators.
    /// `None` on fullnodes, where all three subscription kinds read checkpoints.
    executed_tx_mailbox: Option<mpsc::Receiver<Arc<LocallyExecutedTransaction>>>,
    admission_mailbox: mpsc::UnboundedReceiver<SubscriptionRequest>,
    /// Registration targets: one mailbox per shard task, each owning a
    /// partition of the subscribers.
    shards: Vec<mpsc::Sender<ShardMsg>>,
    /// Per-shard resident count of validator per-transaction subscribers,
    /// allowing the dispatcher to skip shards with zero per-transaction
    /// subscribers during transaction fan-out, completion, and clear.
    shard_executed_counts: Vec<Arc<AtomicUsize>>,
    /// Rotating tie-break cursor for shards with equal free mailbox capacity.
    next_shard: usize,
    /// Subscriber counts per key space, shared with the shards; its
    /// `total_tx_and_event` counter is also shared with
    /// `LocallyExecutedTransactionPublisher` on validators.
    counters: Arc<SubscriberCounts>,

    // When set, delivery of a checkpoint waits until the index has committed
    // it (see [`IndexedCheckpointFn`]). `None` preserves the immediate-delivery
    // behavior used with the legacy synchronously-committed index.
    indexed_checkpoint: Option<IndexedCheckpointFn>,

    /// Latest checkpoint already moved past (seeded at startup, or set once a
    /// checkpoint clears the index gate). Cleared on broadcast lag until the
    /// next checkpoint re-establishes sequence continuity.
    last_checkpoint: Option<SubscriptionTip>,
    /// The highest checkpoint delivered, published as the Streams group's height: a subscription
    /// registered once it reaches a floor starts at or above the floor. Unlike `last_checkpoint`,
    /// a lag does not clear it, and the next checkpoint delivered after a lag is above it.
    delivered_height: watch::Sender<GroupHeight>,
    /// Next expected `LocallyExecutedTransaction::sequence_number` on
    /// `executed_tx_mailbox`.
    next_executed_tx_seq: u64,
    /// Shared mirror of `next_executed_tx_seq` read by `ExecutedTxQueueCollector`.
    next_executed_tx_seq_metric: Arc<AtomicU64>,
    /// Lowest checkpoint for which no transaction has reached the publish
    /// decision in this process (or been pre-committed before startup). Shared
    /// with `LocallyExecutedTransactionPublisher` in a `SeqCst` Dekker pair.
    next_untouched_checkpoint: Arc<AtomicU64>,
    /// Next sequence number (`CommitQueue::head_seq`) past all slots drained
    /// out of `LocallyExecutedTransactionPublisher` (sent, dropped, or
    /// cancelled), stored with `Release` after `try_send`. Lets
    /// `flush_completed_tx_checkpoints` detect dropped tail slots even when no
    /// later transaction arrives.
    drained_seq: Arc<AtomicU64>,
    /// Latest checkpoint whose locally built summary has arrived AND whose
    /// executed transactions have all cleared `executed_tx_barrier`.
    completed_tx_tip: Option<SubscriptionTip>,
    /// Locally built checkpoints `(tip, expected_tx_count, barrier)` waiting
    /// for `next_executed_tx_seq` to reach `barrier`.
    pending_completed_checkpoints: VecDeque<(SubscriptionTip, usize, u64)>,
    /// Number of locally executed transactions received per checkpoint above
    /// `completed_tx_tip`, checked against `expected_tx_count` when each
    /// checkpoint's barrier clears so missing transactions never advance a
    /// subscriber's watermark silently.
    emitted_tx_count_by_checkpoint: BTreeMap<u64, usize>,
    /// Consecutive executed transactions handled without polling admission.
    consecutive_executed_txs: usize,
    /// When the last executed-transaction stream gap warning was logged.
    last_executed_gap_log: Option<Instant>,
    /// Executed-transaction stream gap warnings suppressed since the last one
    /// logged.
    suppressed_executed_gap_logs: u64,
    metrics: SubscriptionMetrics,
}
impl SubscriptionService {
    /// Builds a service that streams certified checkpoints, which the
    /// checkpoint executor publishes in sequence order without gaps.
    ///
    /// `None` defaults `watermark_interval` to 25 checkpoints,
    /// `max_subscribers` to 1024, and `shards` to the host's available
    /// parallelism, with a minimum of one shard.
    pub fn build(
        registry: &prometheus::Registry,
        indexed_checkpoint: Option<IndexedCheckpointFn>,
        watermark_interval: Option<u32>,
        max_subscribers: Option<usize>,
        shards: Option<u32>,
        initial_tip: Option<SubscriptionTip>,
    ) -> (
        broadcast::Sender<Arc<Checkpoint>>,
        SubscriptionServiceHandle,
    ) {
        let (checkpoint_sender, checkpoint_mailbox) = broadcast::channel(CHECKPOINT_MAILBOX_SIZE);
        let (handle, _, _, _) = Self::spawn(
            registry,
            CheckpointMailbox::Certified(checkpoint_mailbox),
            None,
            indexed_checkpoint,
            watermark_interval,
            max_subscribers,
            shards,
            initial_tip,
            None,
        );
        (checkpoint_sender, handle)
    }

    /// Builds a service for a validator's opt-in RPC server: checkpoint
    /// subscriptions stream locally built checkpoints before certification, and
    /// transaction and event subscriptions stream each transaction as soon as
    /// it executes, carrying checkpoint-boundary watermarks that advance as
    /// locally built checkpoints complete.
    ///
    /// `highest_committed_checkpoint` (the perpetual store's atomic committed
    /// watermark at startup) prevents per-transaction subscribers from entering
    /// at checkpoints whose outputs were already persisted before an unclean
    /// shutdown and therefore will not re-execute.
    ///
    /// Any sequence gap on the locally built checkpoint stream drops every
    /// subscriber; any sequence gap or incomplete checkpoint on the executed
    /// transaction stream drops affected transaction and event subscribers
    /// while keeping checkpoint subscribers running.
    ///
    /// The optional parameters default as in [`Self::build`].
    pub fn build_for_locally_built_checkpoints(
        registry: &prometheus::Registry,
        watermark_interval: Option<u32>,
        max_subscribers: Option<usize>,
        shards: Option<u32>,
        initial_tip: Option<SubscriptionTip>,
        highest_committed_checkpoint: Option<u64>,
    ) -> (ValidatorSubscriptionChannels, SubscriptionServiceHandle) {
        let (checkpoint_sender, checkpoint_mailbox) = broadcast::channel(CHECKPOINT_MAILBOX_SIZE);
        let (executed_tx_sender, executed_tx_receiver) =
            mpsc::channel(EXECUTED_TRANSACTION_MAILBOX_SIZE);
        let executed_tx_mailbox = ExecutedTxMailbox {
            receiver: executed_tx_receiver,
            weak_sender: executed_tx_sender.downgrade(),
        };
        let (handle, active_tx_and_event_subscribers, next_untouched_checkpoint, drained_seq) =
            Self::spawn(
                registry,
                CheckpointMailbox::LocallyBuilt(checkpoint_mailbox),
                Some(executed_tx_mailbox),
                None,
                watermark_interval,
                max_subscribers,
                shards,
                initial_tip,
                highest_committed_checkpoint,
            );
        (
            ValidatorSubscriptionChannels {
                checkpoint_sender,
                executed_tx_sender,
                active_tx_and_event_subscribers,
                next_untouched_checkpoint,
                drained_seq,
            },
            handle,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        registry: &prometheus::Registry,
        checkpoint_mailbox: CheckpointMailbox,
        executed_tx_mailbox: Option<ExecutedTxMailbox>,
        indexed_checkpoint: Option<IndexedCheckpointFn>,
        watermark_interval: Option<u32>,
        max_subscribers: Option<usize>,
        shards: Option<u32>,
        initial_tip: Option<SubscriptionTip>,
        highest_committed_checkpoint: Option<u64>,
    ) -> (
        SubscriptionServiceHandle,
        Arc<AtomicUsize>,
        Arc<AtomicU64>,
        Arc<AtomicU64>,
    ) {
        let metrics = SubscriptionMetrics::new(registry);
        let max_subscribers = max_subscribers.unwrap_or(DEFAULT_MAX_SUBSCRIBERS);
        let (admission_sender, admission_mailbox) = subscription_admission_channel();
        let counters = Arc::new(SubscriberCounts::new(max_subscribers));
        let active_tx_and_event_subscribers = Arc::clone(&counters.total_tx_and_event);
        let per_tx_mode = matches!(checkpoint_mailbox, CheckpointMailbox::LocallyBuilt(_));
        let watermark_interval = watermark_interval
            .unwrap_or(DEFAULT_WATERMARK_INTERVAL)
            .max(1);
        let shards = shards.unwrap_or_else(default_shards).max(1);
        let shard_mailbox_size = if per_tx_mode {
            PER_TX_SHARD_MAILBOX_SIZE
        } else {
            SHARD_MAILBOX_SIZE
        };
        let mut shard_senders = Vec::with_capacity(shards as usize);
        let mut shard_executed_counts = Vec::with_capacity(shards as usize);
        for _ in 0..shards {
            let (sender, shard_mailbox) = mpsc::channel(shard_mailbox_size);
            tokio::spawn(
                SubscriptionShard {
                    mailbox: shard_mailbox,
                    matcher: matcher::SubscriptionMatcher::default(),
                    executed_matcher: matcher::ExecutedSubscriptionMatcher::default(),
                    watermark_interval,
                }
                .run(),
            );
            shard_senders.push(sender);
            shard_executed_counts.push(Arc::new(AtomicUsize::new(0)));
        }

        let last_checkpoint = initial_tip.filter(|tip| {
            indexed_checkpoint
                .as_ref()
                .is_none_or(|indexed| indexed().is_some_and(|hi| hi >= tip.checkpoint))
        });
        let completed_tx_tip = per_tx_mode.then_some(last_checkpoint).flatten();
        let delivered_height = watch::Sender::new(
            last_checkpoint.map_or(GroupHeight::NotReady(NotReadyCause::Starting), |tip| {
                GroupHeight::Ready(tip.checkpoint)
            }),
        );
        let handle = SubscriptionServiceHandle {
            admission_sender,
            counters: Arc::clone(&counters),
            metrics: metrics.clone(),
            delivered_height: delivered_height.subscribe(),
        };
        let initial_untouched = highest_committed_checkpoint.map_or(0, |cp| cp.saturating_add(1));
        let next_untouched_checkpoint = Arc::new(AtomicU64::new(initial_untouched));
        let drained_seq = Arc::new(AtomicU64::new(0));
        let next_executed_tx_seq_metric = Arc::new(AtomicU64::new(0));
        let executed_tx_mailbox = executed_tx_mailbox.map(|mailbox| {
            metrics
                .executed_tx_gaps_total
                .with_label_values(&["sequence_break"]);
            metrics
                .executed_tx_gaps_total
                .with_label_values(&["tail_drop"]);
            registry
                .register(Box::new(ExecutedTxQueueCollector::new(
                    mailbox.weak_sender,
                    Arc::clone(&drained_seq),
                    Arc::clone(&next_executed_tx_seq_metric),
                )))
                .unwrap();
            mailbox.receiver
        });

        tokio::spawn(
            Self {
                checkpoint_mailbox,
                executed_tx_mailbox,
                admission_mailbox,
                shards: shard_senders,
                shard_executed_counts,
                next_shard: 0,
                counters,
                indexed_checkpoint,
                last_checkpoint,
                delivered_height,
                next_executed_tx_seq: 0,
                next_executed_tx_seq_metric,
                next_untouched_checkpoint: Arc::clone(&next_untouched_checkpoint),
                drained_seq: Arc::clone(&drained_seq),
                completed_tx_tip,
                pending_completed_checkpoints: VecDeque::new(),
                emitted_tx_count_by_checkpoint: BTreeMap::new(),
                consecutive_executed_txs: 0,
                last_executed_gap_log: None,
                suppressed_executed_gap_logs: 0,
                metrics,
            }
            .start(),
        );

        (
            handle,
            active_tx_and_event_subscribers,
            next_untouched_checkpoint,
            drained_seq,
        )
    }

    fn is_per_tx_mode(&self) -> bool {
        matches!(self.checkpoint_mailbox, CheckpointMailbox::LocallyBuilt(_))
    }

    fn set_next_executed_tx_seq(&mut self, seq: u64) {
        self.next_executed_tx_seq = seq;
        self.next_executed_tx_seq_metric
            .store(seq, Ordering::Release);
    }

    /// Rate-limits executed-transaction stream gap warnings to one per
    /// [`EXECUTED_GAP_LOG_INTERVAL`]. Returns the number of warnings
    /// suppressed since the last one logged when a warning should be logged
    /// now, or `None` (counting this one as suppressed) otherwise.
    fn take_executed_gap_log_suppressed(&mut self) -> Option<u64> {
        if self
            .last_executed_gap_log
            .is_none_or(|logged| logged.elapsed() >= EXECUTED_GAP_LOG_INTERVAL)
        {
            self.last_executed_gap_log = Some(Instant::now());
            Some(std::mem::take(&mut self.suppressed_executed_gap_logs))
        } else {
            self.suppressed_executed_gap_logs += 1;
            None
        }
    }

    async fn start(mut self) {
        let mut admission_state = AdmissionState::Accepting;
        loop {
            // After a burst of executed transactions, give any waiting
            // admission one non-blocking turn before polling executed
            // transactions again so sustained TPS cannot starve new
            // subscribers.
            if self.consecutive_executed_txs >= EXECUTED_TX_TURN_LIMIT {
                self.consecutive_executed_txs = 0;
                match &mut admission_state {
                    AdmissionState::Accepting => match self.admission_mailbox.try_recv() {
                        Ok(request) => {
                            admission_state = self.admit_ready_requests(request);
                            continue;
                        }
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            admission_state = AdmissionState::Closed;
                        }
                        Err(mpsc::error::TryRecvError::Empty) => {}
                    },
                    AdmissionState::WaitingForShard(request) => {
                        if request.response_sender.is_closed() {
                            admission_state = AdmissionState::Accepting;
                            continue;
                        }
                        if let Some((shard, permit)) = self.try_reserve_least_backlogged_shard() {
                            let AdmissionState::WaitingForShard(request) = admission_state else {
                                unreachable!("shard capacity requires a waiting admission");
                            };
                            self.complete_admission(shard, permit, request);
                            admission_state = AdmissionState::Accepting;
                            continue;
                        }
                    }
                    AdmissionState::Closed => {}
                }
            }

            let event = match &mut admission_state {
                AdmissionState::Accepting => {
                    tokio::select! {
                        biased;

                        // Checkpoints arrive at ~4–5/s and advance watermarks
                        // (and keep the broadcast channel from lagging); poll
                        // them ahead of executed transactions.
                        result = self.checkpoint_mailbox.recv() => {
                            SubscriptionServiceEvent::Checkpoint(result)
                        },
                        tx = recv_executed_tx(&mut self.executed_tx_mailbox) => {
                            SubscriptionServiceEvent::ExecutedTransaction(tx)
                        },
                        request = self.admission_mailbox.recv() => {
                            match request {
                                Some(request) => {
                                    SubscriptionServiceEvent::AdmissionRequest(request)
                                }
                                None => SubscriptionServiceEvent::AdmissionClosed,
                            }
                        },
                    }
                }
                AdmissionState::WaitingForShard(request) => {
                    let shards: Vec<_> = (0..self.shards.len())
                        .map(|offset| {
                            let shard = (self.next_shard + offset) % self.shards.len();
                            (shard, self.shards[shard].clone())
                        })
                        .collect();

                    tokio::select! {
                        biased;

                        result = self.checkpoint_mailbox.recv() => {
                            SubscriptionServiceEvent::Checkpoint(result)
                        },
                        tx = recv_executed_tx(&mut self.executed_tx_mailbox) => {
                            SubscriptionServiceEvent::ExecutedTransaction(tx)
                        },
                        _ = request.response_sender.closed() => {
                            SubscriptionServiceEvent::AdmissionCanceled
                        },
                        (shard, permit) = Self::reserve_first_available_shard(shards) => {
                            SubscriptionServiceEvent::ShardCapacity { shard, permit }
                        },
                    }
                }
                AdmissionState::Closed => {
                    tokio::select! {
                        biased;

                        result = self.checkpoint_mailbox.recv() => {
                            SubscriptionServiceEvent::Checkpoint(result)
                        },
                        tx = recv_executed_tx(&mut self.executed_tx_mailbox) => {
                            SubscriptionServiceEvent::ExecutedTransaction(tx)
                        },
                    }
                }
            };

            match event {
                SubscriptionServiceEvent::ExecutedTransaction(Some(tx)) => {
                    self.consecutive_executed_txs += 1;
                    self.handle_executed_transaction(tx).await;
                }
                SubscriptionServiceEvent::Checkpoint(Ok(checkpoint)) => {
                    self.handle_checkpoint(checkpoint).await;
                }
                SubscriptionServiceEvent::Checkpoint(Err(broadcast::error::RecvError::Lagged(
                    skipped,
                ))) => {
                    self.handle_lag(skipped).await;
                }
                // Once either publisher drops its sender, terminate the event
                // loop and shut down all subscribers cleanly.
                SubscriptionServiceEvent::ExecutedTransaction(None)
                | SubscriptionServiceEvent::Checkpoint(Err(broadcast::error::RecvError::Closed)) => {
                    break;
                }
                SubscriptionServiceEvent::AdmissionRequest(request) => {
                    self.consecutive_executed_txs = 0;
                    admission_state = self.admit_ready_requests(request);
                }
                SubscriptionServiceEvent::AdmissionClosed => {
                    self.consecutive_executed_txs = 0;
                    // Established subscribers remain live until the checkpoint
                    // source closes.
                    admission_state = AdmissionState::Closed;
                }
                SubscriptionServiceEvent::ShardCapacity { shard, permit } => {
                    self.consecutive_executed_txs = 0;
                    let AdmissionState::WaitingForShard(request) = admission_state else {
                        unreachable!("shard capacity requires a waiting admission");
                    };
                    self.complete_admission(shard, permit, request);
                    admission_state = AdmissionState::Accepting;
                }
                SubscriptionServiceEvent::AdmissionCanceled => {
                    self.consecutive_executed_txs = 0;
                    let AdmissionState::WaitingForShard(_) = admission_state else {
                        unreachable!("admission cancellation requires a waiting admission");
                    };
                    admission_state = AdmissionState::Accepting;
                }
            }
        }

        for shard in &self.shards {
            send_to_shard(
                shard,
                ShardMsg::Clear(SubscriptionTerminationReason::ServiceShutdown),
            )
            .await;
        }

        info!("RPC Subscription Services ended");
    }

    async fn handle_executed_transaction(&mut self, tx: Arc<LocallyExecutedTransaction>) {
        if tx.sequence_number != self.next_executed_tx_seq {
            self.metrics
                .executed_tx_gaps_total
                .with_label_values(&["sequence_break"])
                .inc();
            if let Some(suppressed) = self.take_executed_gap_log_suppressed() {
                warn!(
                    expected = self.next_executed_tx_seq,
                    received = tx.sequence_number,
                    checkpoint = tx.checkpoint,
                    suppressed,
                    "locally executed transaction stream broke sequence; \
                     dropping started transaction and event subscriptions"
                );
            }
            self.clear_tx_and_event_subscribers().await;
            self.pending_completed_checkpoints.clear();
            self.emitted_tx_count_by_checkpoint.clear();
            self.completed_tx_tip = None;

            // Fast-forward past buffered transactions in `executed_tx_mailbox`:
            // every started subscriber was dropped above, and remaining
            // unstarted subscribers have `entry == None` until a later
            // checkpoint completes, so fanning out stale buffered transactions
            // would do useless work and drag recovery through older gaps.
            let mut latest_seq = tx.sequence_number;
            if let Some(mailbox) = self.executed_tx_mailbox.as_mut() {
                for _ in 0..EXECUTED_TRANSACTION_MAILBOX_SIZE {
                    match mailbox.try_recv() {
                        Ok(next_tx) => {
                            latest_seq = latest_seq.max(next_tx.sequence_number);
                        }
                        Err(_) => break,
                    }
                }
            }
            self.set_next_executed_tx_seq(latest_seq + 1);
            return;
        }
        self.set_next_executed_tx_seq(tx.sequence_number + 1);
        *self
            .emitted_tx_count_by_checkpoint
            .entry(tx.checkpoint)
            .or_default() += 1;

        if self.counters.total_tx_and_event.load(Ordering::Relaxed) > 0 {
            let keys = Arc::new(matcher::extract_transaction_keys(
                &tx,
                self.counters.filtered_transactions.load(Ordering::Relaxed) > 0,
                self.counters.filtered_event.load(Ordering::Relaxed) > 0,
            ));
            for (idx, shard) in self.shards.iter().enumerate() {
                if self.shard_executed_counts[idx].load(Ordering::Relaxed) == 0 {
                    continue;
                }
                send_to_shard(
                    shard,
                    ShardMsg::ExecutedTransaction(Arc::clone(&tx), Arc::clone(&keys)),
                )
                .await;
            }
        }

        self.flush_completed_tx_checkpoints().await;
    }

    async fn flush_completed_tx_checkpoints(&mut self) {
        while let Some(&(tip, expected_tx_count, barrier)) =
            self.pending_completed_checkpoints.front()
        {
            if self.next_executed_tx_seq < barrier {
                // Once the publisher has drained past `barrier` (`Release`
                // after `try_send`), any surviving transaction below `barrier`
                // is already queued in `executed_tx_mailbox`. If the mailbox is
                // non-empty, return to `select!` so queued transactions drain
                // under `EXECUTED_TX_TURN_LIMIT`; if it is empty (and open),
                // every remaining slot up to `drained` was dropped/cancelled
                // and will never arrive.
                let drained = self.drained_seq.load(Ordering::Acquire);
                let tail_dropped = drained >= barrier
                    && self
                        .executed_tx_mailbox
                        .as_ref()
                        .is_some_and(|rx| rx.is_empty() && !rx.is_closed());
                if !tail_dropped {
                    break;
                }
                self.metrics
                    .executed_tx_gaps_total
                    .with_label_values(&["tail_drop"])
                    .inc();
                if let Some(suppressed) = self.take_executed_gap_log_suppressed() {
                    warn!(
                        expected = self.next_executed_tx_seq,
                        drained,
                        barrier,
                        checkpoint = tip.checkpoint,
                        suppressed,
                        "locally executed transaction stream dropped tail slots \
                         before checkpoint completion; dropping started \
                         transaction and event subscriptions"
                    );
                }
                self.clear_tx_and_event_subscribers().await;
                self.set_next_executed_tx_seq(drained);
                self.emitted_tx_count_by_checkpoint.clear();
            }
            self.pending_completed_checkpoints.pop_front();
            let emitted = self
                .emitted_tx_count_by_checkpoint
                .remove(&tip.checkpoint)
                .unwrap_or(0);
            // Prune counts for any older checkpoints that were skipped before
            // a gap or restart so the map stays bounded by in-flight checkpoints.
            self.emitted_tx_count_by_checkpoint
                .retain(|&cp, _| cp > tip.checkpoint);
            let complete = emitted == expected_tx_count;
            self.completed_tx_tip = Some(tip);
            let next_untouched_checkpoint =
                (tip.checkpoint + 1).max(self.next_untouched_checkpoint.load(Ordering::SeqCst));
            for (idx, shard) in self.shards.iter().enumerate() {
                if self.shard_executed_counts[idx].load(Ordering::Relaxed) == 0 {
                    continue;
                }
                send_to_shard(
                    shard,
                    ShardMsg::ExecutedCheckpointComplete {
                        tip,
                        next_untouched_checkpoint,
                        complete,
                    },
                )
                .await;
            }
            self.delivered_height.send_if_modified(|height| {
                let next = match *height {
                    GroupHeight::Ready(cur) => GroupHeight::Ready(cur.max(tip.checkpoint)),
                    GroupHeight::NotReady(_) => GroupHeight::Ready(tip.checkpoint),
                };
                let modified = *height != next;
                *height = next;
                modified
            });
        }
    }

    async fn handle_checkpoint(&mut self, checkpoint: SubscriptionCheckpoint) {
        let summary = checkpoint.summary();
        let sequence_number = summary.sequence_number;
        let tip = SubscriptionTip::from_summary(summary);

        // Check that we received checkpoints in-order. The broadcast stream
        // preserves send order, and any gap surfaces separately as `Lagged`
        // (see `handle_lag`), so reaching here out-of-order indicates a
        // publisher bug. A locally built stream may also skip ahead (see
        // `build_for_locally_built_checkpoints`), and runs on a validator,
        // which must not abort over a streaming bug: any break in it drops
        // the subscribers instead of panicking.
        if let Some(last) = self.last_checkpoint {
            let expected_sequence_number = last.checkpoint + 1;
            if expected_sequence_number != sequence_number {
                match checkpoint {
                    SubscriptionCheckpoint::LocallyBuilt(_) => {
                        warn!(
                            expected = expected_sequence_number,
                            received = sequence_number,
                            "locally built checkpoint stream broke sequence; \
                         dropping all in-progress subscriptions"
                        );
                        self.clear_subscribers(SubscriptionTerminationReason::SourceGap)
                            .await;
                        self.pending_completed_checkpoints.clear();
                        self.emitted_tx_count_by_checkpoint.clear();
                        self.completed_tx_tip = None;
                    }
                    SubscriptionCheckpoint::Certified(_) => panic!(
                        "recieved checkpoint out-of-order. expected checkpoint {}, recieved {}",
                        expected_sequence_number, sequence_number
                    ),
                }
            }
        }

        // Update the metric marking the latest checkpoint we've seen
        self.metrics
            .last_recieved_checkpoint
            .set(sequence_number as i64);

        // Hold the checkpoint back until the index has committed it, so a
        // client that observes this checkpoint can immediately read its
        // indexed state. No-op unless an index gate was configured.
        self.wait_until_indexed(sequence_number).await;

        // Record the boundary once the checkpoint has cleared the index gate
        // so subscribers admitted afterward immediately receive its start
        // frame, even when no subscribers were active for this checkpoint.
        self.last_checkpoint = Some(tip);
        let per_tx_mode = self.is_per_tx_mode();
        // In checkpoint-only mode, `delivered_height` advances as soon as the checkpoint clears
        // the index gate. In per-tx mode (validators), `flush_completed_tx_checkpoints` advances
        // `delivered_height` only after `completed_tx_tip` reaches `tip`, so an opted-in
        // `SubscribeTransactions` / `SubscribeEvents` caller is never admitted ahead of its
        // completed transaction stream.
        if !per_tx_mode {
            self.delivered_height
                .send_replace(GroupHeight::Ready(sequence_number));
        }
        let has_checkpoint_receivers = if per_tx_mode {
            self.counters.total_checkpoints.load(Ordering::Relaxed) > 0
        } else {
            self.counters.total.load(Ordering::Relaxed) > 0
        };
        if has_checkpoint_receivers {
            // Extract the checkpoint's dimension keys once, only for the key
            // spaces with at least one filtered subscriber, then fan the
            // checkpoint out to every shard. The bounded sends give backpressure:
            // one slow shard stalls the dispatcher, which lags the broadcast
            // receiver and tears everything down (see `handle_lag`).
            let (tx_space, event_space) = if per_tx_mode {
                (
                    self.counters.filtered_checkpoints.load(Ordering::Relaxed) > 0,
                    false,
                )
            } else {
                (
                    self.counters.filtered_tx.load(Ordering::Relaxed) > 0,
                    self.counters.filtered_event.load(Ordering::Relaxed) > 0,
                )
            };
            let keys = Arc::new(matcher::extract_checkpoint_keys(
                &checkpoint,
                tx_space,
                event_space,
            ));
            for shard in &self.shards {
                send_to_shard(
                    shard,
                    ShardMsg::Checkpoint(checkpoint.clone(), Arc::clone(&keys)),
                )
                .await;
            }
        }

        if per_tx_mode {
            let barrier = checkpoint.executed_tx_barrier().unwrap_or(0);
            self.pending_completed_checkpoints.push_back((
                tip,
                checkpoint.transactions().len(),
                barrier,
            ));
            self.flush_completed_tx_checkpoints().await;
        }
    }

    /// Block until the index has committed `sequence_number`, polling the
    /// configured [`IndexedCheckpointFn`]. Returns immediately when no gate is
    /// configured or the index is already caught up. Gives up after
    /// [`INDEX_WAIT_TIMEOUT`] -- a stalled indexer should not wedge delivery
    /// forever -- delivering a (possibly not-yet-indexed) checkpoint rather
    /// than stalling the stream.
    async fn wait_until_indexed(&self, sequence_number: u64) {
        let Some(indexed) = &self.indexed_checkpoint else {
            return;
        };

        if indexed().is_some_and(|hi| hi >= sequence_number) {
            return;
        }

        let wait_started = Instant::now();
        let deadline = wait_started + INDEX_WAIT_TIMEOUT;
        loop {
            sleep(INDEX_WAIT_POLL_INTERVAL).await;
            if indexed().is_some_and(|hi| hi >= sequence_number) {
                self.metrics
                    .index_wait_seconds
                    .observe(wait_started.elapsed().as_secs_f64());
                return;
            }
            if Instant::now() >= deadline {
                self.metrics.index_wait_timeouts_total.inc();
                self.metrics
                    .index_wait_seconds
                    .observe(wait_started.elapsed().as_secs_f64());
                warn!(
                    checkpoint = sequence_number,
                    "index did not catch up within {INDEX_WAIT_TIMEOUT:?}; \
                     delivering checkpoint anyway"
                );
                return;
            }
        }
    }

    /// Drop every in-progress subscription after the service fell behind the
    /// broadcast stream. Having missed `skipped` checkpoints we can no longer
    /// deliver an in-order, gap-free stream to any subscriber, and clients
    /// already tolerate connection breaks and reconnect, so tearing them all
    /// down is cheaper than trying to resynchronize each one.
    async fn handle_lag(&mut self, skipped: u64) {
        warn!(
            skipped,
            "subscription service lagged behind the checkpoint stream; \
             dropping all in-progress subscriptions"
        );
        self.clear_subscribers(SubscriptionTerminationReason::SourceLag)
            .await;
        // The next delivered checkpoint jumps ahead by `skipped`; reset the
        // in-order tracker so it is not mistaken for an out-of-order delivery.
        self.last_checkpoint = None;
        self.pending_completed_checkpoints.clear();
        self.emitted_tx_count_by_checkpoint.clear();
        self.completed_tx_tip = None;
        self.metrics.last_recieved_checkpoint.set(0);
    }

    /// Drop every in-progress subscription before the next checkpoint, which
    /// does not follow the last one delivered.
    async fn clear_subscribers(&mut self, reason: SubscriptionTerminationReason) {
        // Per-shard FIFO ordering guarantees no shard delivers a post-gap
        // checkpoint to a pre-gap subscriber: Clear is enqueued behind all
        // pre-gap checkpoints and ahead of all post-gap ones.
        for shard in &self.shards {
            send_to_shard(shard, ShardMsg::Clear(reason)).await;
        }
    }

    /// Drop transaction and event subscribers that have emitted a frame with
    /// `SourceGap`, and reset unstarted ones to await the next completed
    /// checkpoint after the gap, keeping checkpoint subscribers running across
    /// an executed-transaction stream gap.
    async fn clear_tx_and_event_subscribers(&mut self) {
        for (idx, shard) in self.shards.iter().enumerate() {
            if self.shard_executed_counts[idx].load(Ordering::Relaxed) == 0 {
                continue;
            }
            send_to_shard(shard, ShardMsg::ClearExecuted).await;
        }
    }
    fn try_reserve_least_backlogged_shard(&self) -> Option<(usize, mpsc::OwnedPermit<ShardMsg>)> {
        let mut selected_shard = None;
        let mut greatest_capacity = 0;

        for offset in 0..self.shards.len() {
            let shard = (self.next_shard + offset) % self.shards.len();
            let sender = &self.shards[shard];
            if sender.is_closed() {
                panic!("subscription shard terminated unexpectedly");
            }

            let capacity = sender.capacity();
            if selected_shard.is_none() || capacity > greatest_capacity {
                selected_shard = Some(shard);
                greatest_capacity = capacity;
            }
        }

        let shard = selected_shard.expect("subscription service requires at least one shard");
        match self.shards[shard].clone().try_reserve_owned() {
            Ok(permit) => Some((shard, permit)),
            Err(mpsc::error::TrySendError::Full(_)) => None,
            Err(mpsc::error::TrySendError::Closed(_)) => {
                panic!("subscription shard terminated unexpectedly")
            }
        }
    }

    async fn reserve_first_available_shard(
        shards: Vec<(usize, mpsc::Sender<ShardMsg>)>,
    ) -> (usize, mpsc::OwnedPermit<ShardMsg>) {
        assert!(
            !shards.is_empty(),
            "subscription service requires at least one shard"
        );
        for (_, sender) in &shards {
            if sender.is_closed() {
                panic!("subscription shard terminated unexpectedly");
            }
        }

        let mut reservations = FuturesUnordered::new();
        for (shard, sender) in shards {
            reservations.push(async move { (shard, sender.reserve_owned().await) });
        }

        match reservations
            .next()
            .await
            .expect("subscription service requires at least one shard")
        {
            (shard, Ok(permit)) => (shard, permit),
            (_, Err(_)) => panic!("subscription shard terminated unexpectedly"),
        }
    }

    fn complete_admission(
        &mut self,
        shard: usize,
        permit: mpsc::OwnedPermit<ShardMsg>,
        request: SubscriptionRequest,
    ) {
        if request.response_sender.is_closed() {
            trace!("failed to register new subscriber: request was cancelled");
            return;
        }

        let is_per_tx_sub = self.is_per_tx_mode()
            && matches!(
                request.spec.kind,
                SubscriptionKind::Transactions | SubscriptionKind::Events
            );
        let channel_size = if is_per_tx_sub {
            PER_TX_SUBSCRIPTION_CHANNEL_SIZE
        } else {
            SUBSCRIPTION_CHANNEL_SIZE
        };
        let (sender, receiver) = subscriber_channel(channel_size);
        let mut needs_start_frame = request.spec.needs_start_frame();
        if is_per_tx_sub {
            // Dekker step 1 (SeqCst): publish active subscriber count before
            // loading `next_untouched_checkpoint`, pairing with
            // `LocallyExecutedTransactionPublisher::should_publish`.
            self.counters
                .total_tx_and_event
                .fetch_add(1, Ordering::SeqCst);
        }
        let (start_tip, executed_entry) = if is_per_tx_sub {
            let untouched = self.next_untouched_checkpoint.load(Ordering::SeqCst);
            match self.completed_tx_tip {
                Some(tip) => {
                    let min_checkpoint = (tip.checkpoint + 1).max(untouched);
                    let start_tip = (min_checkpoint == tip.checkpoint + 1).then_some(tip);
                    (
                        start_tip,
                        Some(matcher::ExecutedTxEntry {
                            min_checkpoint,
                            last_completed_tip: tip,
                        }),
                    )
                }
                None => (None, None),
            }
        } else {
            (
                needs_start_frame.then_some(self.last_checkpoint).flatten(),
                None,
            )
        };
        if let Some(tip) = start_tip {
            sender
                .try_send(SubscriptionUpdate::WatermarkTick {
                    checkpoint: tip.checkpoint,
                    tx_hi: tip.network_total_transactions,
                })
                .expect("fresh subscription channel has capacity for the initial frame");
            needs_start_frame = false;
        }
        if request.response_sender.send(receiver).is_err() {
            if is_per_tx_sub {
                self.counters
                    .total_tx_and_event
                    .fetch_sub(1, Ordering::SeqCst);
            }
            trace!("failed to register new subscriber: request was cancelled");
            return;
        }

        trace!("successfully registered new subscriber");
        let kind = request.spec.kind;
        let filtered = request.spec.query.is_some();
        let shard_executed = is_per_tx_sub.then(|| {
            let shard_count = Arc::clone(&self.shard_executed_counts[shard]);
            shard_count.fetch_add(1, Ordering::Relaxed);
            shard_count
        });
        let guard = SubscriptionLifecycleGuard::new(
            kind,
            filtered,
            request.reservation,
            &self.metrics,
            shard_executed,
            &sender,
        );
        let msg = if is_per_tx_sub {
            ShardMsg::RegisterExecuted {
                spec: request.spec,
                sender,
                guard,
                needs_start_frame,
                entry: executed_entry,
            }
        } else {
            ShardMsg::Register {
                spec: request.spec,
                sender,
                guard,
                needs_start_frame,
            }
        };
        permit.send(msg);
        self.next_shard = (shard + 1) % self.shards.len();
    }

    fn try_admit(&mut self, request: SubscriptionRequest) -> AdmissionState {
        if request.response_sender.is_closed() {
            trace!("failed to register new subscriber: request was cancelled");
            return AdmissionState::Accepting;
        }

        let Some((shard, permit)) = self.try_reserve_least_backlogged_shard() else {
            trace!("waiting for a subscription shard to have capacity");
            return AdmissionState::WaitingForShard(request);
        };

        self.complete_admission(shard, permit, request);
        AdmissionState::Accepting
    }

    fn admit_ready_requests(&mut self, first_request: SubscriptionRequest) -> AdmissionState {
        let mut request = first_request;
        let mut remaining_attempts = ADMISSION_TURN_LIMIT;

        loop {
            match self.try_admit(request) {
                AdmissionState::Accepting => {}
                state => return state,
            }

            remaining_attempts -= 1;
            if remaining_attempts == 0 {
                return AdmissionState::Accepting;
            }

            request = match self.admission_mailbox.try_recv() {
                Ok(request) => request,
                Err(mpsc::error::TryRecvError::Empty) => {
                    return AdmissionState::Accepting;
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    return AdmissionState::Closed;
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use move_core_types::account_address::AccountAddress;
    use move_core_types::identifier::Identifier;
    use move_core_types::language_storage::StructTag;
    use sui_rpc::proto::sui::rpc::v2 as proto;
    use sui_types::base_types::ObjectID;
    use sui_types::base_types::SuiAddress;
    use sui_types::event::Event;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use crate::ledger_history::filter::event_filter_to_query;
    use crate::ledger_history::filter::transaction_filter_to_query;

    use super::*;

    /// An unspawned dispatcher plus its shards, driven synchronously via
    /// [`drain`] so the actor tests are fully deterministic.
    fn test_service(shard_count: usize) -> (SubscriptionService, Vec<SubscriptionShard>) {
        test_service_with(shard_count, 25, None)
    }

    fn test_service_with(
        shard_count: usize,
        watermark_interval: u32,
        indexed_checkpoint: Option<IndexedCheckpointFn>,
    ) -> (SubscriptionService, Vec<SubscriptionShard>) {
        let (service, _checkpoint_sender, _request_sender, shards) = actor_service_with(
            shard_count,
            watermark_interval,
            indexed_checkpoint,
            16,
            DEFAULT_MAX_SUBSCRIBERS,
        );
        (service, shards)
    }

    fn actor_service_with(
        shard_count: usize,
        watermark_interval: u32,
        indexed_checkpoint: Option<IndexedCheckpointFn>,
        checkpoint_capacity: usize,
        max_subscribers: usize,
    ) -> (
        SubscriptionService,
        broadcast::Sender<Arc<Checkpoint>>,
        mpsc::UnboundedSender<SubscriptionRequest>,
        Vec<SubscriptionShard>,
    ) {
        let (checkpoint_sender, checkpoint_mailbox) = broadcast::channel(checkpoint_capacity);
        let (request_sender, admission_mailbox) = subscription_admission_channel();
        let metrics = SubscriptionMetrics::new(&prometheus::Registry::new());
        let counters = Arc::new(SubscriberCounts::new(max_subscribers));

        let mut shard_senders = Vec::with_capacity(shard_count);
        let mut shards = Vec::with_capacity(shard_count);
        let mut shard_executed_counts = Vec::with_capacity(shard_count);
        for _ in 0..shard_count {
            let (sender, shard_mailbox) = mpsc::channel(SHARD_MAILBOX_SIZE);
            shard_senders.push(sender);
            shard_executed_counts.push(Arc::new(AtomicUsize::new(0)));
            shards.push(SubscriptionShard {
                mailbox: shard_mailbox,
                matcher: matcher::SubscriptionMatcher::default(),
                executed_matcher: matcher::ExecutedSubscriptionMatcher::default(),
                watermark_interval,
            });
        }

        let service = SubscriptionService {
            checkpoint_mailbox: CheckpointMailbox::Certified(checkpoint_mailbox),
            executed_tx_mailbox: None,
            admission_mailbox,
            shards: shard_senders,
            shard_executed_counts,
            next_shard: 0,
            counters,
            indexed_checkpoint,
            last_checkpoint: None,
            delivered_height: watch::Sender::new(GroupHeight::NotReady(NotReadyCause::Starting)),
            next_executed_tx_seq: 0,
            next_executed_tx_seq_metric: Arc::new(AtomicU64::new(0)),
            next_untouched_checkpoint: Arc::new(AtomicU64::new(0)),
            drained_seq: Arc::new(AtomicU64::new(0)),
            completed_tx_tip: None,
            pending_completed_checkpoints: VecDeque::new(),
            emitted_tx_count_by_checkpoint: BTreeMap::new(),
            consecutive_executed_txs: 0,
            last_executed_gap_log: None,
            suppressed_executed_gap_logs: 0,
            metrics,
        };
        (service, checkpoint_sender, request_sender, shards)
    }

    fn checkpoint(sequence_number: u64) -> Arc<Checkpoint> {
        Arc::new(TestCheckpointBuilder::new(sequence_number).build_checkpoint())
    }

    fn locally_built_checkpoint(sequence_number: u64) -> SubscriptionCheckpoint {
        let checkpoint = TestCheckpointBuilder::new(sequence_number).build_checkpoint();
        Arc::new(LocallyBuiltCheckpoint {
            summary: checkpoint.summary.into_data(),
            contents: checkpoint.contents,
            transactions: checkpoint.transactions,
            object_set: checkpoint.object_set,
            executed_tx_barrier: None,
        })
        .into()
    }

    /// One checkpoint with one transaction per sender index, in order.
    fn checkpoint_with_senders(seq: u64, senders: &[u8]) -> Arc<Checkpoint> {
        let mut builder = TestCheckpointBuilder::new(seq);
        for &sender in senders {
            builder = builder.start_transaction(sender).finish_transaction();
        }
        Arc::new(builder.build_checkpoint())
    }

    /// One checkpoint where tx 0 carries no events and tx 1 carries two.
    fn checkpoint_with_events(seq: u64) -> Arc<Checkpoint> {
        let package = AccountAddress::random();
        let mut builder = TestCheckpointBuilder::new(seq);
        builder = builder.start_transaction(0).finish_transaction();
        builder = builder
            .start_transaction(1)
            .with_events(vec![
                sample_event(package, "EventA"),
                sample_event(package, "EventB"),
            ])
            .finish_transaction();
        Arc::new(builder.build_checkpoint())
    }

    fn addr(idx: u8) -> SuiAddress {
        TestCheckpointBuilder::derive_address(idx)
    }

    fn sender_query(address: SuiAddress, negated: bool) -> BitmapQuery {
        let mut sender = proto::SenderFilter::default();
        sender.address = Some(address.to_string());
        let mut literal = proto::TransactionLiteral::default();
        literal.predicate = Some(proto::transaction_literal::Predicate::Sender(sender));
        literal.negated = negated;
        let mut term = proto::TransactionTerm::default();
        term.literals = vec![literal];
        let mut filter = proto::TransactionFilter::default();
        filter.terms = vec![term];
        transaction_filter_to_query(&filter, 16).unwrap()
    }

    fn event_type_query(type_str: &str) -> BitmapQuery {
        let mut event_type = proto::EventTypeFilter::default();
        event_type.event_type = Some(type_str.to_owned());
        let mut literal = proto::EventLiteral::default();
        literal.predicate = Some(proto::event_literal::Predicate::EventType(event_type));
        let mut term = proto::EventTerm::default();
        term.literals = vec![literal];
        let mut filter = proto::EventFilter::default();
        filter.terms = vec![term];
        event_filter_to_query(&filter, 16).unwrap()
    }

    fn unfiltered() -> SubscriptionSpec {
        SubscriptionSpec {
            kind: SubscriptionKind::Checkpoints,
            query: None,
        }
    }

    fn all_transactions() -> SubscriptionSpec {
        SubscriptionSpec {
            kind: SubscriptionKind::Transactions,
            query: None,
        }
    }

    fn subscription_request(
        counters: &Arc<SubscriberCounts>,
        spec: SubscriptionSpec,
        response_sender: oneshot::Sender<SubscriptionReceiver>,
    ) -> SubscriptionRequest {
        let reservation = counters
            .try_reserve()
            .expect("test request requires subscriber capacity");
        SubscriptionRequest {
            spec,
            response_sender,
            reservation,
        }
    }

    /// Register a subscriber through the real admission path (cap check,
    /// gauge/space-counter increments, shard selection, and Register enqueue),
    /// returning the receiving half a client would hold, or `None` when the
    /// dispatcher rejected the registration.
    async fn register(
        service: &mut SubscriptionService,
        spec: SubscriptionSpec,
    ) -> Option<SubscriptionReceiver> {
        let reservation = service.counters.try_reserve()?;
        let (response_sender, response_receiver) = oneshot::channel();
        assert!(matches!(
            service.try_admit(SubscriptionRequest {
                spec,
                response_sender,
                reservation,
            }),
            AdmissionState::Accepting
        ));
        response_receiver.await.ok()
    }
    fn inflight_subscribers(metrics: &SubscriptionMetrics) -> i64 {
        ["checkpoint", "transaction", "event"]
            .into_iter()
            .flat_map(|kind| {
                ["true", "false"].into_iter().map(move |filtered| {
                    metrics
                        .inflight_subscribers
                        .with_label_values(&[kind, filtered])
                        .get()
                })
            })
            .sum()
    }

    fn terminations(
        metrics: &SubscriptionMetrics,
        kind: &'static str,
        reason: &'static str,
    ) -> u64 {
        metrics
            .terminations_total
            .with_label_values(&[kind, reason])
            .get()
    }

    /// Synchronously run every shard's pending mailbox messages.
    fn drain(shards: &mut [SubscriptionShard]) {
        for shard in shards {
            shard.drain();
        }
    }

    fn matched_sequence_number(update: SubscriptionUpdate) -> u64 {
        match update {
            SubscriptionUpdate::Matched(matched) => {
                assert!(matches!(matched.matches, SubscriptionMatches::Checkpoint));
                matched.checkpoint.summary().sequence_number
            }
            SubscriptionUpdate::ExecutedTransaction { .. } => {
                panic!("expected a matched checkpoint, got an executed transaction")
            }
            SubscriptionUpdate::WatermarkTick { .. } => {
                panic!("expected a matched checkpoint, got a watermark tick")
            }
        }
    }

    fn matched_transactions(update: SubscriptionUpdate) -> Vec<u32> {
        match update {
            SubscriptionUpdate::Matched(matched) => match matched.matches {
                SubscriptionMatches::Transactions(ranges) => ranges.into_iter().flatten().collect(),
                _ => panic!("expected transaction matches"),
            },
            SubscriptionUpdate::ExecutedTransaction { .. } => {
                panic!("expected a matched checkpoint, got an executed transaction")
            }
            SubscriptionUpdate::WatermarkTick { .. } => {
                panic!("expected a matched checkpoint, got a watermark tick")
            }
        }
    }

    #[test]
    fn subscriber_reservations_are_bounded_and_released() {
        let counters = Arc::new(SubscriberCounts::new(8));
        let attempted = Arc::new(std::sync::Barrier::new(65));
        let release = Arc::new(std::sync::Barrier::new(65));

        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(64);
            for _ in 0..64 {
                let counters = Arc::clone(&counters);
                let attempted = Arc::clone(&attempted);
                let release = Arc::clone(&release);
                handles.push(scope.spawn(move || {
                    let reservation = counters.try_reserve();
                    attempted.wait();
                    release.wait();
                    reservation.is_some()
                }));
            }

            attempted.wait();
            assert_eq!(counters.reserved(), 8);
            release.wait();

            let successful_reservations = handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|success| *success)
                .count();
            assert_eq!(successful_reservations, 8);
        });

        assert_eq!(counters.reserved(), 0);
    }

    #[tokio::test]
    async fn pending_request_reserves_final_subscriber_slot() {
        let counters = Arc::new(SubscriberCounts::new(3));
        let active_reservations = [
            counters.try_reserve().unwrap(),
            counters.try_reserve().unwrap(),
        ];
        let (admission_sender, mailbox) = subscription_admission_channel();
        let handle = SubscriptionServiceHandle {
            admission_sender,
            counters: Arc::clone(&counters),
            metrics: SubscriptionMetrics::new(&prometheus::Registry::new()),
            delivered_height: watch::channel(GroupHeight::NotReady(NotReadyCause::Starting)).1,
        };

        let pending_handle = handle.clone();
        let pending_registration =
            tokio::spawn(async move { pending_handle.register_subscription(unfiltered()).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while mailbox.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending registration did not enter admission");

        assert_eq!(counters.reserved(), 3);
        let rejected = tokio::time::timeout(
            Duration::from_secs(1),
            handle.register_subscription(unfiltered()),
        )
        .await
        .expect("the final subscriber slot is already reserved");
        assert_eq!(
            rejected.err(),
            Some(SubscriptionRegistrationError::AtCapacity)
        );
        assert_eq!(mailbox.len(), 1);

        drop(mailbox);
        assert_eq!(
            pending_registration.await.unwrap().err(),
            Some(SubscriptionRegistrationError::ServiceUnavailable)
        );
        assert_eq!(counters.reserved(), 2);

        drop(active_reservations);
        assert_eq!(counters.reserved(), 0);
    }

    #[tokio::test]
    async fn zero_subscriber_limit_rejects_before_ingress() {
        let (_checkpoint_sender, handle) = SubscriptionService::build(
            &prometheus::Registry::new(),
            None,
            None,
            Some(0),
            Some(1),
            None,
        );
        assert!(handle.counters.try_reserve().is_none());
        assert_eq!(
            handle.register_subscription(unfiltered()).await.err(),
            Some(SubscriptionRegistrationError::AtCapacity)
        );
        assert_eq!(handle.counters.reserved(), 0);
    }

    #[tokio::test]
    async fn public_admission_rejects_before_queue_at_limit() {
        let counters = Arc::new(SubscriberCounts::new(1));
        let held_reservation = counters.try_reserve().unwrap();
        let (admission_sender, mut mailbox) = subscription_admission_channel();
        let handle = SubscriptionServiceHandle {
            admission_sender,
            counters: Arc::clone(&counters),
            metrics: SubscriptionMetrics::new(&prometheus::Registry::new()),
            delivered_height: watch::channel(GroupHeight::NotReady(NotReadyCause::Starting)).1,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            handle.register_subscription(unfiltered()),
        )
        .await
        .expect("a saturated service must reject before queueing");
        assert_eq!(
            result.err(),
            Some(SubscriptionRegistrationError::AtCapacity)
        );
        assert!(matches!(
            mailbox.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        drop(held_reservation);
        assert_eq!(counters.reserved(), 0);
    }

    #[tokio::test]
    async fn closed_public_admission_queue_releases_reservation() {
        let counters = Arc::new(SubscriberCounts::new(1));
        let (admission_sender, mailbox) = subscription_admission_channel();
        drop(mailbox);
        let handle = SubscriptionServiceHandle {
            admission_sender,
            counters: Arc::clone(&counters),
            metrics: SubscriptionMetrics::new(&prometheus::Registry::new()),
            delivered_height: watch::channel(GroupHeight::NotReady(NotReadyCause::Starting)).1,
        };

        let result = handle.register_subscription(unfiltered()).await;
        assert_eq!(
            result.err(),
            Some(SubscriptionRegistrationError::ServiceUnavailable)
        );
        assert_eq!(counters.reserved(), 0);
    }

    #[test]
    fn admission_turn_is_bounded_and_drains_ready_requests() {
        let (mut service, _checkpoint_sender, request_sender, _shards) =
            actor_service_with(3, 25, None, 4, DEFAULT_MAX_SUBSCRIBERS);
        let mut response_receivers = Vec::with_capacity(ADMISSION_TURN_LIMIT + 1);

        for _ in 0..=ADMISSION_TURN_LIMIT {
            let (response_sender, response_receiver) = oneshot::channel();
            assert!(
                request_sender
                    .send(subscription_request(
                        &service.counters,
                        unfiltered(),
                        response_sender,
                    ))
                    .is_ok()
            );
            response_receivers.push(response_receiver);
        }

        let first_request = service.admission_mailbox.try_recv().unwrap();
        assert!(matches!(
            service.admit_ready_requests(first_request),
            AdmissionState::Accepting
        ));
        assert_eq!(service.admission_mailbox.len(), 1);

        for response_receiver in response_receivers.iter_mut().take(ADMISSION_TURN_LIMIT) {
            response_receiver
                .try_recv()
                .expect("request should be admitted");
        }
        assert!(matches!(
            response_receivers.last_mut().unwrap().try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));

        let final_request = service.admission_mailbox.try_recv().unwrap();
        assert!(matches!(
            service.admit_ready_requests(final_request),
            AdmissionState::Accepting
        ));
        response_receivers
            .last_mut()
            .unwrap()
            .try_recv()
            .expect("final request should be admitted");
    }

    #[test]
    fn canceled_ready_admission_releases_reservation() {
        let (mut service, _checkpoint_sender, _request_sender, _shards) =
            actor_service_with(1, 25, None, 4, 1);
        let (response_sender, response_receiver) = oneshot::channel();
        let request = subscription_request(&service.counters, unfiltered(), response_sender);
        assert_eq!(service.counters.reserved(), 1);

        drop(response_receiver);
        assert!(matches!(
            service.try_admit(request),
            AdmissionState::Accepting
        ));
        assert_eq!(service.counters.reserved(), 0);
    }

    #[tokio::test]
    async fn checkpoint_backlog_drains_before_registration() {
        // Queue one admission and two checkpoints before starting the actor,
        // making both select branches ready on its first poll.
        let (service, checkpoint_sender, request_sender, mut shards) =
            actor_service_with(1, 25, None, 4, DEFAULT_MAX_SUBSCRIBERS);
        let metrics = service.metrics.clone();
        let (reply_sender, reply_receiver) = oneshot::channel();
        assert!(
            request_sender
                .send(subscription_request(
                    &service.counters,
                    unfiltered(),
                    reply_sender,
                ))
                .is_ok()
        );
        assert_eq!(checkpoint_sender.send(checkpoint(1)).unwrap(), 1);
        assert_eq!(checkpoint_sender.send(checkpoint(2)).unwrap(), 1);

        // The biased select must process both checkpoints before acknowledging
        // the registration.
        let actor = tokio::spawn(service.start());
        let mut receiver = tokio::time::timeout(Duration::from_secs(1), reply_receiver)
            .await
            .expect("admission remained blocked after the checkpoint backlog drained")
            .unwrap();
        assert_eq!(metrics.last_recieved_checkpoint.get(), 2);

        // The subscriber was admitted after checkpoints 1 and 2, so its first
        // deliverable checkpoint is 3.
        let shard = tokio::spawn(shards.pop().unwrap().run());
        assert_eq!(checkpoint_sender.send(checkpoint(3)).unwrap(), 1);
        assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 3);
        drop(checkpoint_sender);
        actor.await.unwrap();
        shard.await.unwrap();
    }

    #[tokio::test]
    async fn queued_admission_releases_reservation_when_actor_shuts_down() {
        let (service, checkpoint_sender, request_sender, _shards) =
            actor_service_with(1, 25, None, 4, 1);
        let counters = Arc::clone(&service.counters);
        let (response_sender, response_receiver) = oneshot::channel();
        assert!(
            request_sender
                .send(subscription_request(
                    &counters,
                    unfiltered(),
                    response_sender,
                ))
                .is_ok()
        );
        assert_eq!(counters.reserved(), 1);

        drop(checkpoint_sender);
        service.start().await;

        assert!(response_receiver.await.is_err());
        assert_eq!(counters.reserved(), 0);
    }

    #[tokio::test]
    async fn admission_prefers_least_backlogged_shard() {
        // Seed mailbox depths of two, one, and zero. Immediate admission should
        // choose shard 2 because it has the greatest remaining capacity.
        let (mut service, mut shards) = test_service(3);
        for _ in 0..2 {
            assert!(
                service.shards[0]
                    .try_send(ShardMsg::Clear(
                        SubscriptionTerminationReason::ServiceShutdown
                    ))
                    .is_ok()
            );
        }
        assert!(
            service.shards[1]
                .try_send(ShardMsg::Clear(
                    SubscriptionTerminationReason::ServiceShutdown
                ))
                .is_ok()
        );

        // Processing the selected registration also verifies that admission
        // installed its lifecycle accounting.
        let receiver = register(&mut service, unfiltered()).await.unwrap();
        let registration = shards[2].mailbox.try_recv().unwrap();
        assert!(matches!(registration, ShardMsg::Register { .. }));
        shards[2].handle_msg(registration);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 1);
        assert_eq!(inflight_subscribers(&service.metrics), 1);
        drop(receiver);
    }

    #[tokio::test]
    async fn saturated_admission_waits_for_any_shard() {
        // Fill every shard mailbox so the request enters WaitingForShard rather
        // than taking the immediate admission path.
        let (service, _checkpoint_sender, request_sender, mut shards) =
            actor_service_with(2, 25, None, 4, DEFAULT_MAX_SUBSCRIBERS);
        for shard in &service.shards {
            for _ in 0..SHARD_MAILBOX_SIZE {
                assert!(
                    shard
                        .try_send(ShardMsg::Clear(
                            SubscriptionTerminationReason::ServiceShutdown
                        ))
                        .is_ok()
                );
            }
        }

        // Polling once consumes the request and reaches the pending
        // shard-capacity wait before a mailbox slot is released.
        let (reply_sender, reply_receiver) = oneshot::channel();
        assert!(
            request_sender
                .send(subscription_request(
                    &service.counters,
                    unfiltered(),
                    reply_sender,
                ))
                .is_ok()
        );
        let mut actor = Box::pin(service.start());
        assert!(futures::poll!(&mut actor).is_pending());
        let actor = tokio::spawn(actor);

        // Free only shard 1. Waiting on all shard permits must wake and route
        // the registration there even though the cursor starts at shard 0.
        assert!(matches!(
            shards[1].mailbox.try_recv(),
            Ok(ShardMsg::Clear(_))
        ));
        let _receiver = tokio::time::timeout(Duration::from_secs(1), reply_receiver)
            .await
            .expect("admission did not wake when shard capacity became available")
            .unwrap();

        // The registration follows the existing shard 1 messages, while shard
        // 0 remains full and untouched.
        for _ in 1..SHARD_MAILBOX_SIZE {
            assert!(matches!(
                shards[1].mailbox.try_recv(),
                Ok(ShardMsg::Clear(_))
            ));
        }
        assert!(matches!(
            shards[1].mailbox.try_recv(),
            Ok(ShardMsg::Register { .. })
        ));
        assert_eq!(shards[0].mailbox.len(), SHARD_MAILBOX_SIZE);

        actor.abort();
        let _ = actor.await;
    }

    #[tokio::test]
    async fn saturated_head_blocks_newer_request_until_canceled() {
        // Fill every shard, then queue a head request followed by a newer one.
        let (service, _checkpoint_sender, request_sender, mut shards) =
            actor_service_with(2, 25, None, 4, DEFAULT_MAX_SUBSCRIBERS);
        let counters = Arc::clone(&service.counters);
        for shard in &service.shards {
            for _ in 0..SHARD_MAILBOX_SIZE {
                assert!(
                    shard
                        .try_send(ShardMsg::Clear(
                            SubscriptionTerminationReason::ServiceShutdown
                        ))
                        .is_ok()
                );
            }
        }

        let (first_sender, first_reply) = oneshot::channel();
        let (second_sender, second_reply) = oneshot::channel();
        assert!(
            request_sender
                .send(subscription_request(
                    &service.counters,
                    unfiltered(),
                    first_sender,
                ))
                .is_ok()
        );
        assert!(
            request_sender
                .send(subscription_request(
                    &service.counters,
                    unfiltered(),
                    second_sender,
                ))
                .is_ok()
        );
        assert_eq!(counters.reserved(), 2);

        // One poll consumes only the FIFO head and reaches the pending
        // shard-capacity wait, leaving the newer request queued.
        let mut actor = Box::pin(service.start());
        assert!(futures::poll!(&mut actor).is_pending());

        drop(first_reply);
        // The next poll drops the canceled head and moves the newer request
        // into the shard-capacity wait.
        assert!(futures::poll!(&mut actor).is_pending());
        assert_eq!(counters.reserved(), 1);
        let actor = tokio::spawn(actor);

        // Free one shard slot so the newer request can complete admission.
        assert!(matches!(
            shards[0].mailbox.try_recv(),
            Ok(ShardMsg::Clear(_))
        ));
        let _receiver = tokio::time::timeout(Duration::from_secs(1), second_reply)
            .await
            .expect("newer admission remained blocked after canceling the waiting request")
            .unwrap();
        assert_eq!(counters.reserved(), 1);

        actor.abort();
        let _ = actor.await;
        drop(shards);
        assert_eq!(counters.reserved(), 0);
    }

    #[tokio::test]
    async fn run_loop_lag_clears_subscribers_and_resets_sequence_tracker() {
        // Register a subscriber, then overflow a one-slot checkpoint broadcast.
        // The actor first observes Lagged and then the retained checkpoint 2.
        let (mut service, checkpoint_sender, _request_sender, mut shards) =
            actor_service_with(1, 25, None, 1, DEFAULT_MAX_SUBSCRIBERS);
        let mut receiver = register(&mut service, unfiltered()).await.unwrap();
        let counters = Arc::clone(&service.counters);
        let metrics = service.metrics.clone();
        // A deliberately incompatible prior sequence proves lag handling resets
        // the tracker before checkpoint 2 is processed.
        service.last_checkpoint = Some(SubscriptionTip {
            checkpoint: 99,
            network_total_transactions: 0,
        });
        assert_eq!(checkpoint_sender.send(checkpoint(1)).unwrap(), 1);
        assert_eq!(checkpoint_sender.send(checkpoint(2)).unwrap(), 1);
        let actor = tokio::spawn(service.start());
        drop(checkpoint_sender);
        actor.await.unwrap();

        // Draining applies the queued registration, source-lag clear, retained
        // checkpoint, and shutdown clear in shard FIFO order.
        drain(&mut shards);
        assert_eq!(
            receiver.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceLag)
        );
        assert_eq!(counters.total.load(Ordering::Relaxed), 0);
        assert_eq!(inflight_subscribers(&metrics), 0);
        assert_eq!(terminations(&metrics, "checkpoint", "source_lag"), 1);
        // The retained checkpoint can be accepted only because the Lagged
        // branch reset the deliberately incompatible prior sequence number.
        assert_eq!(metrics.last_recieved_checkpoint.get(), 2);
    }

    #[tokio::test]
    async fn labeled_inflight_gauge_covers_all_types_and_filter_states() {
        let (mut service, mut shards) = test_service(1);
        let kinds = [
            SubscriptionKind::Checkpoints,
            SubscriptionKind::Transactions,
            SubscriptionKind::Events,
        ];
        let mut receivers = Vec::new();

        for kind in kinds {
            for filtered in [false, true] {
                let query = filtered.then(|| match kind {
                    SubscriptionKind::Checkpoints | SubscriptionKind::Transactions => {
                        sender_query(addr(0), false)
                    }
                    SubscriptionKind::Events => event_type_query(
                        "0x0000000000000000000000000000000000000000000000000000000000000002::coin::CoinEvent",
                    ),
                });
                receivers.push(
                    register(&mut service, SubscriptionSpec { kind, query })
                        .await
                        .unwrap(),
                );
            }
        }
        drain(&mut shards);

        for kind in kinds {
            for filtered in ["false", "true"] {
                assert_eq!(
                    service
                        .metrics
                        .inflight_subscribers
                        .with_label_values(&[kind.metric_label(), filtered])
                        .get(),
                    1
                );
            }
        }

        drop(receivers);
        service.handle_checkpoint(checkpoint(1).into()).await;
        drain(&mut shards);
        assert_eq!(inflight_subscribers(&service.metrics), 0);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);

        shards[0].handle_msg(ShardMsg::Clear(
            SubscriptionTerminationReason::ServiceShutdown,
        ));
        assert_eq!(inflight_subscribers(&service.metrics), 0);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);
        for kind in ["checkpoint", "transaction", "event"] {
            assert_eq!(terminations(&service.metrics, kind, "client_closed"), 2);
        }
    }

    #[tokio::test]
    async fn handle_checkpoint_fans_out_in_order() {
        let (mut service, mut shards) = test_service(1);
        let mut receiver = register(&mut service, unfiltered()).await.unwrap();

        service.handle_checkpoint(checkpoint(1).into()).await;
        service.handle_checkpoint(checkpoint(2).into()).await;
        drain(&mut shards);

        assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 1);
        assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 2);
        assert_eq!(shards[0].matcher.len(), 1);
    }

    #[tokio::test]
    async fn handle_checkpoint_drops_departed_subscriber() {
        let (mut service, mut shards) = test_service(1);
        let receiver = register(&mut service, unfiltered()).await.unwrap();
        drop(receiver);

        service.handle_checkpoint(checkpoint(1).into()).await;
        drain(&mut shards);

        assert!(shards[0].matcher.is_empty());
        assert_eq!(inflight_subscribers(&service.metrics), 0);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);
        assert_eq!(
            terminations(&service.metrics, "checkpoint", "client_closed"),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn handle_checkpoint_waits_for_index_before_delivering() {
        // The first checkpoint is already indexed and does not count as a wait.
        let indexed = Arc::new(AtomicU64::new(4));
        let gate = indexed.clone();
        let (mut service, mut shards) = test_service_with(
            1,
            25,
            Some(Arc::new(move || Some(gate.load(Ordering::SeqCst)))),
        );
        let mut receiver = register(&mut service, unfiltered()).await.unwrap();

        service.handle_checkpoint(checkpoint(4).into()).await;
        drain(&mut shards);
        assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 4);
        assert_eq!(service.metrics.index_wait_seconds.get_sample_count(), 0);
        assert_eq!(service.metrics.index_wait_timeouts_total.get(), 0);

        // Delivery of checkpoint 5 blocks until the index catches up to it.
        {
            let mut deliver = std::pin::pin!(service.handle_checkpoint(checkpoint(5).into()));
            assert!(
                futures::poll!(&mut deliver).is_pending(),
                "delivery should block while checkpoint 5 is unindexed"
            );
            assert!(receiver.try_recv().is_err());

            indexed.store(5, Ordering::SeqCst);
            tokio::time::advance(INDEX_WAIT_POLL_INTERVAL).await;
            deliver.await;
        }
        drain(&mut shards);

        assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 5);
        assert_eq!(service.metrics.index_wait_seconds.get_sample_count(), 1);
        assert!(
            service.metrics.index_wait_seconds.get_sample_sum()
                >= INDEX_WAIT_POLL_INTERVAL.as_secs_f64()
        );
        assert_eq!(service.metrics.index_wait_timeouts_total.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn index_wait_timeout_records_and_delivers_with_paused_time() {
        let indexed = Arc::new(AtomicU64::new(4));
        let gate = indexed.clone();
        let (mut service, mut shards) = test_service_with(
            1,
            25,
            Some(Arc::new(move || Some(gate.load(Ordering::SeqCst)))),
        );
        let mut receiver = register(&mut service, unfiltered()).await.unwrap();

        {
            let mut deliver = std::pin::pin!(service.handle_checkpoint(checkpoint(5).into()));
            assert!(
                futures::poll!(&mut deliver).is_pending(),
                "delivery should block while checkpoint 5 is unindexed"
            );
            tokio::time::advance(INDEX_WAIT_TIMEOUT).await;
            deliver.await;
        }
        drain(&mut shards);

        assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 5);
        assert_eq!(service.metrics.index_wait_seconds.get_sample_count(), 1);
        assert!(
            service.metrics.index_wait_seconds.get_sample_sum() >= INDEX_WAIT_TIMEOUT.as_secs_f64()
        );
        assert_eq!(service.metrics.index_wait_timeouts_total.get(), 1);
    }

    /// A new subscription starts after the last checkpoint delivered, so the Streams group waits
    /// on the highest checkpoint delivered. A lag does not lower it.
    #[tokio::test(start_paused = true)]
    async fn streams_height_is_the_highest_checkpoint_delivered() {
        let indexed = Arc::new(AtomicU64::new(4));
        let gate = indexed.clone();
        let (mut service, _shards) = test_service_with(
            1,
            25,
            Some(Arc::new(move || Some(gate.load(Ordering::SeqCst)))),
        );
        let height = service.delivered_height.subscribe();
        assert_eq!(
            *height.borrow(),
            GroupHeight::NotReady(NotReadyCause::Starting)
        );

        service.handle_checkpoint(checkpoint(4).into()).await;
        assert_eq!(*height.borrow(), GroupHeight::Ready(4));

        // Checkpoint 5 is not delivered, so not published, until the index commits it.
        {
            let mut deliver = std::pin::pin!(service.handle_checkpoint(checkpoint(5).into()));
            assert!(futures::poll!(&mut deliver).is_pending());
            assert_eq!(*height.borrow(), GroupHeight::Ready(4));
            indexed.store(5, Ordering::SeqCst);
            tokio::time::advance(INDEX_WAIT_POLL_INTERVAL).await;
            deliver.await;
        }
        assert_eq!(*height.borrow(), GroupHeight::Ready(5));

        service.handle_lag(10).await;
        assert_eq!(*height.borrow(), GroupHeight::Ready(5));
    }

    #[tokio::test]
    async fn handle_lag_drops_all_subscribers_and_resets_tracker() {
        let (mut service, mut shards) = test_service(2);
        let mut receiver_1 = register(&mut service, unfiltered()).await.unwrap();
        let mut receiver_2 = register(&mut service, unfiltered()).await.unwrap();

        service.handle_checkpoint(checkpoint(5).into()).await;
        drain(&mut shards);
        assert_eq!(service.metrics.last_recieved_checkpoint.get(), 5);
        assert_eq!(matched_sequence_number(receiver_1.recv().await.unwrap()), 5);
        assert_eq!(matched_sequence_number(receiver_2.recv().await.unwrap()), 5);

        service.handle_lag(10).await;
        drain(&mut shards);

        // Clear empties every shard.
        assert!(shards[0].matcher.is_empty());
        assert!(shards[1].matcher.is_empty());
        assert_eq!(inflight_subscribers(&service.metrics), 0);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);
        // Both subscriptions terminate immediately with SourceLag.
        assert_eq!(
            receiver_1.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceLag)
        );
        assert_eq!(
            receiver_2.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceLag)
        );
        // Both the sequence tracker and gauge are reset so the next,
        // jumped-ahead checkpoint is not mistaken for an out-of-order delivery.
        assert!(service.last_checkpoint.is_none());
        assert_eq!(service.metrics.last_recieved_checkpoint.get(), 0);
        assert_eq!(
            terminations(&service.metrics, "checkpoint", "source_lag"),
            2
        );
        service.handle_lag(1).await;
        drain(&mut shards);
        assert_eq!(
            terminations(&service.metrics, "checkpoint", "source_lag"),
            2
        );

        let mut receiver_3 = register(&mut service, unfiltered()).await.unwrap();
        service.handle_checkpoint(checkpoint(100).into()).await;
        drain(&mut shards);
        assert_eq!(
            matched_sequence_number(receiver_3.recv().await.unwrap()),
            100
        );
    }

    #[tokio::test]
    async fn locally_built_gap_drops_subscribers() {
        let (mut service, mut shards) = test_service(2);
        let mut before_gap = register(&mut service, unfiltered()).await.unwrap();

        service.handle_checkpoint(locally_built_checkpoint(5)).await;
        drain(&mut shards);
        assert_eq!(matched_sequence_number(before_gap.recv().await.unwrap()), 5);

        service.handle_checkpoint(locally_built_checkpoint(9)).await;
        drain(&mut shards);

        // The gap terminates the subscriber immediately without delivering
        // checkpoint 9.
        assert_eq!(
            before_gap.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "checkpoint", "source_gap"),
            1
        );
        assert_eq!(service.metrics.last_recieved_checkpoint.get(), 9);

        let mut after_gap = register(&mut service, unfiltered()).await.unwrap();
        service
            .handle_checkpoint(locally_built_checkpoint(10))
            .await;
        drain(&mut shards);
        assert_eq!(matched_sequence_number(after_gap.recv().await.unwrap()), 10);
    }

    #[tokio::test]
    #[should_panic(expected = "out-of-order")]
    async fn certified_gap_panics() {
        let (mut service, _shards) = test_service(1);
        service.handle_checkpoint(checkpoint(5).into()).await;
        service.handle_checkpoint(checkpoint(9).into()).await;
    }

    #[tokio::test]
    async fn service_shutdown_records_each_subscription_once() {
        let (mut service, mut shards) = test_service(2);
        let receiver_explicit = register(&mut service, unfiltered()).await.unwrap();
        let receiver_fallback = register(&mut service, unfiltered()).await.unwrap();
        drain(&mut shards);
        let metrics = service.metrics.clone();
        let counters = Arc::clone(&service.counters);
        assert_eq!(counters.reserved(), 2);

        service.shards[0]
            .send(ShardMsg::Clear(
                SubscriptionTerminationReason::ServiceShutdown,
            ))
            .await
            .unwrap();
        shards[0].drain();
        assert_eq!(terminations(&metrics, "checkpoint", "service_shutdown"), 1);
        assert_eq!(counters.reserved(), 1);

        let fallback_shard = shards.pop().unwrap();
        drop(service);
        fallback_shard.run().await;
        assert_eq!(
            receiver_explicit.check_terminated(),
            Some(SubscriptionTerminationReason::ServiceShutdown)
        );
        assert_eq!(
            receiver_fallback.check_terminated(),
            Some(SubscriptionTerminationReason::ServiceShutdown)
        );
        assert_eq!(inflight_subscribers(&metrics), 0);
        assert_eq!(counters.total.load(Ordering::Relaxed), 0);
        assert_eq!(counters.reserved(), 0);
        assert_eq!(counters.filtered_tx.load(Ordering::Relaxed), 0);
        assert_eq!(counters.filtered_event.load(Ordering::Relaxed), 0);
        assert_eq!(terminations(&metrics, "checkpoint", "service_shutdown"), 2);

        drop(shards);
        assert_eq!(terminations(&metrics, "checkpoint", "service_shutdown"), 2);
    }

    #[tokio::test]
    async fn subscribers_on_every_shard_receive_a_matched_checkpoint() {
        let (mut service, mut shards) = test_service(2);
        let mut receivers = Vec::new();
        for _ in 0..4 {
            receivers.push(register(&mut service, unfiltered()).await.unwrap());
        }
        drain(&mut shards);
        // Equal-capacity tie-breaking spreads subscribers across the shards.
        assert_eq!(shards[0].matcher.len(), 2);
        assert_eq!(shards[1].matcher.len(), 2);

        service.handle_checkpoint(checkpoint(1).into()).await;
        drain(&mut shards);
        for receiver in &mut receivers {
            assert_eq!(matched_sequence_number(receiver.recv().await.unwrap()), 1);
        }
    }

    #[tokio::test]
    async fn filtered_subscribers_match_via_dispatcher_extracted_keys() {
        let (mut service, mut shards) = test_service(2);
        // Include filter on sender 0...
        let mut include_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(0), false)),
            },
        )
        .await
        .unwrap();
        // ...and an exclude-only filter, anchored on the synthetic
        // `TxUniverse` key that dispatcher-side extraction must insert into
        // every transaction's key set.
        let mut exclude_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(0), true)),
            },
        )
        .await
        .unwrap();
        assert_eq!(service.counters.filtered_tx.load(Ordering::Relaxed), 2);

        let checkpoint = checkpoint_with_senders(1, &[0, 1]);
        let tx_lo = checkpoint.summary.data().network_total_transactions
            - checkpoint.transactions.len() as u64;
        service.handle_checkpoint(checkpoint.into()).await;
        drain(&mut shards);

        assert!(matches!(
            include_rx.recv().await.unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 0,
                tx_hi
            } if tx_hi == tx_lo
        ));
        assert!(matches!(
            exclude_rx.recv().await.unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 0,
                tx_hi
            } if tx_hi == tx_lo
        ));

        assert_eq!(
            matched_transactions(include_rx.recv().await.unwrap()),
            vec![0]
        );
        assert_eq!(
            matched_transactions(exclude_rx.recv().await.unwrap()),
            vec![1]
        );
    }

    #[tokio::test]
    async fn configured_cap_is_enforced_globally_across_shards() {
        let max_subscribers = 3;
        let (mut service, _, _, mut shards) = actor_service_with(2, 25, None, 16, max_subscribers);
        let mut receivers = Vec::with_capacity(max_subscribers);
        for _ in 0..max_subscribers {
            receivers.push(register(&mut service, unfiltered()).await.unwrap());
        }
        drain(&mut shards);
        assert_eq!(
            service.counters.total.load(Ordering::Relaxed),
            max_subscribers
        );
        assert_eq!(service.counters.reserved(), max_subscribers);
        assert_eq!(
            inflight_subscribers(&service.metrics),
            max_subscribers as i64
        );
        assert!(!shards[0].matcher.is_empty());
        assert!(!shards[1].matcher.is_empty());

        // Reservation failure occurs before constructing an admission request,
        // so the cap cannot add queued work or lifecycle accounting.
        assert!(register(&mut service, unfiltered()).await.is_none());
        assert_eq!(
            service.counters.total.load(Ordering::Relaxed),
            max_subscribers
        );
        assert_eq!(service.counters.reserved(), max_subscribers);
        assert_eq!(
            inflight_subscribers(&service.metrics),
            max_subscribers as i64
        );
        assert_eq!(
            terminations(&service.metrics, "checkpoint", "service_shutdown"),
            0
        );

        drop(receivers);
        service.handle_checkpoint(checkpoint(1).into()).await;
        drain(&mut shards);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);
        assert_eq!(service.counters.reserved(), 0);
        assert_eq!(inflight_subscribers(&service.metrics), 0);

        let replacement = register(&mut service, unfiltered()).await.unwrap();
        drain(&mut shards);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 1);
        assert_eq!(service.counters.reserved(), 1);

        drop(replacement);
        service.handle_checkpoint(checkpoint(2).into()).await;
        drain(&mut shards);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);
        assert_eq!(service.counters.reserved(), 0);
    }

    #[tokio::test]
    async fn unprocessed_register_finalizes_guard_when_shard_drops() {
        let (mut service, shards) = test_service(1);
        let _receiver = register(&mut service, unfiltered()).await.unwrap();
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 1);
        assert_eq!(inflight_subscribers(&service.metrics), 1);
        assert_eq!(service.counters.reserved(), 1);

        // Drop the shard with the Register message still queued in its
        // mailbox: the guard travelling inside the message must finalize
        // with the default service_shutdown reason and rebalance the
        // counts and gauge exactly once.
        drop(shards);
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);
        assert_eq!(service.counters.reserved(), 0);
        assert_eq!(inflight_subscribers(&service.metrics), 0);
        assert_eq!(
            terminations(&service.metrics, "checkpoint", "service_shutdown"),
            1
        );
    }

    #[tokio::test]
    async fn registration_racing_dispatch_lands_at_the_next_checkpoint() {
        let (mut service, mut shards) = test_service(1);
        let mut receiver_a = register(&mut service, unfiltered()).await.unwrap();
        service.handle_checkpoint(checkpoint(1).into()).await;
        let mut receiver_b = register(&mut service, unfiltered()).await.unwrap();
        service.handle_checkpoint(checkpoint(2).into()).await;
        drain(&mut shards);

        // Per-shard FIFO: B's Register is queued behind checkpoint 1, so B
        // sees only checkpoint 2.
        assert_eq!(matched_sequence_number(receiver_a.recv().await.unwrap()), 1);
        assert_eq!(matched_sequence_number(receiver_a.recv().await.unwrap()), 2);
        assert_eq!(matched_sequence_number(receiver_b.recv().await.unwrap()), 2);
        assert!(receiver_b.try_recv().is_err());
    }

    #[tokio::test]
    async fn space_counters_track_filtered_subscribers() {
        let (mut service, mut shards) = test_service_with(2, 1, None);
        let tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(0), false)),
            },
        )
        .await
        .unwrap();
        assert_eq!(service.counters.filtered_tx.load(Ordering::Relaxed), 1);
        let event_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query: Some(event_type_query(
                    "0x0000000000000000000000000000000000000000000000000000000000000002::coin::CoinEvent",
                )),
            },
        )
        .await
        .unwrap();
        assert_eq!(service.counters.filtered_event.load(Ordering::Relaxed), 1);

        // Departed clients are finalized by their shard-owned lifecycle
        // guards when the next dispatch observes the closed channels.
        drop(tx_rx);
        drop(event_rx);
        service.handle_checkpoint(checkpoint(1).into()).await;
        drain(&mut shards);

        assert_eq!(service.counters.filtered_tx.load(Ordering::Relaxed), 0);
        assert_eq!(service.counters.filtered_event.load(Ordering::Relaxed), 0);
        assert_eq!(inflight_subscribers(&service.metrics), 0);
    }

    #[tokio::test]
    async fn unfiltered_subscribers_receive_all_matches() {
        let (mut service, mut shards) = test_service(1);
        let mut tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        let mut ev_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query: None,
            },
        )
        .await
        .unwrap();

        let event_checkpoint = checkpoint_with_events(1);
        let tx_lo = event_checkpoint.summary.data().network_total_transactions
            - event_checkpoint.transactions.len() as u64;
        service.handle_checkpoint(event_checkpoint.into()).await;
        drain(&mut shards);

        assert!(matches!(
            tx_rx.recv().await.unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 0,
                tx_hi
            } if tx_hi == tx_lo
        ));
        assert!(matches!(
            ev_rx.recv().await.unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 0,
                tx_hi
            } if tx_hi == tx_lo
        ));

        // Unfiltered matches arrive as O(1) "all" payloads that the index
        // accessors expand to every transaction / event.
        let matched = match tx_rx.recv().await.unwrap() {
            SubscriptionUpdate::Matched(matched) => matched,
            SubscriptionUpdate::ExecutedTransaction { .. } => {
                panic!("expected a checkpoint match, got an executed transaction")
            }
            SubscriptionUpdate::WatermarkTick { .. } => panic!("expected a match, got a tick"),
        };
        assert!(matches!(
            matched.matches,
            SubscriptionMatches::AllTransactions
        ));
        let tx_count = matched.checkpoint.transactions().len() as u32;
        assert_eq!(
            matched
                .matches
                .transaction_indices(tx_count)
                .unwrap()
                .collect::<Vec<_>>(),
            vec![0, 1]
        );

        let matched = match ev_rx.recv().await.unwrap() {
            SubscriptionUpdate::Matched(matched) => matched,
            SubscriptionUpdate::ExecutedTransaction { .. } => {
                panic!("expected a checkpoint match, got an executed transaction")
            }
            SubscriptionUpdate::WatermarkTick { .. } => panic!("expected a match, got a tick"),
        };
        assert!(matches!(matched.matches, SubscriptionMatches::AllEvents));
        assert_eq!(
            matched
                .matches
                .event_indices(&matched.checkpoint)
                .unwrap()
                .collect::<Vec<_>>(),
            vec![(1, 0), (1, 1)]
        );

        // A checkpoint with no transactions yields no frame for either
        // subscriber: empty match sets stay on the watermark-tick path.
        service.handle_checkpoint(checkpoint(2).into()).await;
        drain(&mut shards);
        assert!(tx_rx.try_recv().is_err());
        assert!(ev_rx.try_recv().is_err());
    }

    #[test]
    fn event_indices_flatten_sparse_matches_in_order() {
        let matches = SubscriptionMatches::Events(vec![(0, vec![1, 2]), (3, vec![0])]);
        let checkpoint = checkpoint(1).into();
        assert_eq!(
            matches
                .event_indices(&checkpoint)
                .unwrap()
                .collect::<Vec<_>>(),
            vec![(0, 1), (0, 2), (3, 0)]
        );
    }

    #[tokio::test]
    async fn registration_after_checkpoint_emits_eager_start_frame() {
        let (mut service, mut shards) = test_service(2);

        // Process checkpoint 1 with zero active subscribers: fan-out is skipped,
        // yet the service must still record checkpoint 1 as the tip for later
        // registrations.
        let cp1 = checkpoint_with_senders(1, &[0, 1]);
        let cp1_tx_hi = cp1.summary.data().network_total_transactions;
        service.handle_checkpoint(cp1.into()).await;
        assert_eq!(service.counters.total.load(Ordering::Relaxed), 0);

        let mut filtered_tx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(0), false)),
            },
        )
        .await
        .unwrap();
        let mut unfiltered_tx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        let mut filtered_ev = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query: Some(event_type_query(
                    "0x0000000000000000000000000000000000000000000000000000000000000002::coin::CoinEvent",
                )),
            },
        )
        .await
        .unwrap();
        let mut unfiltered_ev = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query: None,
            },
        )
        .await
        .unwrap();
        let mut filtered_cp = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Checkpoints,
                query: Some(sender_query(addr(0), false)),
            },
        )
        .await
        .unwrap();
        let mut unfiltered_cp = register(&mut service, unfiltered()).await.unwrap();

        // Before draining shards or sending checkpoint 2, every stream whose
        // contract begins with a start frame already has its initial tick queued.
        for receiver in [
            &mut filtered_tx,
            &mut unfiltered_tx,
            &mut filtered_ev,
            &mut unfiltered_ev,
            &mut filtered_cp,
        ] {
            assert!(matches!(
                receiver.try_recv().unwrap(),
                SubscriptionUpdate::WatermarkTick {
                    checkpoint: 1,
                    tx_hi,
                } if tx_hi == cp1_tx_hi
            ));
            assert!(receiver.try_recv().is_err());
        }
        assert!(
            unfiltered_cp.try_recv().is_err(),
            "unfiltered checkpoint subscriptions never emit progress-only frames"
        );

        // Delivering checkpoint 2 must emit matches directly without a second
        // start tick.
        service
            .handle_checkpoint(checkpoint_with_senders(2, &[0]).into())
            .await;
        drain(&mut shards);

        assert_eq!(
            matched_transactions(filtered_tx.try_recv().unwrap()),
            vec![0]
        );
        assert!(matches!(
            unfiltered_tx.try_recv().unwrap(),
            SubscriptionUpdate::Matched(matched)
                if matches!(matched.matches, SubscriptionMatches::AllTransactions)
                    && matched.checkpoint.summary().sequence_number == 2
        ));
        assert_eq!(matched_sequence_number(filtered_cp.try_recv().unwrap()), 2);
        assert_eq!(
            matched_sequence_number(unfiltered_cp.try_recv().unwrap()),
            2
        );
        assert!(filtered_ev.try_recv().is_err());
        assert!(unfiltered_ev.try_recv().is_err());
    }

    #[tokio::test]
    #[should_panic(expected = "out-of-order")]
    async fn initial_tip_at_genesis_enforces_sequence_continuity() {
        let (mut service, _shards) = test_service(1);
        service.last_checkpoint = Some(SubscriptionTip {
            checkpoint: 0,
            network_total_transactions: 3,
        });
        service.handle_checkpoint(checkpoint(2).into()).await;
    }

    #[tokio::test]
    async fn waiting_for_shard_admission_uses_tip_at_completion() {
        let (service, checkpoint_sender, request_sender, mut shards) =
            actor_service_with(1, 25, None, 4, DEFAULT_MAX_SUBSCRIBERS);
        for _ in 0..SHARD_MAILBOX_SIZE {
            assert!(
                service.shards[0]
                    .try_send(ShardMsg::Clear(
                        SubscriptionTerminationReason::ServiceShutdown
                    ))
                    .is_ok()
            );
        }

        let (reply_sender, mut reply_receiver) = oneshot::channel();
        assert!(
            request_sender
                .send(subscription_request(
                    &service.counters,
                    SubscriptionSpec {
                        kind: SubscriptionKind::Transactions,
                        query: None,
                    },
                    reply_sender,
                ))
                .is_ok()
        );

        // Poll once so the request enters WaitingForShard while last_checkpoint is None.
        let mut actor = Box::pin(service.start());
        assert!(futures::poll!(&mut actor).is_pending());

        // Checkpoint 1 arrives while the request is waiting for shard capacity;
        // with zero resident subscribers it updates last_checkpoint without
        // needing a shard slot.
        let cp1 = checkpoint_with_senders(1, &[0, 1]);
        let cp1_tx_hi = cp1.summary.data().network_total_transactions;
        assert_eq!(checkpoint_sender.send(cp1).unwrap(), 1);
        assert!(futures::poll!(&mut actor).is_pending());

        // Drain the pre-filled Clear messages so shard 0 has capacity for
        // admission, checkpoint 2, and shutdown.
        drain(&mut shards);
        assert!(futures::poll!(&mut actor).is_pending());
        let mut receiver = reply_receiver
            .try_recv()
            .expect("waiting admission did not complete after freeing shard capacity");

        // The eager start frame reflects checkpoint 1 (tip at completion), not None.
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 1,
                tx_hi,
            } if tx_hi == cp1_tx_hi
        ));
        assert!(receiver.try_recv().is_err());

        // Checkpoint 2 arrives next and is delivered without another start tick.
        assert_eq!(
            checkpoint_sender
                .send(checkpoint_with_senders(2, &[0]))
                .unwrap(),
            1
        );
        assert!(futures::poll!(&mut actor).is_pending());
        drain(&mut shards);

        assert!(matches!(
            receiver.try_recv().unwrap(),
            SubscriptionUpdate::Matched(matched)
                if matched.checkpoint.summary().sequence_number == 2
        ));

        drop(checkpoint_sender);
        actor.await;
        drain(&mut shards);
        assert_eq!(
            receiver.recv().await.err(),
            Some(SubscriptionTerminationReason::ServiceShutdown)
        );
    }

    #[tokio::test]
    async fn unindexed_initial_tip_defers_start_frame_until_indexed() {
        let initial_tip = SubscriptionTip {
            checkpoint: 5,
            network_total_transactions: 100,
        };

        // Index lagging behind initial_tip: no eager start frame on registration.
        let (_checkpoint_sender, handle) = SubscriptionService::build(
            &prometheus::Registry::new(),
            Some(Arc::new(|| Some(4))),
            None,
            None,
            Some(1),
            Some(initial_tip),
        );
        let mut receiver = handle
            .register_subscription(SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            })
            .await
            .unwrap();
        assert!(receiver.try_recv().is_err());

        // Index already caught up to initial_tip: eager start frame fires on registration.
        let (_checkpoint_sender, handle) = SubscriptionService::build(
            &prometheus::Registry::new(),
            Some(Arc::new(|| Some(5))),
            None,
            None,
            Some(1),
            Some(initial_tip),
        );
        let mut receiver = handle
            .register_subscription(SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 5,
                tx_hi: 100,
            }
        ));
    }

    #[tokio::test]
    async fn locally_built_gap_reestablishes_eager_start_frame() {
        let (mut service, _shards) = validator_test_service(1);
        let cp9 = locally_built_checkpoint(9);
        let cp9_tx_hi = cp9.summary().network_total_transactions;
        service.handle_checkpoint(cp9).await;

        let mut receiver = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Checkpoints,
                query: Some(sender_query(addr(0), false)),
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            receiver.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 9,
                tx_hi,
            } if tx_hi == cp9_tx_hi
        ));
    }

    const VALIDATOR_START_TIP: SubscriptionTip = SubscriptionTip {
        checkpoint: 5,
        network_total_transactions: 50,
    };

    fn validator_test_service(
        watermark_interval: u32,
    ) -> (SubscriptionService, Vec<SubscriptionShard>) {
        let (mut service, _cp_sender, _req_sender, shards) =
            actor_service_with(1, watermark_interval, None, 16, DEFAULT_MAX_SUBSCRIBERS);
        let (_checkpoint_sender, checkpoint_mailbox) = broadcast::channel(16);
        let (_tx_sender, executed_tx_mailbox) = mpsc::channel(16);
        service.checkpoint_mailbox = CheckpointMailbox::LocallyBuilt(checkpoint_mailbox);
        service.executed_tx_mailbox = Some(executed_tx_mailbox);
        service.last_checkpoint = Some(VALIDATOR_START_TIP);
        service.completed_tx_tip = Some(VALIDATOR_START_TIP);
        service
            .delivered_height
            .send_replace(GroupHeight::Ready(VALIDATOR_START_TIP.checkpoint));
        (service, shards)
    }

    fn locally_built_checkpoint_with_barrier(
        sequence_number: u64,
        network_total_transactions: u64,
        tx_count: usize,
        barrier: u64,
    ) -> SubscriptionCheckpoint {
        let mut builder = TestCheckpointBuilder::new(sequence_number);
        for i in 0..tx_count {
            builder = builder.start_transaction(i as u8).finish_transaction();
        }
        let checkpoint = builder.build_checkpoint();
        let mut summary = checkpoint.summary.into_data();
        summary.network_total_transactions = network_total_transactions;
        Arc::new(LocallyBuiltCheckpoint {
            summary,
            contents: checkpoint.contents,
            transactions: checkpoint.transactions,
            object_set: checkpoint.object_set,
            executed_tx_barrier: Some(barrier),
        })
        .into()
    }

    fn executed_tx(
        sequence_number: u64,
        checkpoint: u64,
        sender_idx: u8,
        events: Vec<Event>,
    ) -> Arc<LocallyExecutedTransaction> {
        let mut builder = TestCheckpointBuilder::new(checkpoint).start_transaction(sender_idx);
        if !events.is_empty() {
            builder = builder.with_events(events);
        }
        let built = builder.finish_transaction().build_checkpoint();
        let transaction = built.transactions.into_iter().next().unwrap();
        Arc::new(LocallyExecutedTransaction {
            sequence_number,
            checkpoint,
            transaction,
            object_set: built.object_set,
        })
    }

    fn sample_event(package: AccountAddress, name: &str) -> Event {
        Event {
            package_id: ObjectID::from(package),
            transaction_module: Identifier::new("emitter").unwrap(),
            sender: addr(1),
            type_: StructTag {
                address: package,
                module: Identifier::new("mod_t").unwrap(),
                name: Identifier::new(name).unwrap(),
                type_params: vec![],
            },
            contents: vec![],
        }
    }

    #[tokio::test]
    async fn validator_per_tx_delivers_before_checkpoint_and_advances_watermark() {
        let (mut service, mut shards) = validator_test_service(25);
        let package = AccountAddress::random();
        let event_type = format!("{}::mod_t::EventA", package.to_canonical_string(true));

        let mut cp_rx = register(&mut service, unfiltered()).await.unwrap();
        let mut tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(1), false)),
            },
        )
        .await
        .unwrap();
        let mut ev_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query: Some(event_type_query(&event_type)),
            },
        )
        .await
        .unwrap();
        shards[0].drain();

        // Eager start ticks arrive immediately at registration.
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 5,
                tx_hi: 50
            }
        ));
        assert!(matches!(
            ev_rx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 5,
                tx_hi: 50
            }
        ));
        assert!(cp_rx.try_recv().is_err());

        // Tx executes in checkpoint 6 before checkpoint 6 is built: tx & event
        // subs receive it immediately while checkpoint sub still waits.
        let tx0 = executed_tx(
            0,
            6,
            1,
            vec![
                sample_event(package, "EventB"),
                sample_event(package, "EventA"),
            ],
        );
        service.handle_executed_transaction(tx0).await;
        shards[0].drain();

        assert!(cp_rx.try_recv().is_err());
        match tx_rx.try_recv().unwrap() {
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                matches: ExecutedTransactionMatches::Transaction,
                watermark_tip,
            } => {
                assert_eq!(transaction.checkpoint, 6);
                assert_eq!(watermark_tip, Some(VALIDATOR_START_TIP));
            }
            _ => panic!("expected ExecutedTransaction for tx subscriber"),
        }
        match ev_rx.try_recv().unwrap() {
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                matches: ExecutedTransactionMatches::Events(indices),
                watermark_tip,
            } => {
                assert_eq!(transaction.checkpoint, 6);
                assert_eq!(indices, vec![1]);
                assert_eq!(watermark_tip, Some(VALIDATOR_START_TIP));
            }
            _ => panic!("expected ExecutedTransaction for event subscriber"),
        }

        // Non-matching tx 1 in checkpoint 6, then checkpoint 6 completes (2 txs).
        service
            .handle_executed_transaction(executed_tx(1, 6, 2, vec![]))
            .await;
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 2))
            .await;
        shards[0].drain();

        assert!(matches!(
            cp_rx.try_recv().unwrap(),
            SubscriptionUpdate::Matched(matched) if matched.checkpoint.summary().sequence_number == 6
        ));
        assert!(tx_rx.try_recv().is_err());
        assert!(ev_rx.try_recv().is_err());

        // Next matching tx in checkpoint 7 carries the updated checkpoint-6 watermark.
        service
            .handle_executed_transaction(executed_tx(
                2,
                7,
                1,
                vec![sample_event(package, "EventA")],
            ))
            .await;
        shards[0].drain();

        let cp6_tip = SubscriptionTip {
            checkpoint: 6,
            network_total_transactions: 52,
        };
        match tx_rx.try_recv().unwrap() {
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                watermark_tip,
                ..
            } => {
                assert_eq!(transaction.checkpoint, 7);
                assert_eq!(watermark_tip, Some(cp6_tip));
            }
            _ => panic!("expected ExecutedTransaction in checkpoint 7"),
        }
        match ev_rx.try_recv().unwrap() {
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                watermark_tip,
                ..
            } => {
                assert_eq!(transaction.checkpoint, 7);
                assert_eq!(watermark_tip, Some(cp6_tip));
            }
            _ => panic!("expected ExecutedTransaction event in checkpoint 7"),
        }
    }

    #[tokio::test]
    async fn validator_checkpoint_completion_waits_for_executed_tx_barrier() {
        let (mut service, mut shards) = validator_test_service(1);

        // Filtered tx sub matches nothing; interval=1 makes checkpoint completion
        // immediately observable via WatermarkTick.
        let mut tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(9), false)),
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 5,
                tx_hi: 50
            }
        ));

        // Tx 0 of checkpoint 6 executes, then LocallyBuiltCheckpoint(6) arrives
        // with barrier=2 before tx 1 drains from executed_tx_mailbox.
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 2))
            .await;
        shards[0].drain();

        // Watermark and `delivered_height` must not advance to checkpoint 6 until seq 1 arrives.
        assert!(tx_rx.try_recv().is_err());
        assert_eq!(service.completed_tx_tip, Some(VALIDATOR_START_TIP));
        assert_eq!(
            *service.delivered_height.borrow(),
            GroupHeight::Ready(VALIDATOR_START_TIP.checkpoint)
        );

        // Seq 1 arrives, satisfying barrier=2 and releasing checkpoint 6 completion.
        service
            .handle_executed_transaction(executed_tx(1, 6, 2, vec![]))
            .await;
        shards[0].drain();

        assert_eq!(
            service.completed_tx_tip,
            Some(SubscriptionTip {
                checkpoint: 6,
                network_total_transactions: 52,
            })
        );
        assert_eq!(*service.delivered_height.borrow(), GroupHeight::Ready(6));
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 6,
                tx_hi: 52
            }
        ));
    }

    #[tokio::test]
    async fn validator_mid_checkpoint_registration_enters_cleanly_at_next_checkpoint() {
        let (mut service, mut shards) = validator_test_service(25);

        // Checkpoint 6 starts executing before the subscriber connects
        // (publisher raises next_untouched_checkpoint to 7 before reserving).
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;

        let mut tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert_eq!(
            service.counters.total_tx_and_event.load(Ordering::SeqCst),
            1
        );

        // No eager start tick yet: subscriber enters cleanly at checkpoint 7.
        assert!(tx_rx.try_recv().is_err());

        // Remaining tx of checkpoint 6 is skipped.
        service
            .handle_executed_transaction(executed_tx(1, 6, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(tx_rx.try_recv().is_err());

        // A tx of checkpoint 7 executes before checkpoint 6 finishes building:
        // delivered with `watermark_tip: None` so the gRPC stream holds it
        // behind checkpoint 6's start tick.
        service
            .handle_executed_transaction(executed_tx(2, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                watermark_tip: None,
                ..
            } if transaction.checkpoint == 7 && transaction.sequence_number == 2
        ));

        // Checkpoint 6 completes: subscriber gets its initial WatermarkTick(6, 52).
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 2))
            .await;
        shards[0].drain();
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 6,
                tx_hi: 52
            }
        ));

        // Next tx of checkpoint 7 arrives with watermark_tip = Some(tip(6, 52)).
        service
            .handle_executed_transaction(executed_tx(3, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                watermark_tip: Some(SubscriptionTip {
                    checkpoint: 6,
                    network_total_transactions: 52,
                }),
                ..
            } if transaction.checkpoint == 7 && transaction.sequence_number == 3
        ));
    }

    #[tokio::test]
    async fn validator_executed_tx_gap_drops_only_tx_and_event_subscribers() {
        let (mut service, mut shards) = validator_test_service(25);

        let mut cp_rx = register(&mut service, unfiltered()).await.unwrap();
        let mut tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        let mut ev_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        // Consume eager start ticks.
        let _ = tx_rx.try_recv().unwrap();
        let _ = ev_rx.try_recv().unwrap();

        // Seq 0 succeeds; consume it before seq 2 skips seq 1.
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { .. }
        ));

        service
            .handle_executed_transaction(executed_tx(2, 6, 1, vec![]))
            .await;
        shards[0].drain();

        assert_eq!(
            tx_rx.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            ev_rx.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            1
        );
        assert_eq!(terminations(&service.metrics, "event", "source_gap"), 1);

        // Checkpoint subscriber stays alive and receives checkpoint 6.
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 53, 3, 3))
            .await;
        shards[0].drain();
        assert!(matches!(
            cp_rx.try_recv().unwrap(),
            SubscriptionUpdate::Matched(matched) if matched.checkpoint.summary().sequence_number == 6
        ));
        // Checkpoint 6 re-established completed_tx_tip for new subscribers.
        let mut tx_rx2 = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        assert!(matches!(
            tx_rx2.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 6,
                tx_hi: 53
            }
        ));
    }

    /// A subscriber that registers while `completed_tx_tip` is unknown after a
    /// gap has not emitted any frame, so a second gap before any checkpoint
    /// completes keeps it alive and it starts cleanly after the gap.
    #[tokio::test]
    async fn validator_executed_tx_gap_preserves_unstarted_reconnecting_subscribers() {
        let (mut service, mut shards) = validator_test_service(25);

        // Gap #1 (seq 1 missing) clears `completed_tx_tip`.
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        service
            .handle_executed_transaction(executed_tx(2, 6, 1, vec![]))
            .await;
        assert_eq!(service.completed_tx_tip, None);
        assert_eq!(
            service
                .metrics
                .executed_tx_gaps_total
                .with_label_values(&["sequence_break"])
                .get(),
            1
        );

        // Sub reconnects before any checkpoint completes: no entry, no frame.
        let mut sub = register(&mut service, all_transactions()).await.unwrap();
        shards[0].drain();
        assert!(sub.try_recv().is_err());

        // Gap #2 (seq 3 missing) keeps the unstarted sub, which skips seq 4.
        service
            .handle_executed_transaction(executed_tx(4, 6, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(sub.try_recv().is_err());
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            0
        );
        assert_eq!(
            service
                .metrics
                .executed_tx_gaps_total
                .with_label_values(&["sequence_break"])
                .get(),
            2
        );

        // Checkpoint 6 completes: sub establishes entry at checkpoint 7 and
        // receives its clean start frame.
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 55, 5, 5))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick { checkpoint: 6, .. }
        ));

        service
            .handle_executed_transaction(executed_tx(5, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 7 && transaction.sequence_number == 5
        ));
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            0
        );
    }

    /// A subscriber admitted mid-checkpoint with an entry but no frame yet
    /// survives a gap: its entry resets and re-anchors past any damaged
    /// checkpoint instead of keeping its pre-gap `min_checkpoint`.
    #[tokio::test]
    async fn validator_executed_tx_gap_preserves_unstarted_mid_checkpoint_subscriber() {
        let (mut service, mut shards) = validator_test_service(25);

        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;

        // Sub joins mid-checkpoint 6, entering at checkpoint 7 with no frame.
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        let mut sub = register(&mut service, all_transactions()).await.unwrap();
        shards[0].drain();
        assert!(sub.try_recv().is_err());

        // Checkpoint 7 also starts executing (advancing next_untouched to 8),
        // and its slot 1 is lost in the gap before seq 2 (cp 6) arrives.
        // Unstarted sub survives with its entry reset so it re-anchors past
        // damaged checkpoint 7 instead of keeping min_checkpoint = 7.
        service
            .next_untouched_checkpoint
            .fetch_max(8, Ordering::SeqCst);
        service
            .handle_executed_transaction(executed_tx(2, 6, 1, vec![]))
            .await;
        shards[0].drain();
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            0
        );
        assert!(sub.try_recv().is_err());

        // Checkpoint 6 completes: sub re-anchors at next_untouched (8), so it
        // waits past damaged checkpoint 7 without receiving a start tick or
        // checkpoint 7's surviving tx.
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 53, 3, 3))
            .await;
        shards[0].drain();
        assert!(sub.try_recv().is_err());

        service
            .handle_executed_transaction(executed_tx(3, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(sub.try_recv().is_err());

        // Incomplete checkpoint 7 completes (1 of 2 emitted): sub survives and
        // receives its clean start frame at checkpoint 7, then receives
        // checkpoint 8.
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(7, 55, 2, 4))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick { checkpoint: 7, .. }
        ));

        service
            .handle_executed_transaction(executed_tx(4, 8, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 8 && transaction.sequence_number == 4
        ));
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            0
        );
    }

    /// A subscriber still awaiting its start frame that already received an
    /// item frame from a future checkpoint has observed the stream, so a gap
    /// drops it.
    #[tokio::test]
    async fn validator_executed_tx_gap_drops_subscriber_with_future_item_before_start() {
        let (mut service, mut shards) = validator_test_service(25);

        // Sub enters at checkpoint 7 and still needs its start frame.
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        let mut sub = register(&mut service, all_transactions()).await.unwrap();
        shards[0].drain();
        assert!(sub.try_recv().is_err());

        // Seq 0 in checkpoint 7 reaches sub ahead of its start frame.
        service
            .handle_executed_transaction(executed_tx(0, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction {
                transaction,
                watermark_tip: None,
                ..
            } if transaction.sequence_number == 0
        ));

        // Gap (seq 1 missing) drops sub before seq 2 is delivered.
        service
            .handle_executed_transaction(executed_tx(2, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert_eq!(
            sub.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            1
        );
    }

    /// A tail drop on checkpoint completion removes started filtered
    /// transaction and event subscribers cleanly from their anchor tables,
    /// keeps unstarted subscribers sharing the exact same filter keys alive
    /// and re-anchored, delivers matching post-gap traffic to them, and drops
    /// them on a subsequent gap once they have started.
    #[tokio::test]
    async fn validator_tail_drop_clears_started_filtered_and_preserves_unstarted_filtered() {
        let (mut service, mut shards) = validator_test_service(25);
        let (_tx_sender, tx_mailbox) = mpsc::channel(16);
        service.executed_tx_mailbox = Some(tx_mailbox);

        let package = AccountAddress::random();
        let event_type = format!("{}::mod_t::EventA", package.to_canonical_string(true));
        let tx_spec = || SubscriptionSpec {
            kind: SubscriptionKind::Transactions,
            query: Some(sender_query(addr(1), false)),
        };
        let ev_spec = || SubscriptionSpec {
            kind: SubscriptionKind::Events,
            query: Some(event_type_query(&event_type)),
        };

        // Started filtered tx & event subscribers receive eager start ticks.
        let mut started_tx = register(&mut service, tx_spec()).await.unwrap();
        let mut started_ev = register(&mut service, ev_spec()).await.unwrap();
        shards[0].drain();
        let _ = started_tx.try_recv().unwrap();
        let _ = started_ev.try_recv().unwrap();

        // Checkpoint 6 starts executing; unstarted filtered subscribers join
        // mid-checkpoint on the exact same filter keys.
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        let mut unstarted_tx = register(&mut service, tx_spec()).await.unwrap();
        let mut unstarted_ev = register(&mut service, ev_spec()).await.unwrap();
        shards[0].drain();
        assert!(unstarted_tx.try_recv().is_err());
        assert!(unstarted_ev.try_recv().is_err());

        // Seq 0 arrives; seq 1 is dropped at the tail before cp 6 (barrier=2)
        // completes, firing `ClearExecuted` and `ExecutedCheckpointComplete`
        // in the same flush.
        service
            .handle_executed_transaction(executed_tx(
                0,
                6,
                1,
                vec![sample_event(package, "EventA")],
            ))
            .await;
        shards[0].drain();
        assert!(matches!(
            started_tx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.sequence_number == 0
        ));
        assert!(matches!(
            started_ev.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.sequence_number == 0
        ));

        service.drained_seq.store(2, Ordering::Release);
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 2))
            .await;
        shards[0].drain();

        // Started subscribers terminate immediately with SourceGap.
        assert_eq!(
            started_tx.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            started_ev.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            1
        );
        assert_eq!(terminations(&service.metrics, "event", "source_gap"), 1);
        assert_eq!(
            service
                .metrics
                .executed_tx_gaps_total
                .with_label_values(&["tail_drop"])
                .get(),
            1
        );

        // Unstarted filtered subscribers survived, re-anchored at cp 7, and
        // received their start tick for cp 6.
        assert!(matches!(
            unstarted_tx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick { checkpoint: 6, .. }
        ));
        assert!(matches!(
            unstarted_ev.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick { checkpoint: 6, .. }
        ));

        // A matching tx+event in cp 7 exercises the anchor tables after
        // removing the started subscribers and delivers to both survivors.
        service
            .handle_executed_transaction(executed_tx(
                2,
                7,
                1,
                vec![sample_event(package, "EventA")],
            ))
            .await;
        shards[0].drain();
        assert!(matches!(
            unstarted_tx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 7 && transaction.sequence_number == 2
        ));
        assert!(matches!(
            unstarted_ev.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 7 && transaction.sequence_number == 2
        ));

        // Now that both survivors have started, a subsequent gap drops them.
        service
            .handle_executed_transaction(executed_tx(
                4,
                7,
                1,
                vec![sample_event(package, "EventA")],
            ))
            .await;
        shards[0].drain();
        assert_eq!(
            unstarted_tx.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            unstarted_ev.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            2
        );
        assert_eq!(terminations(&service.metrics, "event", "source_gap"), 2);
    }

    #[tokio::test]
    async fn executed_gap_log_throttle_suppresses_within_interval() {
        let (mut service, _shards) = validator_test_service(25);

        assert_eq!(service.take_executed_gap_log_suppressed(), Some(0));
        assert_eq!(service.take_executed_gap_log_suppressed(), None);
        assert_eq!(service.take_executed_gap_log_suppressed(), None);

        service.last_executed_gap_log = Some(Instant::now() - EXECUTED_GAP_LOG_INTERVAL);
        assert_eq!(service.take_executed_gap_log_suppressed(), Some(2));
        assert_eq!(service.take_executed_gap_log_suppressed(), None);
    }

    /// A checkpoint whose barrier clears with fewer emitted transactions than
    /// its summary contains drops subscribers expecting that checkpoint with
    /// `SourceGap` while letting subscribers entering strictly after it start
    /// cleanly.
    #[tokio::test]
    async fn validator_incomplete_checkpoint_drops_only_affected_subscribers() {
        let (mut service, mut shards) = validator_test_service(1);

        // Sub A enters at checkpoint 6 (expects all of checkpoint 6).
        let mut sub_a = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        let _ = sub_a.try_recv().unwrap();

        // Only 1 of checkpoint 6's 2 transactions was emitted before Sub B joins.
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        shards[0].drain();
        let _ = sub_a.try_recv().unwrap();

        // Sub B joins mid-checkpoint 6, so it enters cleanly at checkpoint 7.
        let mut sub_b = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert!(sub_b.try_recv().is_err());

        // Checkpoint 6's barrier clears (barrier=1) with 2 expected txs but only 1 emitted.
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 1))
            .await;
        shards[0].drain();

        // Sub A (min_checkpoint=6) is dropped with SourceGap instead of seeing a
        // watermark claiming checkpoint 6 complete.
        assert_eq!(
            sub_a.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            1
        );

        // Sub B (min_checkpoint=7) never expected checkpoint 6 and receives its
        // clean initial progress frame at checkpoint 6.
        assert!(matches!(
            sub_b.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 6,
                tx_hi: 52
            }
        ));
    }

    /// When a dropped transaction belonged to checkpoint C (ahead of C-1) and
    /// the publisher already recorded C in `next_untouched_checkpoint`, a
    /// subscriber reconnecting after C-1 completes enters cleanly at C+1
    /// instead of C.
    #[tokio::test]
    async fn validator_gap_in_later_checkpoint_prevents_reentry_at_incomplete_checkpoint() {
        let (mut service, mut shards) = validator_test_service(25);

        // Seq 0 (cp 6) executes; seq 1 (cp 7) started execution (bumping
        // next_untouched_checkpoint to 8) and was dropped before reaching the
        // service; seq 2 (cp 6) exposes the gap.
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        service
            .next_untouched_checkpoint
            .fetch_max(8, Ordering::SeqCst);
        service
            .handle_executed_transaction(executed_tx(2, 6, 2, vec![]))
            .await;

        // Checkpoint 6 completes, re-establishing completed_tx_tip = Some(6).
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 3))
            .await;
        shards[0].drain();

        // Reconnecting subscriber must NOT enter at incomplete checkpoint 7:
        // no eager tick at 6, skips remaining tx of 7, starts cleanly at 8.
        let mut tx_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert!(tx_rx.try_recv().is_err());

        service
            .handle_executed_transaction(executed_tx(3, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(tx_rx.try_recv().is_err());

        // Checkpoint 7 completes (incomplete: 1 of 2 emitted); subscriber entering
        // at 8 stays alive and receives its initial WatermarkTick(7).
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(7, 54, 2, 4))
            .await;
        shards[0].drain();
        assert!(matches!(
            tx_rx.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 7,
                tx_hi: 54
            }
        ));
    }

    /// After an unclean shutdown where `highest_committed_checkpoint` (6) ran
    /// ahead of `highest_executed_checkpoint` (5), `spawn` seeds
    /// `next_untouched_checkpoint` to 7 so subscribers connecting at startup
    /// skip pre-committed checkpoint 6 and start cleanly at checkpoint 7.
    #[tokio::test]
    async fn validator_startup_highest_committed_skips_precommitted_checkpoints() {
        let (channels, handle) = SubscriptionService::build_for_locally_built_checkpoints(
            &prometheus::Registry::new(),
            Some(25),
            None,
            Some(1),
            Some(VALIDATOR_START_TIP),
            Some(6),
        );
        assert_eq!(channels.next_untouched_checkpoint.load(Ordering::SeqCst), 7);

        let mut tx_rx = handle
            .register_subscription(SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            })
            .await
            .unwrap();
        // No eager tick at checkpoint 5 because checkpoint 6 was pre-committed.
        assert!(tx_rx.try_recv().is_err());

        // Checkpoint 6 replays from RocksDB with 0 newly-executed transactions
        // (barrier=0, tx_count=2). Because the subscriber enters at 7, it stays
        // alive and receives its clean initial WatermarkTick(6).
        let cp6 = match locally_built_checkpoint_with_barrier(6, 52, 2, 0) {
            SubscriptionCheckpoint::LocallyBuilt(cp) => cp,
            SubscriptionCheckpoint::Certified(_) => unreachable!(),
        };
        channels.checkpoint_sender.send(cp6).unwrap();

        let update = tokio::time::timeout(Duration::from_secs(5), tx_rx.recv())
            .await
            .expect("initial progress frame arrives after pre-committed checkpoint")
            .expect("subscriber stays open");
        assert!(matches!(
            update,
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 6,
                tx_hi: 52
            }
        ));
    }

    /// A dropped or cancelled tail slot with zero active per-transaction
    /// subscribers must still allow `pending_completed_checkpoints` to drain
    /// via `drained_seq`, so subsequent checkpoints advance `completed_tx_tip`
    /// and new subscribers connect cleanly without wedging or hitting a
    /// spurious `SourceGap`.
    #[tokio::test]
    async fn validator_dropped_tail_slot_with_zero_subscribers_recovers() {
        let (channels, handle) = SubscriptionService::build_for_locally_built_checkpoints(
            &prometheus::Registry::new(),
            Some(25),
            None,
            Some(2),
            Some(VALIDATOR_START_TIP),
            None,
        );
        let mut cp_rx = handle.register_subscription(unfiltered()).await.unwrap();
        assert_eq!(
            channels
                .active_tx_and_event_subscribers
                .load(Ordering::SeqCst),
            0
        );

        // Slots 0 and 1 were dropped/cancelled (drained_seq == 2) with zero
        // active tx/event subscribers and nothing queued in executed_tx_mailbox.
        channels
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        channels.drained_seq.store(2, Ordering::Release);

        let cp6 = match locally_built_checkpoint_with_barrier(6, 52, 2, 2) {
            SubscriptionCheckpoint::LocallyBuilt(cp) => cp,
            SubscriptionCheckpoint::Certified(_) => unreachable!(),
        };
        channels.checkpoint_sender.send(cp6).unwrap();
        let cp7 = match locally_built_checkpoint_with_barrier(7, 53, 1, 2) {
            SubscriptionCheckpoint::LocallyBuilt(cp) => cp,
            SubscriptionCheckpoint::Certified(_) => unreachable!(),
        };
        channels.checkpoint_sender.send(cp7).unwrap();

        // Wait until checkpoint 7 has been dispatched; admission then runs
        // strictly after `handle_checkpoint(cp7)` and its barrier flush.
        for expected_cp in [6, 7] {
            let update = tokio::time::timeout(Duration::from_secs(5), cp_rx.recv())
                .await
                .expect("checkpoint delivered")
                .unwrap();
            assert!(matches!(
                update,
                SubscriptionUpdate::Matched(matched)
                    if matched.checkpoint.summary().sequence_number == expected_cp
            ));
        }
        assert_eq!(
            channels
                .active_tx_and_event_subscribers
                .load(Ordering::SeqCst),
            0
        );

        let mut sub_b = handle
            .register_subscription(SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            sub_b.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 7,
                tx_hi: 53,
            }
        ));

        channels
            .next_untouched_checkpoint
            .fetch_max(9, Ordering::SeqCst);
        channels
            .executed_tx_sender
            .send(executed_tx(2, 8, 1, vec![]))
            .await
            .unwrap();
        channels.drained_seq.store(3, Ordering::Release);

        let update = tokio::time::timeout(Duration::from_secs(5), sub_b.recv())
            .await
            .expect("sub B receives post-recovery tx")
            .expect("sub B stays open without spurious SourceGap");
        assert!(matches!(
            update,
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 8 && transaction.sequence_number == 2
        ));
    }

    /// A dropped tail slot while a subscriber is still active drops that
    /// subscriber with `SourceGap` when the checkpoint barrier clears via
    /// `drained_seq`, and lets a subsequent subscriber enter cleanly.
    #[tokio::test]
    async fn validator_dropped_tail_slot_drops_active_subscriber_and_recovers() {
        let (mut service, mut shards) = validator_test_service(25);
        let (_tx_sender, tx_mailbox) = mpsc::channel(16);
        service.executed_tx_mailbox = Some(tx_mailbox);

        let mut sub_a = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert!(matches!(
            sub_a.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 5,
                tx_hi: 50
            }
        ));

        // Slot 0 arrives normally; slot 1 is dropped, so drained_seq == 2 and
        // the mailbox is empty when checkpoint 6 (barrier=2) completes.
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub_a.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.sequence_number == 0
        ));
        service.drained_seq.store(2, Ordering::Release);

        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 2))
            .await;
        shards[0].drain();

        assert_eq!(
            sub_a.recv().await.err(),
            Some(SubscriptionTerminationReason::SourceGap)
        );
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            1
        );

        // New subscriber after cp 6 starts cleanly at cp 7 and receives seq 2.
        let mut sub_b = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert!(matches!(
            sub_b.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 6,
                tx_hi: 52
            }
        ));
        service
            .handle_executed_transaction(executed_tx(2, 7, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            sub_b.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 7 && transaction.sequence_number == 2
        ));
    }

    /// When dropped tail slots span past checkpoint 6's barrier into checkpoint
    /// 7 (`drained_seq > barrier`), tail teardown advances `next_executed_tx_seq`
    /// to `drained_seq` so a new subscriber entering at checkpoint 8 does not
    /// suffer a spurious second `SourceGap` when checkpoint 7's surviving slot
    /// arrives.
    #[tokio::test]
    async fn validator_dropped_tail_across_checkpoints_advances_to_drained_seq() {
        let (mut service, mut shards) = validator_test_service(25);
        let (_tx_sender, tx_mailbox) = mpsc::channel(16);
        service.executed_tx_mailbox = Some(tx_mailbox);

        // Checkpoint 6 (barrier=2): slot 0 arrives; slot 1 drops.
        // Checkpoint 7 (barrier=5): slots 2 and 3 also drop (raising
        // next_untouched_checkpoint to 8), leaving drained_seq == 4 while slot
        // 4 is still in flight.
        service
            .next_untouched_checkpoint
            .fetch_max(8, Ordering::SeqCst);
        service
            .handle_executed_transaction(executed_tx(0, 6, 1, vec![]))
            .await;
        service.drained_seq.store(4, Ordering::Release);

        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 52, 2, 2))
            .await;
        shards[0].drain();

        // New subscriber connects after cp 6: enters cleanly at checkpoint 8.
        let mut sub_b = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        shards[0].drain();
        assert!(sub_b.try_recv().is_err());

        // Slot 4 of checkpoint 7 arrives and checkpoint 7 completes: sub_b must
        // stay alive (no spurious SourceGap) and receive WatermarkTick(7).
        service
            .handle_executed_transaction(executed_tx(4, 7, 1, vec![]))
            .await;
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(7, 55, 3, 5))
            .await;
        shards[0].drain();

        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            0
        );
        assert!(matches!(
            sub_b.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 7,
                tx_hi: 55,
            }
        ));
    }

    /// Multi-shard validator dispatch skips shards with zero per-transaction
    /// subscribers while delivering exact matches to filtered and unfiltered
    /// subscribers on populated shards.
    #[tokio::test]
    async fn validator_multi_shard_skips_empty_shards_and_delivers_filtered_and_unfiltered() {
        let (mut service, mut shards) = validator_test_service(25);
        // Add 3 extra empty shards (4 total).
        for _ in 0..3 {
            let (sender, mailbox) = mpsc::channel(SHARD_MAILBOX_SIZE);
            service.shards.push(sender);
            service
                .shard_executed_counts
                .push(Arc::new(AtomicUsize::new(0)));
            shards.push(SubscriptionShard {
                mailbox,
                matcher: matcher::SubscriptionMatcher::default(),
                executed_matcher: matcher::ExecutedSubscriptionMatcher::default(),
                watermark_interval: 25,
            });
        }

        // Register one filtered subscriber (lands on shard 0) and one unfiltered
        // subscriber (lands on shard 1); shards 2 and 3 stay empty.
        let mut filtered_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: Some(sender_query(addr(1), false)),
            },
        )
        .await
        .unwrap();
        let mut unfiltered_rx = register(
            &mut service,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query: None,
            },
        )
        .await
        .unwrap();
        for shard in &mut shards {
            shard.drain();
        }
        let _ = filtered_rx.try_recv().unwrap();
        let _ = unfiltered_rx.try_recv().unwrap();

        // Send a non-matching tx (sender 2) and a matching tx (sender 1).
        service
            .handle_executed_transaction(executed_tx(0, 6, 2, vec![]))
            .await;
        service
            .handle_executed_transaction(executed_tx(1, 6, 1, vec![]))
            .await;

        // Empty shards 2 and 3 received zero ShardMsg traffic.
        assert!(shards[2].mailbox.try_recv().is_err());
        assert!(shards[3].mailbox.try_recv().is_err());

        shards[0].drain();
        shards[1].drain();
        assert!(matches!(
            filtered_rx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.sequence_number == 1
        ));
        assert!(filtered_rx.try_recv().is_err());
        assert!(matches!(
            unfiltered_rx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.sequence_number == 0
        ));
        assert!(matches!(
            unfiltered_rx.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.sequence_number == 1
        ));
    }

    /// Eviction frees buffered updates synchronously before the receiver is
    /// polled and surfaces the termination reason on the next `recv`.
    #[tokio::test]
    async fn evicted_receiver_discards_buffered_updates_immediately() {
        // FellBehind on per-tx executed stream: fill the 4,096-slot channel,
        // overflow on the 4,097th item, and verify recv() immediately returns
        // FellBehind without draining the buffered items.
        let (mut service, mut shards) = validator_test_service(25);
        let mut slow_rx = register(&mut service, all_transactions()).await.unwrap();
        shards[0].drain();
        // Keep the eager start tick in the channel (1 item), then push
        // PER_TX_SUBSCRIPTION_CHANNEL_SIZE more items (draining the shard
        // periodically so the shard mailbox itself does not fill) so the final
        // item overflows the subscriber's channel.
        let tx_template = executed_tx(0, 6, 1, vec![]);
        let mut first_buffered_tx = None;
        for seq in 0..(PER_TX_SUBSCRIPTION_CHANNEL_SIZE as u64 - 1) {
            let tx = Arc::new(LocallyExecutedTransaction {
                sequence_number: seq,
                checkpoint: 6,
                transaction: tx_template.transaction.clone(),
                object_set: tx_template.object_set.clone(),
            });
            if seq == 0 {
                first_buffered_tx = Some(Arc::clone(&tx));
            }
            service.handle_executed_transaction(tx).await;
            if seq % 32 == 31 {
                shards[0].drain();
            }
        }
        shards[0].drain();
        let first_buffered_tx = first_buffered_tx.unwrap();
        // Before overflow (1 start tick + 4,095 txs = full 4,096-slot queue),
        // the subscriber's queue holds a second strong ref.
        assert_eq!(Arc::strong_count(&first_buffered_tx), 2);

        let overflow_tx = Arc::new(LocallyExecutedTransaction {
            sequence_number: PER_TX_SUBSCRIPTION_CHANNEL_SIZE as u64 - 1,
            checkpoint: 6,
            transaction: tx_template.transaction.clone(),
            object_set: tx_template.object_set.clone(),
        });
        service.handle_executed_transaction(overflow_tx).await;
        shards[0].drain();
        assert_eq!(
            terminations(&service.metrics, "transaction", "fell_behind"),
            1
        );
        // Eviction released all buffered updates synchronously even before
        // `slow_rx` is polled or dropped (e.g. during an HTTP/2 flow-control stall).
        assert_eq!(Arc::strong_count(&first_buffered_tx), 1);
        assert_eq!(
            slow_rx.recv().await.err(),
            Some(SubscriptionTerminationReason::FellBehind)
        );
    }

    /// On a sequence break, `handle_executed_transaction` drains stale buffered
    /// transactions from `executed_tx_mailbox` without fanning them out to
    /// shards, so an unstarted subscriber recovers cleanly at the next
    /// completed checkpoint instead of grinding through orphaned chunks.
    #[tokio::test]
    async fn validator_sequence_break_drains_stale_mailbox_without_fanout_and_recovers_unstarted() {
        let (mut service, mut shards) = validator_test_service(25);
        let (tx_sender, tx_mailbox) = mpsc::channel(64);
        service.executed_tx_mailbox = Some(tx_mailbox);

        // Unstarted subscriber joins mid-checkpoint 6 (entry = cp 7, no frame).
        service
            .next_untouched_checkpoint
            .fetch_max(7, Ordering::SeqCst);
        let mut unstarted = register(&mut service, all_transactions()).await.unwrap();
        shards[0].drain();
        assert!(unstarted.try_recv().is_err());

        // Buffer stale transactions from older gap chunks in `executed_tx_mailbox`
        // (spanning seq 10..20 across checkpoints 6..8, with an internal gap).
        for (seq, cp) in [(10, 6), (11, 6), (15, 7), (16, 7), (20, 8)] {
            tx_sender.try_send(executed_tx(seq, cp, 1, vec![])).unwrap();
        }
        service
            .next_untouched_checkpoint
            .fetch_max(9, Ordering::SeqCst);

        // Trigger sequence break with seq 5 (expected 0).
        service
            .handle_executed_transaction(executed_tx(5, 6, 1, vec![]))
            .await;

        // The entire stale mailbox was drained in one shot, `next_executed_tx_seq`
        // jumped past seq 20, and only `ClearExecuted` (no `ExecutedTransaction`
        // messages) was sent to the shard.
        assert!(service.executed_tx_mailbox.as_ref().unwrap().is_empty());
        assert_eq!(service.next_executed_tx_seq, 21);
        assert_eq!(
            service
                .metrics
                .executed_tx_gaps_total
                .with_label_values(&["sequence_break"])
                .get(),
            1
        );
        let mut shard_msgs = 0usize;
        while let Ok(msg) = shards[0].mailbox.try_recv() {
            assert!(
                matches!(msg, ShardMsg::ClearExecuted),
                "sequence break must not fan out orphaned transactions to shards"
            );
            shard_msgs += 1;
            shards[0].handle_msg(msg);
        }
        assert_eq!(shard_msgs, 1);
        assert_eq!(
            terminations(&service.metrics, "transaction", "source_gap"),
            0
        );

        // Checkpoints 6, 7, and 8 complete sequentially with incomplete tx
        // counts (their txs were drained): unstarted subscriber stays alive
        // across 6 and 7, anchors at checkpoint 9, and emits its clean start
        // frame at checkpoint 8.
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(6, 60, 5, 12))
            .await;
        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(7, 70, 5, 17))
            .await;
        shards[0].drain();
        assert!(unstarted.try_recv().is_err());

        service
            .handle_checkpoint(locally_built_checkpoint_with_barrier(8, 80, 5, 21))
            .await;
        shards[0].drain();
        assert!(matches!(
            unstarted.try_recv().unwrap(),
            SubscriptionUpdate::WatermarkTick {
                checkpoint: 8,
                tx_hi: 80
            }
        ));

        // Live checkpoint 9 transaction (seq 21) is delivered cleanly.
        service
            .handle_executed_transaction(executed_tx(21, 9, 1, vec![]))
            .await;
        shards[0].drain();
        assert!(matches!(
            unstarted.try_recv().unwrap(),
            SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                if transaction.checkpoint == 9 && transaction.sequence_number == 21
        ));
    }

    #[tokio::test]
    async fn receiver_yields_cooperatively_after_coop_budget() {
        use std::task::Poll;

        tokio::spawn(async {
            const TOTAL: usize = 200;
            let (sender, mut rx) = subscriber_channel(TOTAL);
            for i in 0..(TOTAL as u64) {
                sender
                    .try_send(SubscriptionUpdate::WatermarkTick {
                        checkpoint: i,
                        tx_hi: i,
                    })
                    .unwrap();
            }

            // Within a single executor turn, `recv()` consumes Tokio's coop
            // budget and then stays Pending across repeated polls (such as
            // tonic's EncodedBytes flush followed by hyper's re-poll).
            let popped = std::future::poll_fn(|cx| {
                let mut popped = 0usize;
                loop {
                    let mut fut = std::pin::pin!(rx.recv());
                    match fut.as_mut().poll(cx) {
                        Poll::Ready(Ok(SubscriptionUpdate::WatermarkTick {
                            checkpoint, ..
                        })) => {
                            assert_eq!(checkpoint, popped as u64);
                            popped += 1;
                            assert!(popped < TOTAL, "recv must yield before draining {TOTAL}");
                        }
                        Poll::Ready(_) => panic!("unexpected update or termination"),
                        Poll::Pending => {
                            // A second poll of the same future in the same turn
                            // must still return Pending.
                            assert!(fut.as_mut().poll(cx).is_pending());
                            return Poll::Ready(popped);
                        }
                    }
                }
            })
            .await;
            assert!(popped > 0 && popped < TOTAL);

            // After returning to the executor, the next item is delivered cleanly.
            let next = rx.recv().await.unwrap();
            assert!(matches!(
                next,
                SubscriptionUpdate::WatermarkTick { checkpoint, .. } if checkpoint == popped as u64
            ));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn validator_executed_tx_queue_metrics_track_mailbox_len_and_dispatcher_lag() {
        // 1. Direct collector check for live non-zero mailbox occupancy without
        // racing against a running dispatcher task.
        let direct_registry = prometheus::Registry::new();
        let (tx, mut rx_direct) = mpsc::channel(8);
        let drained = Arc::new(AtomicU64::new(3));
        let next_seq = Arc::new(AtomicU64::new(0));
        direct_registry
            .register(Box::new(ExecutedTxQueueCollector::new(
                tx.downgrade(),
                Arc::clone(&drained),
                Arc::clone(&next_seq),
            )))
            .unwrap();
        let gauge_in = |reg: &prometheus::Registry, name: &str| -> i64 {
            reg.gather()
                .into_iter()
                .find(|family| family.name() == name)
                .unwrap_or_else(|| panic!("missing gauge {name}"))
                .get_metric()[0]
                .get_gauge()
                .value() as i64
        };
        for seq in 0..3 {
            tx.try_send(executed_tx(seq, 6, 1, vec![])).unwrap();
        }
        assert_eq!(
            gauge_in(&direct_registry, "subscription_executed_tx_mailbox_len"),
            3
        );
        assert_eq!(
            gauge_in(&direct_registry, "subscription_executed_tx_dispatcher_lag"),
            3
        );
        let _ = rx_direct.try_recv().unwrap();
        next_seq.store(1, Ordering::Release);
        assert_eq!(
            gauge_in(&direct_registry, "subscription_executed_tx_mailbox_len"),
            2
        );
        assert_eq!(
            gauge_in(&direct_registry, "subscription_executed_tx_dispatcher_lag"),
            2
        );
        drop(tx);
        assert_eq!(
            gauge_in(&direct_registry, "subscription_executed_tx_mailbox_len"),
            0
        );

        // 2. End-to-end check on a live validator SubscriptionService.
        let registry = prometheus::Registry::new();
        let (channels, handle) = SubscriptionService::build_for_locally_built_checkpoints(
            &registry,
            Some(25),
            None,
            Some(1),
            Some(VALIDATOR_START_TIP),
            None,
        );
        let gap_counter = |kind: &str| -> u64 {
            registry
                .gather()
                .into_iter()
                .find(|family| family.name() == "subscription_executed_tx_gaps_total")
                .expect("subscription_executed_tx_gaps_total registered")
                .get_metric()
                .iter()
                .find(|metric| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.name() == "kind" && label.value() == kind)
                })
                .unwrap_or_else(|| panic!("missing kind={kind} series"))
                .get_counter()
                .value() as u64
        };

        assert_eq!(
            gauge_in(&registry, "subscription_executed_tx_mailbox_len"),
            0
        );
        assert_eq!(
            gauge_in(&registry, "subscription_executed_tx_dispatcher_lag"),
            0
        );
        assert_eq!(gap_counter("sequence_break"), 0);
        assert_eq!(gap_counter("tail_drop"), 0);

        let mut rx = handle
            .register_subscription(all_transactions())
            .await
            .unwrap();
        let _ = rx.recv().await.unwrap();

        channels.drained_seq.store(5, Ordering::Release);
        assert_eq!(
            gauge_in(&registry, "subscription_executed_tx_dispatcher_lag"),
            5
        );

        for seq in 0..3 {
            channels
                .executed_tx_sender
                .send(executed_tx(seq, 6, 1, vec![]))
                .await
                .unwrap();
        }
        for expected_seq in 0..3 {
            let update = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("executed tx delivered")
                .unwrap();
            assert!(matches!(
                update,
                SubscriptionUpdate::ExecutedTransaction { transaction, .. }
                    if transaction.sequence_number == expected_seq
            ));
        }
        assert_eq!(
            gauge_in(&registry, "subscription_executed_tx_mailbox_len"),
            0
        );
        assert_eq!(
            gauge_in(&registry, "subscription_executed_tx_dispatcher_lag"),
            2
        );

        // Dropping publisher channels must still shut down the service promptly
        // (WeakSender inside the collector does not hold the mailbox open).
        drop(channels);
        let term = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("service shuts down promptly")
            .err();
        assert_eq!(term, Some(SubscriptionTerminationReason::ServiceShutdown));
        assert_eq!(
            gauge_in(&registry, "subscription_executed_tx_mailbox_len"),
            0
        );
    }
}
