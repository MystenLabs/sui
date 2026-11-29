// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Consensus handler logic for encrypted transactions.
//!
//! An encrypted transaction is a user transaction whose programmable transaction is encrypted
//! to the random beacon key. The sender, gas payment and signature are in plaintext, so the
//! transaction passes the pre-consensus vote like any other.
//!
//! Encrypted transactions wait in a queue, with their gas coins locked. A full queue admits a new
//! transaction only if it pays a higher gas price than the cheapest queued transaction, which is
//! then cancelled. The handler drops the others before it locks their gas coins, so they pay
//! nothing and can be submitted again, as it does when the beacon key is not available.
//!
//! A slot opens at a commit `c` when the queue is not empty and the commit time is at least
//! `encrypted_transaction_slot_interval_ms` after the last slot. The slot selects the queued
//! transactions with the highest gas price, up to `encrypted_transaction_max_per_slot`, and
//! cancels the transactions that were queued for `encrypted_transaction_max_slots_waited` slots.
//! After commit `c` is pushed, each validator releases its key shares for the selected
//! transactions. Before the handler processes commit `c + 1`, it waits for the keys, waits until
//! every transaction scheduled so far has executed, decrypts the selected transactions, and
//! validates the decrypted programmable transactions against the executed state. The handler
//! schedules them first in commit `c + 1`, in order of gas price, and no later step reorders
//! them. Cancelled transactions, and transactions that do not decrypt or fail validation, run no
//! command and pay gas. The commit prologue records the keys of the others.
//!
//! When a certified checkpoint contains commit `c + 1`, the handler takes the keys from the
//! prologue in that checkpoint instead. Such a checkpoint exists when the node is behind or
//! replays commits after a restart. Its state can then be ahead of commit `c`, and peers may no
//! longer have the keys.
//!
//! The decrypted transaction skips the vote, so its inputs may only be pure values, shared
//! objects, packages and withdrawals from the sender's address balance. Owned objects other
//! than the gas payment are not locked by the vote. The checks that the vote makes for the other
//! inputs are made after decryption instead.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::sync::Arc;

use mysten_common::{ZipDebugEqIteratorExt, fatal};
use serde::{Deserialize, Serialize};
use sui_protocol_config::ProtocolConfig;
use sui_types::SUI_RANDOMNESS_STATE_OBJECT_ID;
use sui_types::accumulator_root::{AccumulatorObjId, AccumulatorValue};
use sui_types::balance::Balance;
use sui_types::base_types::{ObjectID, SequenceNumber, SuiAddress, TransactionDigest};
use sui_types::committee::EpochId;
use sui_types::deny_list_v1::check_coin_deny_list_v1_for_addresses;
use sui_types::deny_list_v2::check_coin_deny_list_v2_for_addresses;
use sui_types::encrypted_transaction::{
    EncryptedTransaction, EncryptedTransactionKey, key_from_bytes, key_to_bytes,
};
use sui_types::executable_transaction::{
    VerifiedExecutableTransaction, VerifiedExecutableTransactionWithAliases,
};
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::messages_consensus::{ConsensusDeterminedVersionAssignments, Round};
use sui_types::object::{Object, Owner};
use sui_types::storage::ObjectStore;
use sui_types::transaction::{
    CallArg, Command, FundsWithdrawalArg, ObjectArg, ProgrammableTransaction, Reservation,
    TransactionData, TransactionDataAPI, TransactionKind, WithAliases, WithdrawFrom,
};
use tokio::sync::{oneshot, watch};
use tracing::{info, warn};

use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use crate::authority::authority_per_epoch_store::consensus_quarantine::ConsensusCommitOutput;
use crate::authority::transaction_deferral::DeferralKey;
use crate::checkpoints::{CheckpointHeight, CheckpointStore};
use crate::consensus_handler::ConsensusCommitInfo;
use crate::epoch::randomness::DkgStatus;
use crate::execution_cache::writeback_cache::account_amount_from_object;
use crate::execution_cache::{ObjectCacheRead, TransactionCacheRead};

/// Derives the keys of encrypted transactions from the random beacon's key shares.
pub trait EncryptedTransactionKeys: Send + Sync {
    /// Starts deriving the keys of the commit at `commit_round`, or joins the derivation in
    /// progress. The receiver yields the keys for `id_messages` in order, once they are verified
    /// against the beacon public key.
    fn derive(
        &self,
        epoch: EpochId,
        commit_round: Round,
        id_messages: Vec<Vec<u8>>,
    ) -> oneshot::Receiver<Vec<EncryptedTransactionKey>>;
}

impl EncryptedTransactionKeys for sui_network::randomness::Handle {
    fn derive(
        &self,
        epoch: EpochId,
        commit_round: Round,
        id_messages: Vec<Vec<u8>>,
    ) -> oneshot::Receiver<Vec<EncryptedTransactionKey>> {
        self.derive_encrypted_transaction_keys(epoch, commit_round, id_messages)
    }
}

/// The state of the queue of encrypted transactions. It is persisted with each commit output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedTransactionQueue {
    /// The index that the next queued transaction gets. Indices give the queue order.
    next_index: u64,
    /// The commit timestamp of the last slot.
    last_slot_timestamp_ms: u64,
    /// For each of the last slots, oldest first, the value of `next_index` at the slot. A
    /// transaction with a lower index was in the queue at that slot. It holds at most
    /// `encrypted_transaction_max_slots_waited` entries.
    recent_slots: Vec<u64>,
}

impl EncryptedTransactionQueue {
    fn slot_is_due(&self, config: &ProtocolConfig, timestamp_ms: u64) -> bool {
        timestamp_ms
            >= self
                .last_slot_timestamp_ms
                .saturating_add(config.encrypted_transaction_slot_interval_ms())
    }

    fn open_slot(&mut self, config: &ProtocolConfig, timestamp_ms: u64) {
        self.last_slot_timestamp_ms = timestamp_ms;
        self.recent_slots.push(self.next_index);
        let excess = self
            .recent_slots
            .len()
            .saturating_sub(max_slots_waited(config));
        self.recent_slots.drain(..excess);
    }

    /// The number of the recent slots that the transaction at `index` was queued for.
    fn slots_waited(&self, index: u64) -> usize {
        self.recent_slots.iter().filter(|end| **end > index).count()
    }
}

/// The compressed keys of the encrypted transactions that execute their commands in a commit.
pub(crate) type PrologueKeys = Vec<(TransactionDigest, Vec<u8>)>;

pub(crate) fn is_encrypted(transaction: &VerifiedExecutableTransactionWithAliases) -> bool {
    let data = transaction.tx().transaction_data();
    data.kind().is_encrypted_transaction()
}

fn encrypted_part(
    transaction: &VerifiedExecutableTransaction,
) -> (&EncryptedTransaction, SuiAddress) {
    let data = transaction.transaction_data();
    let TransactionKind::EncryptedTransaction(et) = data.kind() else {
        fatal!("{} is not an encrypted transaction", transaction.digest());
    };
    (et, data.sender())
}

fn gas_price(transaction: &VerifiedExecutableTransactionWithAliases) -> u64 {
    transaction.tx().transaction_data().gas_price()
}

/// Selected transactions must be in the checkpoint of their commit's prologue, which a fullnode
/// reads the keys from. At most two system transactions precede them in the commit.
fn max_per_slot(config: &ProtocolConfig) -> usize {
    config
        .encrypted_transaction_max_per_slot()
        .min(config.max_transactions_per_checkpoint().saturating_sub(2)) as usize
}

fn max_slots_waited(config: &ProtocolConfig) -> usize {
    config.encrypted_transaction_max_slots_waited() as usize
}

// Deferral keys. Each queued transaction has its own key, whose future round no commit reaches,
// so it stays in the deferral map until a slot selects or cancels it. The selected and cancelled
// transactions of a commit at `round` are deferred to `round + 1`. Congestion control defers to
// `round + 1` only from rounds up to `round`, so these keys differ from its keys.

fn queue_key(index: u64) -> DeferralKey {
    DeferralKey::new_for_consensus_round(Round::MAX, index)
}

fn selected_key(round: Round) -> DeferralKey {
    DeferralKey::new_for_consensus_round(round + 1, round + 1)
}

fn cancelled_key(round: Round) -> DeferralKey {
    DeferralKey::new_for_consensus_round(round + 1, Round::MAX)
}

/// The queued transactions as `(index, gas price)`, in queue order.
fn queued(epoch_store: &AuthorityPerEpochStore) -> Vec<(u64, u64)> {
    let transactions = epoch_store
        .consensus_output_cache
        .deferred_transactions
        .lock();
    let (min, max) = (queue_key(0), queue_key(u64::MAX));
    transactions
        .range(min..=max)
        .flat_map(|(key, transactions)| {
            transactions
                .iter()
                .map(|tx| (key.deferred_from_round(), gas_price(tx)))
        })
        .collect()
}

/// Decides which new encrypted transactions of a commit enter the queue. A transaction enters if
/// the queue has room, or if it pays more than the queued transaction with the lowest gas price,
/// which is then cancelled. The handler drops the others before it locks their gas coins, so
/// they pay nothing. `defer` makes the same choice from the same state.
pub(crate) struct Admission {
    capacity: usize,
    prices: BinaryHeap<Reverse<u64>>,
}

impl Admission {
    pub(crate) fn new(
        epoch_store: &AuthorityPerEpochStore,
        commit_info: &ConsensusCommitInfo,
    ) -> Self {
        let capacity = if accepts_encrypted_transactions(epoch_store, commit_info) {
            epoch_store
                .protocol_config()
                .encrypted_transaction_max_queued() as usize
        } else {
            0
        };
        let prices = queued(epoch_store)
            .into_iter()
            .map(|(_, price)| Reverse(price))
            .collect();
        Self { capacity, prices }
    }

    pub(crate) fn admit(&mut self, gas_price: u64) -> bool {
        if self.prices.len() < self.capacity {
            self.prices.push(Reverse(gas_price));
            return true;
        }
        match self.prices.peek() {
            Some(Reverse(lowest)) if self.capacity > 0 && *lowest < gas_price => {
                self.prices.pop();
                self.prices.push(Reverse(gas_price));
                true
            }
            _ => false,
        }
    }
}

/// Whether the commit can queue encrypted transactions. All checks are deterministic.
fn accepts_encrypted_transactions(
    epoch_store: &AuthorityPerEpochStore,
    commit_info: &ConsensusCommitInfo,
) -> bool {
    if !epoch_store.protocol_config().encrypted_transactions() {
        return false;
    }
    // Without a randomness manager (unit tests) the key provider alone decides.
    let dkg_status = epoch_store.randomness_manager.get().map(|manager| {
        manager
            .try_lock()
            .expect("should only ever be called from the commit handler thread")
            .dkg_status_for_commit_round(commit_info.round)
    });
    epoch_store.accumulators_enabled()
        && epoch_store.encrypted_transaction_keys().is_some()
        && dkg_status.is_none_or(|status| status == DkgStatus::Successful)
}

/// Adds the admitted encrypted transactions of a commit to the queue, and cancels the queued
/// transactions with the lowest gas price that exceed `encrypted_transaction_max_queued`. If a
/// slot is due, it selects the queued transactions with the highest gas price, and cancels those
/// that were queued for `encrypted_transaction_max_slots_waited` slots. Records the changes in
/// `output`, and returns the deferrals of the commit for the deferral map.
pub(crate) fn defer(
    epoch_store: &AuthorityPerEpochStore,
    output: &mut ConsensusCommitOutput,
    commit_info: &ConsensusCommitInfo,
    new_transactions: Vec<VerifiedExecutableTransactionWithAliases>,
) -> BTreeMap<DeferralKey, Vec<VerifiedExecutableTransactionWithAliases>> {
    let config = epoch_store.protocol_config();
    let mut entries = queued(epoch_store);
    if entries.is_empty() && new_transactions.is_empty() {
        return BTreeMap::new();
    }
    let mut queue = epoch_store
        .consensus_output_cache
        .encrypted_transaction_queue
        .lock();
    let first_new = queue.next_index;
    let mut new_transactions: BTreeMap<u64, _> = new_transactions
        .into_iter()
        .enumerate()
        .map(|(offset, tx)| (first_new + offset as u64, tx))
        .collect();
    queue.next_index += new_transactions.len() as u64;
    entries.extend(
        new_transactions
            .iter()
            .map(|(index, tx)| (*index, gas_price(tx))),
    );

    // Highest gas price first, and the earlier transaction first at the same price.
    entries.sort_by_key(|(index, price)| (Reverse(*price), *index));
    let mut cancelled = entries.split_off(
        entries
            .len()
            .min(config.encrypted_transaction_max_queued() as usize),
    );
    let mut selected = vec![];
    if !entries.is_empty() && queue.slot_is_due(config, commit_info.timestamp) {
        queue.open_slot(config, commit_info.timestamp);
        let rest = entries.split_off(entries.len().min(max_per_slot(config)));
        selected = std::mem::take(&mut entries);
        for entry in rest {
            if queue.slots_waited(entry.0) >= max_slots_waited(config) {
                cancelled.push(entry);
            } else {
                entries.push(entry);
            }
        }
    }
    if !new_transactions.is_empty() || !selected.is_empty() {
        output.set_encrypted_transaction_queue(queue.clone());
    }
    drop(queue);
    cancelled.sort_by_key(|(index, _)| *index);

    let mut take = |index: u64| match new_transactions.remove(&index) {
        Some(tx) => tx,
        None => {
            output.delete_loaded_deferred_transactions(&[queue_key(index)]);
            let transactions = epoch_store
                .consensus_output_cache
                .deferred_transactions
                .lock();
            transactions
                .get(&queue_key(index))
                .and_then(|transactions| transactions.first().cloned())
                .unwrap_or_else(|| fatal!("queued encrypted transaction {index} is missing"))
        }
    };
    let round = commit_info.round;
    let mut deferrals = BTreeMap::new();
    for (key, entries) in [
        (selected_key(round), selected),
        (cancelled_key(round), cancelled),
    ] {
        if !entries.is_empty() {
            deferrals.insert(
                key,
                entries.into_iter().map(|(index, _)| take(index)).collect(),
            );
        }
    }
    // The new transactions that stay in the queue.
    deferrals.extend(
        new_transactions
            .into_iter()
            .map(|(index, tx)| (queue_key(index), vec![tx])),
    );
    deferrals
}

/// The encrypted transactions that the last processed commit selected or cancelled. The next
/// commit schedules them first, the selected ones in order of gas price.
#[derive(Default)]
struct Slot {
    round: Round,
    selected: Vec<VerifiedExecutableTransactionWithAliases>,
    cancelled: Vec<VerifiedExecutableTransactionWithAliases>,
}

fn slot(epoch_store: &AuthorityPerEpochStore) -> Slot {
    let mut slot = Slot::default();
    if !epoch_store.protocol_config().encrypted_transactions() {
        return slot;
    }
    let transactions = epoch_store
        .consensus_output_cache
        .deferred_transactions
        .lock();
    for (key, transactions) in transactions.iter() {
        let DeferralKey::ConsensusRound {
            future_round,
            deferred_from_round,
        } = *key
        else {
            continue;
        };
        if future_round == Round::MAX {
            continue;
        }
        let encrypted = transactions.iter().filter(|tx| is_encrypted(tx)).cloned();
        if deferred_from_round == future_round {
            slot.round = future_round - 1;
            slot.selected.extend(encrypted);
        } else if deferred_from_round == Round::MAX {
            slot.cancelled.extend(encrypted);
        }
    }
    slot
}

/// Starts deriving the keys of the transactions that the last processed commit selected. The
/// handler calls this after it pushes the output of the commit, because it releases this node's
/// key shares.
pub(crate) fn request_keys(epoch_store: &AuthorityPerEpochStore) {
    let slot = slot(epoch_store);
    if !slot.selected.is_empty() {
        drop(derive_keys(epoch_store, &slot));
    }
}

/// Starts deriving the keys of the selected transactions, or joins the derivation in progress.
fn derive_keys(
    epoch_store: &AuthorityPerEpochStore,
    slot: &Slot,
) -> oneshot::Receiver<Vec<EncryptedTransactionKey>> {
    let id_messages = slot
        .selected
        .iter()
        .map(|transaction| {
            let (et, sender) = encrypted_part(transaction.tx());
            et.id_message(&sender)
        })
        .collect();
    epoch_store
        .encrypted_transaction_keys()
        .unwrap_or_else(|| fatal!("encrypted transaction without a key provider"))
        .derive(epoch_store.epoch(), slot.round, id_messages)
}

/// Decrypts and validates the transactions that the previous commit selected, which the commit at
/// `round` schedules first. Returns them in slot order, followed by the cancelled transactions,
/// which run no command, with the keys for the prologue.
///
/// `scheduled_height` is the height of the last batch that the handler scheduled, and
/// `next_checkpoint` is the sequence number of the checkpoint that it builds. `sources` is `None`
/// in unit tests that do not execute transactions.
pub(crate) async fn resolve(
    epoch_store: &AuthorityPerEpochStore,
    object_cache: &dyn ObjectCacheRead,
    sources: Option<&ResolutionSources>,
    scheduled_height: CheckpointHeight,
    next_checkpoint: CheckpointSequenceNumber,
    round: Round,
) -> (Vec<VerifiedExecutableTransactionWithAliases>, PrologueKeys) {
    let slot = slot(epoch_store);
    let cancelled = slot.cancelled.iter().map(|transaction| {
        info!(
            "Encrypted transaction {} runs no command: it was cancelled in the queue",
            transaction.tx().digest()
        );
        let (tx, aliases) = transaction.clone().into_inner();
        WithAliases::new(tx.with_encrypted_transaction_plaintext(None), aliases)
    });
    let cancelled: Vec<_> = cancelled.collect();
    if slot.selected.is_empty() {
        return (cancelled, vec![]);
    }
    let derived_keys = async {
        // The receiver fails if this node is not in the committee, which then reads the keys from
        // a checkpoint, or if the epoch ended and the consensus handler is shutting down.
        let keys = match derive_keys(epoch_store, &slot).await {
            Ok(keys) => keys,
            Err(_) => std::future::pending().await,
        };
        if let Some(sources) = sources {
            sources.wait_for_settlement(scheduled_height).await;
        }
        keys
    };
    let certified_keys = async {
        match sources {
            Some(sources) => {
                sources
                    .wait_for_certified_keys(next_checkpoint, round)
                    .await
            }
            None => std::future::pending().await,
        }
    };
    let (mut transactions, keys) = tokio::select! {
        keys = derived_keys => {
            let resolved = resolve_derived(epoch_store, object_cache, slot.selected.clone(), keys);
            // The state that was just read is ahead of the previous commit only if this node has
            // a checkpoint that contains this commit. The checkpoint then decides.
            match sources.and_then(|sources| sources.certified_keys(next_checkpoint, round)) {
                Some(keys) => resolve_certified(slot.selected, keys),
                None => resolved,
            }
        }
        keys = certified_keys => resolve_certified(slot.selected, keys),
    };
    transactions.extend(cancelled);
    (transactions, keys)
}

/// What the handler waits for when it resolves encrypted transactions.
pub(crate) struct ResolutionSources {
    pub(crate) checkpoint_store: Arc<CheckpointStore>,
    pub(crate) transaction_cache: Arc<dyn TransactionCacheRead>,
    /// The height of the last batch that executed and settled.
    pub(crate) settled_height: watch::Receiver<CheckpointHeight>,
}

impl ResolutionSources {
    async fn wait_for_settlement(&self, height: CheckpointHeight) {
        let mut settled_height = self.settled_height.clone();
        if settled_height
            .wait_for(|settled| *settled >= height)
            .await
            .is_err()
        {
            // The epoch ended, and the consensus handler is shutting down.
            std::future::pending::<()>().await;
        }
    }

    /// The keys of the commit at `round`, if this node has a certified checkpoint that contains
    /// the commit's prologue. `next_checkpoint` is the sequence number of the checkpoint that
    /// the handler builds. The commit is in that checkpoint, or in the one after it if the
    /// commit does not fit.
    fn certified_keys(
        &self,
        next_checkpoint: CheckpointSequenceNumber,
        round: Round,
    ) -> Option<HashMap<TransactionDigest, Vec<u8>>> {
        [next_checkpoint, next_checkpoint + 1]
            .into_iter()
            .find_map(|seq| self.get_in_checkpoint(seq, round))
    }

    /// Like `certified_keys`, but waits for the checkpoint.
    async fn wait_for_certified_keys(
        &self,
        next_checkpoint: CheckpointSequenceNumber,
        round: Round,
    ) -> HashMap<TransactionDigest, Vec<u8>> {
        for seq in [next_checkpoint, next_checkpoint + 1] {
            self.checkpoint_store
                .notify_read_synced_checkpoint(seq)
                .await;
            if let Some(keys) = self.get_in_checkpoint(seq, round) {
                return keys;
            }
        }
        // The transactions of a certified checkpoint that this node built itself can be missing
        // after a restart. This node has not executed them, so it derives the keys.
        std::future::pending().await
    }

    fn get_in_checkpoint(
        &self,
        seq: CheckpointSequenceNumber,
        round: Round,
    ) -> Option<HashMap<TransactionDigest, Vec<u8>>> {
        let checkpoint = self
            .checkpoint_store
            .get_checkpoint_by_sequence_number(seq)
            .expect("db error")?;
        let contents = self
            .checkpoint_store
            .get_checkpoint_contents(&checkpoint.content_digest)
            .expect("db error")?;
        let digests: Vec<_> = contents.iter().map(|digests| digests.transaction).collect();
        self.transaction_cache
            .multi_get_transaction_blocks(&digests)
            .into_iter()
            .flatten()
            .find_map(|transaction| match transaction.transaction_data().kind() {
                TransactionKind::ConsensusCommitPrologueV4(prologue) if prologue.round == round => {
                    Some(prologue_keys(transaction.transaction_data()).collect())
                }
                _ => None,
            })
    }
}

/// The encrypted transaction keys that `data` records if it is a commit prologue.
fn prologue_keys(data: &TransactionData) -> impl Iterator<Item = (TransactionDigest, Vec<u8>)> {
    let keys = match data.kind() {
        TransactionKind::ConsensusCommitPrologueV4(prologue) => {
            match &prologue.consensus_determined_version_assignments {
                ConsensusDeterminedVersionAssignments::CancelledAndEncryptedTransactions {
                    encrypted_transaction_keys,
                    ..
                } => encrypted_transaction_keys.as_slice(),
                _ => &[],
            }
        }
        _ => &[],
    };
    keys.iter().cloned()
}

/// Sets the programmable transaction that an encrypted transaction executes. A transaction
/// without a key runs no command.
fn decrypt_certified(
    transaction: VerifiedExecutableTransaction,
    keys: &HashMap<TransactionDigest, Vec<u8>>,
) -> VerifiedExecutableTransaction {
    let digest = transaction.digest();
    let plaintext = keys.get(digest).map(|key| {
        let key = key_from_bytes(key).unwrap_or_else(|e| {
            fatal!("invalid key for encrypted transaction {digest} in checkpoint: {e}")
        });
        // Validators decrypted this transaction before they certified the checkpoint.
        let (et, sender) = encrypted_part(&transaction);
        et.open(&sender, &key).unwrap_or_else(|e| {
            fatal!("encrypted transaction {digest} in checkpoint does not decrypt: {e}")
        })
    });
    transaction.with_encrypted_transaction_plaintext(plaintext)
}

/// Sets the programmable transactions of the encrypted transactions in a certified checkpoint.
/// A transaction that executes is in the checkpoint of the prologue that records its key.
pub(crate) fn decrypt_checkpoint_transactions(
    transactions: Vec<VerifiedExecutableTransaction>,
) -> Vec<VerifiedExecutableTransaction> {
    let keys = transactions
        .iter()
        .flat_map(|transaction| prologue_keys(transaction.transaction_data()))
        .collect();
    transactions
        .into_iter()
        .map(|transaction| match transaction.transaction_data().kind() {
            TransactionKind::EncryptedTransaction(_) => decrypt_certified(transaction, &keys),
            _ => transaction,
        })
        .collect()
}

/// Decrypts the selected transactions of the previous commit with `keys` from a certified
/// checkpoint. Returns them in slot order with the keys for the prologue.
fn resolve_certified(
    transactions: Vec<VerifiedExecutableTransactionWithAliases>,
    mut keys: HashMap<TransactionDigest, Vec<u8>>,
) -> (Vec<VerifiedExecutableTransactionWithAliases>, PrologueKeys) {
    info!(
        "Decrypting {} encrypted transactions with keys from a certified checkpoint",
        transactions.len()
    );
    let transactions: Vec<_> = transactions
        .into_iter()
        .map(|transaction| {
            let (tx, aliases) = transaction.into_inner();
            WithAliases::new(decrypt_certified(tx, &keys), aliases)
        })
        .collect();
    let prologue_keys = transactions
        .iter()
        .filter_map(|transaction| keys.remove_entry(transaction.tx().digest()))
        .collect();
    (transactions, prologue_keys)
}

/// Decrypts the selected transactions of the previous commit with derived `keys`, and validates
/// them against the executed state. Returns them in slot order with the keys for the prologue.
fn resolve_derived(
    epoch_store: &AuthorityPerEpochStore,
    object_cache: &dyn ObjectCacheRead,
    transactions: Vec<VerifiedExecutableTransactionWithAliases>,
    keys: Vec<EncryptedTransactionKey>,
) -> (Vec<VerifiedExecutableTransactionWithAliases>, PrologueKeys) {
    let mut resolver = Resolver {
        epoch_store,
        object_store: LatestObjects(object_cache),
        reserved: BTreeMap::new(),
    };
    let mut prologue_keys = vec![];
    let transactions = transactions
        .into_iter()
        .zip_debug_eq(keys)
        .map(|(transaction, key)| {
            let (tx, aliases) = transaction.into_inner();
            let digest = *tx.digest();
            let tx = match resolver.resolve(&tx, &key) {
                Ok(tx) => {
                    prologue_keys.push((digest, key_to_bytes(&key)));
                    tx
                }
                Err(reason) => {
                    warn!("Encrypted transaction {digest} runs no command: {reason}");
                    tx.with_encrypted_transaction_plaintext(None)
                }
            };
            WithAliases::new(tx, aliases)
        })
        .collect();
    (transactions, prologue_keys)
}

/// The executed state that decrypted transactions are validated against, and the address
/// balance reservations of the encrypted transactions already resolved for this commit.
struct Resolver<'a> {
    epoch_store: &'a AuthorityPerEpochStore,
    object_store: LatestObjects<'a>,
    reserved: BTreeMap<AccumulatorObjId, u128>,
}

impl Resolver<'_> {
    /// Decrypts and validates a transaction, and sets the programmable transaction it executes.
    fn resolve(
        &mut self,
        transaction: &VerifiedExecutableTransaction,
        key: &EncryptedTransactionKey,
    ) -> Result<VerifiedExecutableTransaction, String> {
        let (et, sender) = encrypted_part(transaction);
        let plaintext = et.open(&sender, key).map_err(|e| e.to_string())?;
        let transaction = transaction
            .clone()
            .with_encrypted_transaction_plaintext(Some(plaintext));
        self.validate(transaction.transaction_data())?;
        Ok(transaction)
    }

    /// Checks a transaction whose plaintext is set. The checks depend only on the transaction,
    /// the protocol config, and the state after every earlier transaction executed.
    fn validate(&mut self, data: &TransactionData) -> Result<(), String> {
        // Execution repeats this check and treats a failure as fatal.
        data.validity_check(&self.epoch_store.tx_validity_check_context())
            .map_err(|e| format!("validity check failed: {e}"))?;
        // Only the vote meters the bytecode verifier.
        let transaction = data
            .kind()
            .user_programmable_transaction()
            .expect("the plaintext is set");
        if transaction
            .commands
            .iter()
            .any(|command| matches!(command, Command::Publish(..) | Command::Upgrade(..)))
        {
            return Err("publishing is not accepted".to_string());
        }
        let coin_types = self.check_inputs(data.sender(), transaction)?;
        self.check_deny_list(data, coin_types)?;
        self.check_funds(data)
    }

    /// Checks the inputs that the vote could not check, and returns the types of the coins among
    /// them that can have a deny list.
    fn check_inputs(
        &self,
        sender: SuiAddress,
        transaction: &ProgrammableTransaction,
    ) -> Result<BTreeSet<String>, String> {
        for input in &transaction.inputs {
            match input {
                CallArg::Pure(_)
                | CallArg::Object(ObjectArg::SharedObject { .. })
                | CallArg::FundsWithdrawal(FundsWithdrawalArg {
                    withdraw_from: WithdrawFrom::Sender,
                    ..
                }) => (),
                other => {
                    return Err(format!(
                        "only pure, shared object and sender withdrawal inputs are accepted, \
                         found {other:?}"
                    ));
                }
            }
        }
        let mut coin_types = BTreeSet::new();
        for input in transaction.input_objects().map_err(|e| e.to_string())? {
            let id = input.object_id();
            if id == SUI_RANDOMNESS_STATE_OBJECT_ID {
                // A randomness transaction could be deferred after it is revealed.
                return Err("randomness is not accepted".to_string());
            }
            let object = self
                .object_store
                .get_object(&id)
                .ok_or_else(|| format!("object {id} does not exist"))?;
            // A transaction earlier in the commit can transfer a party object.
            if !object.is_package() && !matches!(object.owner, Owner::Shared { .. }) {
                return Err(format!("object {id} is not shared"));
            }
            // Execution repeats this check and treats a failure as fatal.
            sui_transaction_checks::check_one_object(
                &sender,
                input,
                &object,
                /* system_transaction */ false,
                self.epoch_store.protocol_config(),
            )
            .map_err(|e| e.to_string())?;
            if !object.is_gas_coin()
                && let Some(coin_type) = object.coin_type_maybe()
            {
                coin_types.insert(coin_type.to_canonical_string(false));
            }
        }
        Ok(coin_types)
    }

    /// Checks that the sender may spend `coin_types` and the coin types it withdraws. Execution
    /// checks only recipients.
    fn check_deny_list(
        &self,
        data: &TransactionData,
        mut coin_types: BTreeSet<String>,
    ) -> Result<(), String> {
        coin_types.extend(
            data.kind()
                .get_funds_withdrawals()
                .filter_map(|withdrawal| {
                    Balance::maybe_get_balance_type_param(&withdrawal.type_arg.to_type_tag())
                })
                .map(|ty| ty.to_canonical_string(false)),
        );
        let addresses_by_coin_type: BTreeMap<_, _> = coin_types
            .into_iter()
            .map(|coin_type| (coin_type, BTreeSet::from([data.sender()])))
            .collect();
        if addresses_by_coin_type.is_empty() {
            return Ok(());
        }
        if self.epoch_store.coin_deny_list_v1_enabled() {
            check_coin_deny_list_v1_for_addresses(
                addresses_by_coin_type.clone(),
                &self.object_store,
            )
            .map_err(|e| e.to_string())?;
        }
        if self
            .epoch_store
            .protocol_config()
            .enable_coin_deny_list_v2()
        {
            check_coin_deny_list_v2_for_addresses(addresses_by_coin_type, &self.object_store)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Checks that the address balances cover the withdrawals of the transaction, and reserves
    /// them.
    ///
    /// A transaction whose reservations fail in the scheduler pays no gas. The vote cannot
    /// reject a hidden reservation, so without this check a user could make the network derive
    /// keys without paying. The encrypted transactions are the first withdrawals of their commit
    /// and earlier commits have settled, so the scheduler makes the same decision.
    fn check_funds(&mut self, data: &TransactionData) -> Result<(), String> {
        let mut reserved = self.reserved.clone();
        let mut total_amount = 0;
        for withdrawal in data.kind().get_funds_withdrawals() {
            let Reservation::MaxAmountU64(amount) = withdrawal.reservation;
            let account =
                AccumulatorValue::get_field_id(data.sender(), &withdrawal.type_arg.to_type_tag())
                    .map_err(|e| e.to_string())?;
            let balance = self
                .object_store
                .get_object(account.inner())
                .map_or(0, |object| account_amount_from_object(&object));
            let total = reserved.entry(account).or_default();
            *total += amount as u128;
            total_amount += amount as u128;
            // The scheduler sums the withdrawals of a transaction in a u64.
            if balance < *total || total_amount > u64::MAX as u128 {
                return Err(format!(
                    "account {account:?} has {balance}, but {total} is reserved"
                ));
            }
        }
        self.reserved = reserved;
        Ok(())
    }
}

struct LatestObjects<'a>(&'a dyn ObjectCacheRead);

impl ObjectStore for LatestObjects<'_> {
    fn get_object(&self, object_id: &ObjectID) -> Option<Object> {
        self.0.get_object(object_id)
    }

    fn get_object_by_key(&self, object_id: &ObjectID, version: SequenceNumber) -> Option<Object> {
        self.0.get_object_by_key(object_id, version)
    }
}

#[cfg(test)]
#[path = "unit_tests/encrypted_transactions_tests.rs"]
mod encrypted_transactions_tests;
