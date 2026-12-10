// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::ObjectStore;
use super::error::Result;
use crate::balance_change::{BalanceChange, derive_balance_changes};
use crate::base_types::{
    EpochId, ExecutionData, ExecutionDigests, ObjectID, ObjectType, SequenceNumber, SuiAddress,
};
use crate::checkpoint_pq_certificate::{PqCheckpointCertificate, PqCommittee};
use crate::committee::Committee;
use crate::digests::{
    ChainIdentifier, CheckpointContentsDigest, CheckpointDigest, TransactionDigest,
};
use crate::dynamic_field::DynamicFieldType;
use crate::effects::{TransactionEffects, TransactionEvents};
use crate::full_checkpoint_content::{Checkpoint, ExecutedTransaction, ObjectSet};
use crate::message_envelope::Message;
use crate::messages_checkpoint::{
    CheckpointContents, CheckpointSequenceNumber, VerifiedCheckpoint,
    VersionedFullCheckpointContents,
};
use crate::object::Object;
use crate::storage::{
    BackingPackageStore, DynamicFieldFilter, ObjectKey, ObjectOrTombstone, OwnedObjectFilter,
};
use crate::transaction::{TransactionData, VerifiedTransaction};
use move_core_types::language_storage::StructTag;
use move_core_types::language_storage::TypeTag;
use mysten_common::ZipDebugEqIteratorExt;
use serde::Deserialize;
use serde::Serialize;
use std::collections::{BTreeSet, HashMap};
use std::ops::Bound;
use std::ops::RangeInclusive;
use std::sync::Arc;
use typed_store_error::TypedStoreError;

pub type BalanceIterator<'a> = Box<dyn Iterator<Item = Result<(StructTag, BalanceInfo)>> + 'a>;
pub type PackageVersionsIterator<'a> =
    Box<dyn Iterator<Item = Result<IndexedPackageVersion, TypedStoreError>> + 'a>;
pub type PackagesByCheckpointIterator<'a> =
    Box<dyn Iterator<Item = Result<(PackagePublishKey, ObjectID), TypedStoreError>> + 'a>;

/// One published version of a package, as listed by
/// [`RpcIndexes::package_versions_iter`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct IndexedPackageVersion {
    pub version: u64,
    /// The storage id under which this version lives.
    pub storage_id: ObjectID,
    /// The checkpoint this version was published in, or `None` when the
    /// index holds no history that far back: a store restored from a
    /// live-object snapshot (or seeded at a fork checkpoint) records no
    /// publish checkpoint for the versions it loaded, nor for a version it
    /// first saw as an input to an in-place upgrade inside its history. Such a
    /// version was published before that history begins, which a
    /// checkpoint-pinned read must check (see
    /// [`RpcStateReader::get_lowest_checkpoint_with_index_history`]). Until a
    /// post-restore backfill finishes
    /// ([`RpcIndexes::is_history_backfill_pending`]), versions published in
    /// the part of its window it has not reached are also `None`.
    pub checkpoint: Option<CheckpointSequenceNumber>,
}

/// A package version's position in [`RpcIndexes::packages_by_checkpoint_iter`],
/// which lists the versions of every package by the checkpoint each was
/// published in, then by the package's original id, then by version. The
/// derived ordering is that order.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct PackagePublishKey {
    /// The checkpoint the version was published in.
    pub checkpoint: CheckpointSequenceNumber,
    /// The storage id of the package's first version, shared by every
    /// version in its upgrade lineage.
    pub original_id: ObjectID,
    pub version: u64,
}

pub trait ReadStore: ObjectStore {
    //
    // Committee Getters
    //

    fn get_committee(&self, epoch: EpochId) -> Option<Arc<Committee>>;

    /// The post-quantum keys of the committee of `epoch`, if this store knows them. See
    /// [`crate::checkpoint_pq_certificate`].
    fn get_pq_committee(&self, _epoch: EpochId) -> Result<Option<PqCommittee>> {
        Ok(None)
    }

    //
    // Checkpoint Getters
    //

    /// A post-quantum certificate of the highest checkpoint at or below `sequence_number`, in the
    /// epoch of `sequence_number`, that this store can certify.
    fn get_pq_checkpoint_certificate(
        &self,
        _sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<PqCheckpointCertificate>> {
        Ok(None)
    }

    /// Get the latest available checkpoint. This is the latest executed checkpoint.
    ///
    /// All transactions, effects, objects and events are guaranteed to be available for the
    /// returned checkpoint.
    fn get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint>;

    /// Get the latest available checkpoint sequence number. This is the sequence number of the latest executed checkpoint.
    fn get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        let latest_checkpoint = self.get_latest_checkpoint()?;
        Ok(*latest_checkpoint.sequence_number())
    }

    /// Get the epoch of the latest checkpoint
    fn get_latest_epoch_id(&self) -> Result<EpochId> {
        let latest_checkpoint = self.get_latest_checkpoint()?;
        Ok(latest_checkpoint.epoch())
    }

    /// Get the highest verified checkpint. This is the highest checkpoint summary that has been
    /// verified, generally by state-sync. Only the checkpoint header is guaranteed to be present in
    /// the store.
    fn get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint>;

    /// Get the highest synced checkpint. This is the highest checkpoint that has been synced from
    /// state-synce. The checkpoint header, contents, transactions, and effects of this checkpoint
    /// are guaranteed to be present in the store
    fn get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint>;

    /// Lowest available checkpoint for which transaction and checkpoint data can be requested.
    ///
    /// Specifically this is the lowest checkpoint for which the following data can be requested:
    ///  - checkpoints
    ///  - transactions
    ///  - effects
    ///  - events
    ///
    /// For object availability see `get_lowest_available_checkpoint_objects`.
    fn get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber>;

    fn get_checkpoint_by_digest(&self, digest: &CheckpointDigest) -> Option<VerifiedCheckpoint>;

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<VerifiedCheckpoint>;

    fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Vec<Option<VerifiedCheckpoint>> {
        sequence_numbers
            .iter()
            .map(|sequence_number| self.get_checkpoint_by_sequence_number(*sequence_number))
            .collect()
    }

    fn get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Option<CheckpointContents>;

    fn get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<CheckpointContents>;

    //
    // Transaction Getters
    //

    fn get_transaction(&self, tx_digest: &TransactionDigest) -> Option<Arc<VerifiedTransaction>>;

    fn multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<Arc<VerifiedTransaction>>> {
        tx_digests
            .iter()
            .map(|digest| self.get_transaction(digest))
            .collect()
    }

    fn get_transaction_effects(&self, tx_digest: &TransactionDigest) -> Option<TransactionEffects>;

    fn multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffects>> {
        tx_digests
            .iter()
            .map(|digest| self.get_transaction_effects(digest))
            .collect()
    }

    /// Loads the transaction and effects for `digests`. Returns `None` if either is missing or the
    /// stored effects do not have the expected digest. Implementations should look up effects by
    /// effects digest, so that checkpoints that are synced but not yet executed can be served.
    fn get_execution_data(&self, digests: &ExecutionDigests) -> Option<ExecutionData> {
        let transaction = self.get_transaction(&digests.transaction)?;
        let effects = self
            .get_transaction_effects(&digests.transaction)
            .filter(|effects| effects.digest() == digests.effects)?;
        Some(ExecutionData::new(
            (*transaction).clone().into_inner(),
            effects,
        ))
    }

    fn get_events(&self, event_digest: &TransactionDigest) -> Option<TransactionEvents>;

    fn multi_get_events(
        &self,
        event_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEvents>> {
        event_digests
            .iter()
            .map(|digest| self.get_events(digest))
            .collect()
    }

    fn get_unchanged_loaded_runtime_objects(
        &self,
        digest: &TransactionDigest,
    ) -> Option<Vec<ObjectKey>>;

    fn multi_get_unchanged_loaded_runtime_objects(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<Vec<ObjectKey>>> {
        digests
            .iter()
            .map(|digest| self.get_unchanged_loaded_runtime_objects(digest))
            .collect()
    }

    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> Option<CheckpointSequenceNumber>;

    //
    // Extra Checkpoint fetching apis
    //

    /// Get a "full" checkpoint for purposes of state-sync
    /// "full" checkpoints include: header, contents, transactions, effects.
    /// sequence_number is optional since we can always query it using the digest.
    /// However if it is provided, we can avoid an extra db lookup.
    fn get_full_checkpoint_contents(
        &self,
        sequence_number: Option<CheckpointSequenceNumber>,
        digest: &CheckpointContentsDigest,
    ) -> Option<VersionedFullCheckpointContents>;

    // Fetch all checkpoint data
    fn get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> Result<Checkpoint> {
        use crate::effects::TransactionEffectsAPI;
        use crate::storage::error::Error;
        use std::collections::HashMap;

        let transaction_digests = checkpoint_contents
            .iter()
            .map(|execution_digests| execution_digests.transaction)
            .collect::<Vec<_>>();
        let txns = self
            .multi_get_transactions(&transaction_digests)
            .into_iter()
            .map(|maybe_transaction| {
                maybe_transaction.ok_or_else(|| Error::missing("missing transaction"))
            })
            .collect::<Result<Vec<_>>>()?;

        let effects = self
            .multi_get_transaction_effects(&transaction_digests)
            .into_iter()
            .map(|maybe_effects| maybe_effects.ok_or_else(|| Error::missing("missing effects")))
            .collect::<Result<Vec<_>>>()?;

        let event_tx_digests = effects
            .iter()
            .flat_map(|fx| fx.events_digest().map(|_| fx.transaction_digest()).copied())
            .collect::<Vec<_>>();

        let mut events = self
            .multi_get_events(&event_tx_digests)
            .into_iter()
            .zip_debug_eq(event_tx_digests)
            .map(|(maybe_event, tx_digest)| {
                maybe_event
                    .ok_or_else(|| Error::missing(format!("missing event for tx {tx_digest}")))
                    .map(|event| (tx_digest, event))
            })
            .collect::<Result<HashMap<_, _>>>()?;

        let mut transactions = Vec::with_capacity(txns.len());
        for (tx, fx) in txns.into_iter().zip_debug_eq(effects) {
            let events = fx.events_digest().map(|_event_digest| {
                events
                    .remove(fx.transaction_digest())
                    .expect("event was already checked to be present")
            });

            let transaction = ExecutedTransaction {
                transaction: tx.transaction_data().clone(),
                signatures: tx.tx_signatures().to_vec(),
                effects: fx.clone(),
                events,
                unchanged_loaded_runtime_objects: self
                    .get_unchanged_loaded_runtime_objects(tx.digest())
                    //TODO Do we throw an error or just stub in an empty vector?
                    .unwrap_or_default(),
            };
            transactions.push(transaction);
        }

        let object_set = {
            let refs = transactions
                .iter()
                .flat_map(|tx| {
                    crate::storage::get_transaction_object_set(
                        &tx.transaction,
                        &tx.effects,
                        &tx.unchanged_loaded_runtime_objects,
                    )
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();

            let objects = self.multi_get_objects_by_key(&refs);

            let mut object_set = ObjectSet::default();
            for (idx, object) in objects.into_iter().enumerate() {
                object_set.insert(object.ok_or_else(|| {
                    Error::missing(format!("unable to load object {:?}", refs[idx]))
                })?);
            }
            object_set
        };

        let checkpoint_data = Checkpoint {
            summary: checkpoint.into(),
            contents: checkpoint_contents,
            transactions,
            object_set,
        };

        Ok(checkpoint_data)
    }
}

impl<T: ReadStore + ?Sized> ReadStore for &T {
    fn get_pq_committee(&self, epoch: EpochId) -> Result<Option<PqCommittee>> {
        (*self).get_pq_committee(epoch)
    }

    fn get_pq_checkpoint_certificate(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<PqCheckpointCertificate>> {
        (*self).get_pq_checkpoint_certificate(sequence_number)
    }

    fn get_committee(&self, epoch: EpochId) -> Option<Arc<Committee>> {
        (*self).get_committee(epoch)
    }

    fn get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (*self).get_latest_checkpoint()
    }

    fn get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        (*self).get_latest_checkpoint_sequence_number()
    }

    fn get_latest_epoch_id(&self) -> Result<EpochId> {
        (*self).get_latest_epoch_id()
    }

    fn get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (*self).get_highest_verified_checkpoint()
    }

    fn get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (*self).get_highest_synced_checkpoint()
    }

    fn get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber> {
        (*self).get_lowest_available_checkpoint()
    }

    fn get_checkpoint_by_digest(&self, digest: &CheckpointDigest) -> Option<VerifiedCheckpoint> {
        (*self).get_checkpoint_by_digest(digest)
    }

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<VerifiedCheckpoint> {
        (*self).get_checkpoint_by_sequence_number(sequence_number)
    }

    fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Vec<Option<VerifiedCheckpoint>> {
        (*self).multi_get_checkpoint_by_sequence_number(sequence_numbers)
    }

    fn get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Option<CheckpointContents> {
        (*self).get_checkpoint_contents_by_digest(digest)
    }

    fn get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<CheckpointContents> {
        (*self).get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn get_transaction(&self, tx_digest: &TransactionDigest) -> Option<Arc<VerifiedTransaction>> {
        (*self).get_transaction(tx_digest)
    }

    fn multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<Arc<VerifiedTransaction>>> {
        (*self).multi_get_transactions(tx_digests)
    }

    fn get_transaction_effects(&self, tx_digest: &TransactionDigest) -> Option<TransactionEffects> {
        (*self).get_transaction_effects(tx_digest)
    }

    fn multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffects>> {
        (*self).multi_get_transaction_effects(tx_digests)
    }

    fn get_events(&self, event_digest: &TransactionDigest) -> Option<TransactionEvents> {
        (*self).get_events(event_digest)
    }

    fn multi_get_events(
        &self,
        event_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEvents>> {
        (*self).multi_get_events(event_digests)
    }

    fn get_unchanged_loaded_runtime_objects(
        &self,
        digest: &TransactionDigest,
    ) -> Option<Vec<ObjectKey>> {
        (*self).get_unchanged_loaded_runtime_objects(digest)
    }

    fn multi_get_unchanged_loaded_runtime_objects(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<Vec<ObjectKey>>> {
        (*self).multi_get_unchanged_loaded_runtime_objects(digests)
    }

    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> Option<CheckpointSequenceNumber> {
        (*self).get_transaction_checkpoint(digest)
    }

    fn get_execution_data(&self, digests: &ExecutionDigests) -> Option<ExecutionData> {
        (*self).get_execution_data(digests)
    }

    fn get_full_checkpoint_contents(
        &self,
        sequence_number: Option<CheckpointSequenceNumber>,
        digest: &CheckpointContentsDigest,
    ) -> Option<VersionedFullCheckpointContents> {
        (*self).get_full_checkpoint_contents(sequence_number, digest)
    }

    fn get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> Result<Checkpoint> {
        (*self).get_checkpoint_data(checkpoint, checkpoint_contents)
    }
}

impl<T: ReadStore + ?Sized> ReadStore for Box<T> {
    fn get_pq_committee(&self, epoch: EpochId) -> Result<Option<PqCommittee>> {
        (**self).get_pq_committee(epoch)
    }

    fn get_pq_checkpoint_certificate(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<PqCheckpointCertificate>> {
        (**self).get_pq_checkpoint_certificate(sequence_number)
    }

    fn get_committee(&self, epoch: EpochId) -> Option<Arc<Committee>> {
        (**self).get_committee(epoch)
    }

    fn get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).get_latest_checkpoint()
    }

    fn get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).get_latest_checkpoint_sequence_number()
    }

    fn get_latest_epoch_id(&self) -> Result<EpochId> {
        (**self).get_latest_epoch_id()
    }

    fn get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).get_highest_verified_checkpoint()
    }

    fn get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).get_highest_synced_checkpoint()
    }

    fn get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber> {
        (**self).get_lowest_available_checkpoint()
    }

    fn get_checkpoint_by_digest(&self, digest: &CheckpointDigest) -> Option<VerifiedCheckpoint> {
        (**self).get_checkpoint_by_digest(digest)
    }

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<VerifiedCheckpoint> {
        (**self).get_checkpoint_by_sequence_number(sequence_number)
    }

    fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Vec<Option<VerifiedCheckpoint>> {
        (**self).multi_get_checkpoint_by_sequence_number(sequence_numbers)
    }

    fn get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Option<CheckpointContents> {
        (**self).get_checkpoint_contents_by_digest(digest)
    }

    fn get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<CheckpointContents> {
        (**self).get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn get_transaction(&self, tx_digest: &TransactionDigest) -> Option<Arc<VerifiedTransaction>> {
        (**self).get_transaction(tx_digest)
    }

    fn multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<Arc<VerifiedTransaction>>> {
        (**self).multi_get_transactions(tx_digests)
    }

    fn get_transaction_effects(&self, tx_digest: &TransactionDigest) -> Option<TransactionEffects> {
        (**self).get_transaction_effects(tx_digest)
    }

    fn multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffects>> {
        (**self).multi_get_transaction_effects(tx_digests)
    }

    fn get_events(&self, event_digest: &TransactionDigest) -> Option<TransactionEvents> {
        (**self).get_events(event_digest)
    }

    fn multi_get_events(
        &self,
        event_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEvents>> {
        (**self).multi_get_events(event_digests)
    }

    fn get_unchanged_loaded_runtime_objects(
        &self,
        digest: &TransactionDigest,
    ) -> Option<Vec<ObjectKey>> {
        (**self).get_unchanged_loaded_runtime_objects(digest)
    }

    fn multi_get_unchanged_loaded_runtime_objects(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<Vec<ObjectKey>>> {
        (**self).multi_get_unchanged_loaded_runtime_objects(digests)
    }

    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> Option<CheckpointSequenceNumber> {
        (**self).get_transaction_checkpoint(digest)
    }

    fn get_execution_data(&self, digests: &ExecutionDigests) -> Option<ExecutionData> {
        (**self).get_execution_data(digests)
    }

    fn get_full_checkpoint_contents(
        &self,
        sequence_number: Option<CheckpointSequenceNumber>,
        digest: &CheckpointContentsDigest,
    ) -> Option<VersionedFullCheckpointContents> {
        (**self).get_full_checkpoint_contents(sequence_number, digest)
    }

    fn get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> Result<Checkpoint> {
        (**self).get_checkpoint_data(checkpoint, checkpoint_contents)
    }
}

impl<T: ReadStore + ?Sized> ReadStore for Arc<T> {
    fn get_pq_committee(&self, epoch: EpochId) -> Result<Option<PqCommittee>> {
        (**self).get_pq_committee(epoch)
    }

    fn get_pq_checkpoint_certificate(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<PqCheckpointCertificate>> {
        (**self).get_pq_checkpoint_certificate(sequence_number)
    }

    fn get_committee(&self, epoch: EpochId) -> Option<Arc<Committee>> {
        (**self).get_committee(epoch)
    }

    fn get_latest_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).get_latest_checkpoint()
    }

    fn get_latest_checkpoint_sequence_number(&self) -> Result<CheckpointSequenceNumber> {
        (**self).get_latest_checkpoint_sequence_number()
    }

    fn get_latest_epoch_id(&self) -> Result<EpochId> {
        (**self).get_latest_epoch_id()
    }

    fn get_highest_verified_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).get_highest_verified_checkpoint()
    }

    fn get_highest_synced_checkpoint(&self) -> Result<VerifiedCheckpoint> {
        (**self).get_highest_synced_checkpoint()
    }

    fn get_lowest_available_checkpoint(&self) -> Result<CheckpointSequenceNumber> {
        (**self).get_lowest_available_checkpoint()
    }

    fn get_checkpoint_by_digest(&self, digest: &CheckpointDigest) -> Option<VerifiedCheckpoint> {
        (**self).get_checkpoint_by_digest(digest)
    }

    fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<VerifiedCheckpoint> {
        (**self).get_checkpoint_by_sequence_number(sequence_number)
    }

    fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Vec<Option<VerifiedCheckpoint>> {
        (**self).multi_get_checkpoint_by_sequence_number(sequence_numbers)
    }

    fn get_checkpoint_contents_by_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Option<CheckpointContents> {
        (**self).get_checkpoint_contents_by_digest(digest)
    }

    fn get_checkpoint_contents_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<CheckpointContents> {
        (**self).get_checkpoint_contents_by_sequence_number(sequence_number)
    }

    fn get_transaction(&self, tx_digest: &TransactionDigest) -> Option<Arc<VerifiedTransaction>> {
        (**self).get_transaction(tx_digest)
    }

    fn multi_get_transactions(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<Arc<VerifiedTransaction>>> {
        (**self).multi_get_transactions(tx_digests)
    }

    fn get_transaction_effects(&self, tx_digest: &TransactionDigest) -> Option<TransactionEffects> {
        (**self).get_transaction_effects(tx_digest)
    }

    fn multi_get_transaction_effects(
        &self,
        tx_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEffects>> {
        (**self).multi_get_transaction_effects(tx_digests)
    }

    fn get_events(&self, event_digest: &TransactionDigest) -> Option<TransactionEvents> {
        (**self).get_events(event_digest)
    }

    fn multi_get_events(
        &self,
        event_digests: &[TransactionDigest],
    ) -> Vec<Option<TransactionEvents>> {
        (**self).multi_get_events(event_digests)
    }

    fn get_unchanged_loaded_runtime_objects(
        &self,
        digest: &TransactionDigest,
    ) -> Option<Vec<ObjectKey>> {
        (**self).get_unchanged_loaded_runtime_objects(digest)
    }

    fn multi_get_unchanged_loaded_runtime_objects(
        &self,
        digests: &[TransactionDigest],
    ) -> Vec<Option<Vec<ObjectKey>>> {
        (**self).multi_get_unchanged_loaded_runtime_objects(digests)
    }

    fn get_transaction_checkpoint(
        &self,
        digest: &TransactionDigest,
    ) -> Option<CheckpointSequenceNumber> {
        (**self).get_transaction_checkpoint(digest)
    }

    fn get_execution_data(&self, digests: &ExecutionDigests) -> Option<ExecutionData> {
        (**self).get_execution_data(digests)
    }

    fn get_full_checkpoint_contents(
        &self,
        sequence_number: Option<CheckpointSequenceNumber>,
        digest: &CheckpointContentsDigest,
    ) -> Option<VersionedFullCheckpointContents> {
        (**self).get_full_checkpoint_contents(sequence_number, digest)
    }

    fn get_checkpoint_data(
        &self,
        checkpoint: VerifiedCheckpoint,
        checkpoint_contents: CheckpointContents,
    ) -> Result<Checkpoint> {
        (**self).get_checkpoint_data(checkpoint, checkpoint_contents)
    }
}

/// Trait used to provide functionality to the REST API service.
///
/// It extends ReadStore and RuntimeObjectResolver by adding functionality that may require more
/// detailed underlying databases or indexes to support.
pub trait RpcStateReader: ReadStore + super::RuntimeObjectResolver + Send + Sync {
    /// Lowest available checkpoint for which object data can be requested.
    ///
    /// Specifically this is the lowest checkpoint for which input/output object data will be
    /// available.
    fn get_lowest_available_checkpoint_objects(&self) -> Result<CheckpointSequenceNumber>;

    /// Whether this store keeps an object's versions after later transactions replace them, up
    /// to [`Self::get_lowest_available_checkpoint_objects`]. `false` on nodes that run the
    /// tidehunter objects compactor, which keeps only each object's latest version and never
    /// raises that lower bound.
    fn retains_object_version_history(&self) -> bool {
        true
    }

    /// The epoch this node is executing, and whether transaction `digest` executed in it.
    ///
    /// A transaction is reported as executed in the epoch before any of its outputs become
    /// visible, and stays reported until the epoch ends. An object whose `previous_transaction`
    /// is reported as not executed was therefore written in an earlier epoch. `None` if this
    /// store cannot tell.
    fn executed_in_current_epoch(&self, _digest: &TransactionDigest) -> Option<(EpochId, bool)> {
        None
    }

    /// The first checkpoint the rpc indexes have history for.
    ///
    /// The indexes record each change made at or above this checkpoint with the checkpoint that
    /// made it. Rows a store loads from a live-object snapshot instead (an object's restore
    /// floor, or a package version with no publish checkpoint) hold the state at the end of the
    /// checkpoint before this one, with no record of when that state began. So a listing of
    /// indexed changes is complete only from this checkpoint, and a read of the indexes as of a
    /// checkpoint is exact only from the checkpoint before it.
    ///
    /// Defaults to `0`, for indexes built from genesis and for a node that backfills index
    /// history down to its lowest available checkpoint: the availability floors already bound
    /// reads there. A store that never backfills, such as a fork seeded at a checkpoint, reports
    /// the first checkpoint it indexed itself.
    fn get_lowest_checkpoint_with_index_history(&self) -> Result<CheckpointSequenceNumber> {
        Ok(0)
    }

    fn get_chain_identifier(&self) -> Result<ChainIdentifier>;

    // Get a handle to an instance of the RpcIndexes
    fn indexes(&self) -> Option<&dyn RpcIndexes>;

    /// Acquire an [`RpcIndexes`] handle pinned to the end of `checkpoint` (or the highest
    /// checkpoint snapshot currently retained when `checkpoint` is `None`), or report why none was
    /// acquired using the snapshot window state observed atomically with the lookup.
    fn indexes_at_checkpoint(
        &self,
        _checkpoint: Option<CheckpointSequenceNumber>,
    ) -> CheckpointIndexes {
        CheckpointIndexes::Disabled
    }

    /// Configured retained checkpoint range (`lo..=hi`) for checkpoint-pinned state reads, or
    /// `None` if snapshotting is disabled or no snapshot has been taken yet.
    fn retained_checkpoint_indexes_range(
        &self,
    ) -> Option<RangeInclusive<CheckpointSequenceNumber>> {
        None
    }

    /// The object's newest version at or below `version`, like the execution cache's
    /// `find_object_lt_or_eq_version`. `None` if the object has no version at or below
    /// `version`, or if it was deleted or wrapped at that newest version. On a store whose object
    /// lower bound ([`Self::get_lowest_available_checkpoint_objects`]) is above 0, also `None`
    /// if the version found may be one the store pruned, which readers answer as possibly pruned.
    ///
    /// Fails by default. Stores that serve `GetObject`'s `max_version` override it, and
    /// `GetObject` refuses `max_version` on stores without rpc indexes ([`Self::indexes`]) before
    /// reading.
    fn get_object_lt_or_eq_version(
        &self,
        _object_id: &ObjectID,
        _version: SequenceNumber,
    ) -> Result<Option<Object>> {
        Err(super::error::Error::custom(
            "this store does not serve version-bounded object reads",
        ))
    }

    /// The object's latest state: its newest version, or the tombstone (see
    /// [`ObjectOrTombstone`]) if it was deleted or wrapped there. `None` if the object has no
    /// version, and always `None` by default, for stores that cannot tell a removal from absence.
    /// `GetObject` reads the live object with [`ObjectStore::get_object`] first, and this only
    /// when there is none.
    fn get_latest_object_or_tombstone(
        &self,
        _object_id: &ObjectID,
    ) -> Result<Option<ObjectOrTombstone>> {
        Ok(None)
    }

    /// [`Self::get_object_lt_or_eq_version`], but the newest version at or below `version` is
    /// returned as a tombstone if the object was deleted or wrapped there, rather than as
    /// `None`. It must see the same versions that method does, including those not yet committed
    /// to a store behind a cache, so that both select the same version, and it answers `None`
    /// for the same entries that may have been pruned. In particular, it never returns a
    /// tombstone that may have a pruned version after it: `GetObject` answers a read that
    /// resolves to the returned tombstone with that removal. A store without rpc indexes cannot
    /// tell those apart and may return them: `GetObject` reads it there only for exact `version`
    /// reads (see [`Self::get_object_or_tombstone_by_key`]), keeping only an entry at the
    /// requested version.
    ///
    /// Defaults to [`Self::get_object_lt_or_eq_version`], for stores that cannot tell a removal
    /// from absence: a removal reads as `None`, and a store that serves neither method fails.
    fn get_object_or_tombstone_lt_or_eq_version(
        &self,
        object_id: &ObjectID,
        version: SequenceNumber,
    ) -> Result<Option<ObjectOrTombstone>> {
        Ok(self
            .get_object_lt_or_eq_version(object_id, version)?
            .map(ObjectOrTombstone::Object))
    }

    /// Exactly `version` of the object: the object, or the tombstone if it was deleted or
    /// wrapped at `version`. `None` if the object has no entry at `version`, or if
    /// [`Self::get_object_or_tombstone_lt_or_eq_version`] would answer `None` for the entry at
    /// `version` as one that may have been pruned.
    ///
    /// Defaults to that method's entry, kept only if it is at `version`. Stores that check the
    /// entry against their object lower bound override it, so that they check only an entry at
    /// `version`, never an older one this read discards.
    fn get_object_or_tombstone_by_key(
        &self,
        object_id: &ObjectID,
        version: SequenceNumber,
    ) -> Result<Option<ObjectOrTombstone>> {
        Ok(self
            .get_object_or_tombstone_lt_or_eq_version(object_id, version)?
            .filter(|item| match item {
                ObjectOrTombstone::Object(object) => object.version() == version,
                ObjectOrTombstone::Tombstone((_, removed_at, _)) => *removed_at == version,
            }))
    }

    /// The sequence number of the highest executed checkpoint, independent of
    /// how far any embedded index has caught up.
    ///
    /// [`ReadStore::get_latest_checkpoint`] may bound the reported tip to the
    /// live-object index frontier, so clients never observe a checkpoint whose
    /// indexed state is not yet readable. The health check, by contrast, needs
    /// the true executed tip to measure that index lag against, so it reads
    /// this instead. Defaults to
    /// [`ReadStore::get_latest_checkpoint_sequence_number`] for backends that
    /// do not bound their reported tip.
    fn get_highest_executed_checkpoint_seq_number(&self) -> Result<CheckpointSequenceNumber> {
        self.get_latest_checkpoint_sequence_number()
    }

    /// Returns the package source for layout resolution in RPC rendering. Renders keep parsed
    /// packages from it for the life of the RPC service, so it must return the latest version of
    /// each system package. Readers whose runtime package store is unavailable or uses a
    /// different read policy override this.
    fn layout_package_store(&self) -> Box<dyn BackingPackageStore + Send + Sync + '_> {
        Box::new(self)
    }
}

/// Result of acquiring a checkpoint-pinned [`RpcIndexes`] reader from an [`RpcStateReader`].
pub enum CheckpointIndexes {
    /// A handle pinned to `checkpoint`.
    Available {
        checkpoint: CheckpointSequenceNumber,
        indexes: Arc<dyn RpcIndexes>,
    },
    /// Checkpoint-pinned state reads are disabled by configuration (snapshot window is 0).
    Disabled,
    /// Checkpoint-pinned state reads are enabled, but no checkpoint snapshot is ready yet.
    Empty,
    /// No snapshot for the requested checkpoint is held on this node. `retained_range` is the
    /// configured retained checkpoint window (`lo..=hi`).
    Unavailable {
        retained_range: RangeInclusive<CheckpointSequenceNumber>,
    },
}

pub type DynamicFieldIteratorItem = Result<DynamicFieldEntry, TypedStoreError>;
pub type LedgerTxSeqDigestIterator<'a> =
    Box<dyn Iterator<Item = Result<LedgerTxSeqDigest, TypedStoreError>> + 'a>;
pub type ObjectVersionsIterator<'a> = Box<dyn Iterator<Item = Result<ObjectOrTombstone>> + 'a>;
/// Iterator over ledger bitmap buckets that can skip directly to a bucket.
pub trait LedgerBitmapBucketIter:
    Iterator<Item = Result<LedgerBitmapBucket, TypedStoreError>>
{
    /// Reposition so the next row is the first bucket at or past `bucket_id`
    /// in the iterator's direction. Implementations never move backward.
    fn seek_bucket(&mut self, bucket_id: u64);
}

/// Boxed seekable iterator over ledger bitmap buckets.
pub type LedgerBitmapBucketIterator<'a> = Box<dyn LedgerBitmapBucketIter + 'a>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LedgerTxSeqDigest {
    pub tx_sequence_number: u64,
    pub digest: TransactionDigest,
    pub event_count: u32,
    /// Zero-based position of this transaction within its checkpoint.
    pub tx_offset: u32,
    pub checkpoint_number: CheckpointSequenceNumber,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerBitmapBucket {
    pub bucket_id: u64,
    pub bitmap: roaring::RoaringBitmap,
}

pub trait RpcIndexes: Send + Sync {
    fn get_epoch_info(&self, epoch: EpochId) -> Result<Option<EpochInfo>>;

    /// Iterate the live objects owned by `owner` that `filter` matches (every object when
    /// `filter` is `None`), in the order of the `object_by_owner` index (by type, then by
    /// descending balance for coins, then by object id), or in reverse when `descending` is set.
    /// `lower` and `upper` bound the scan in canonical ascending key order.
    ///
    /// `OwnedObjectInfo.owner` holds the queried address for `OwnedObjectOwner::Address`, the
    /// parent object ID converted to `SuiAddress` for `OwnedObjectOwner::Object`, and
    /// `SuiAddress::ZERO` for `OwnedObjectOwner::Shared` and `OwnedObjectOwner::Immutable`.
    fn owned_objects_iter(
        &self,
        owner: OwnedObjectOwner,
        filter: Option<&OwnedObjectFilter>,
        lower: Bound<OwnedObjectKey>,
        upper: Bound<OwnedObjectKey>,
        descending: bool,
    ) -> Result<Box<dyn Iterator<Item = Result<OwnedObjectInfo, TypedStoreError>> + '_>>;

    /// Iterate live Move struct objects matching `filter` (all live Move struct objects when
    /// `filter` is `None`), in the order of the `object_by_type` index (by type, then by object
    /// id), or in reverse when `descending` is set. `lower` and `upper` bound the scan in
    /// canonical ascending key order.
    fn objects_by_type_iter(
        &self,
        filter: Option<&OwnedObjectFilter>,
        lower: Bound<ObjectByTypeKey>,
        upper: Bound<ObjectByTypeKey>,
        descending: bool,
    ) -> Result<Box<dyn Iterator<Item = Result<ObjectByTypeInfo, TypedStoreError>> + '_>>;

    /// Iterate the dynamic fields owned by `parent` that `filter` matches (every field when
    /// `filter` is `None`), in canonical `(type, descending balance for coins, field_id)` order,
    /// or in reverse when `descending` is set. `lower` and `upper` bound the scan in canonical
    /// ascending key order. Each entry carries the field object's live version from the
    /// `object_by_owner` row.
    fn dynamic_field_iter(
        &self,
        parent: ObjectID,
        filter: Option<&DynamicFieldFilter>,
        lower: Bound<DynamicFieldKey>,
        upper: Bound<DynamicFieldKey>,
        descending: bool,
    ) -> Result<Box<dyn Iterator<Item = DynamicFieldIteratorItem> + '_>>;

    fn get_coin_info(&self, coin_type: &StructTag) -> Result<Option<CoinInfo>>;

    fn get_balance(&self, owner: &SuiAddress, coin_type: &StructTag)
    -> Result<Option<BalanceInfo>>;

    /// Iterate balances owned by `owner`, in canonical ascending BCS `TypeTag` order, or in
    /// reverse when `descending` is set. `lower` and `upper` bound the scan in canonical ascending
    /// order.
    fn balance_iter(
        &self,
        owner: &SuiAddress,
        lower: Bound<StructTag>,
        upper: Bound<StructTag>,
        descending: bool,
    ) -> Result<BalanceIterator<'_>>;

    /// Iterate the versions of the package originally published at
    /// `original_id` in `[start_version, end_version_exclusive)`, in ascending
    /// version order, or descending when `descending` is set. Versions with no
    /// recorded publish checkpoint are the lowest, and recorded publish
    /// checkpoints are non-decreasing in version, once
    /// [`Self::is_history_backfill_pending`] is `false`.
    fn package_versions_iter(
        &self,
        original_id: ObjectID,
        start_version: u64,
        end_version_exclusive: u64,
        descending: bool,
    ) -> Result<PackageVersionsIterator<'_>>;

    /// Iterate the versions of every package whose keys lie between `lower`
    /// and `upper`, in [`PackagePublishKey`] order, or in reverse when
    /// `descending` is set. Each item is a version's key and the storage id
    /// under which the version lives. A range with `lower` above `upper`
    /// lists nothing.
    ///
    /// Only versions with a recorded publish checkpoint are listed (see
    /// [`IndexedPackageVersion::checkpoint`]), so the versions published at a
    /// checkpoint are complete only from where the indexes' history begins,
    /// and once [`Self::is_history_backfill_pending`] is `false`.
    fn packages_by_checkpoint_iter(
        &self,
        lower: Bound<PackagePublishKey>,
        upper: Bound<PackagePublishKey>,
        descending: bool,
    ) -> Result<PackagesByCheckpointIterator<'_>>;

    /// Resolve the storage id holding the exact `version` of the package
    /// originally published at `original_id`.
    fn get_package_version_storage_id(
        &self,
        original_id: ObjectID,
        version: u64,
    ) -> Result<Option<ObjectID>>;

    /// Resolve the `(version, storage_id)` of the latest package in
    /// `original_id`'s upgrade lineage that existed at or before `checkpoint`.
    fn get_package_at_checkpoint(
        &self,
        original_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<(u64, ObjectID)>>;

    /// Resolve the version `object_id` had as of the end of `checkpoint`:
    /// the version recorded by the latest checkpoint at or before
    /// `checkpoint` that changed the object. That version may be a
    /// deletion or wrapping tombstone, which has no live object behind it.
    /// `None` if the object did not exist as of `checkpoint`.
    ///
    /// The caller must confirm `checkpoint` is within the index's available
    /// range, and that [`Self::is_history_backfill_pending`] is `false`; this
    /// method assumes both.
    fn get_object_version_at_checkpoint(
        &self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<SequenceNumber>>;

    /// The first checkpoint in `checkpoints` at whose end `object_id` has a version, as
    /// [`Self::get_object_version_at_checkpoint`] resolves it, with that version. `None` if it has
    /// none by the end of the range. A version at the end of a checkpoint stays at every later
    /// one, so this is the range's start when the object has a version there, and otherwise the
    /// first checkpoint in the range that changed the object.
    ///
    /// The caller must confirm the range is within the index's available range, and that
    /// [`Self::is_history_backfill_pending`] is `false`; this method assumes both.
    fn first_checkpoint_with_object_version(
        &self,
        object_id: ObjectID,
        checkpoints: RangeInclusive<CheckpointSequenceNumber>,
    ) -> Result<Option<(CheckpointSequenceNumber, SequenceNumber)>>;

    /// Iterate the versions of `object_id` within `versions`, oldest first, or newest first if
    /// `descending`, each a live object or the tombstone marking a version at which the object
    /// was deleted or wrapped (an object reference whose digest is
    /// [`crate::digests::ObjectDigest::OBJECT_DIGEST_DELETED`] or
    /// [`crate::digests::ObjectDigest::OBJECT_DIGEST_WRAPPED`]).
    ///
    /// Only versions at or below the object's version at the end of a checkpoint the indexes
    /// have committed are complete. Below the object's version at the end of the lowest
    /// checkpoint whose object state is intact (see
    /// [`RpcStateReader::get_lowest_available_checkpoint_objects`] and
    /// [`RpcStateReader::get_lowest_checkpoint_with_index_history`]), versions are pruned or
    /// about to be, and what remains there is no history: callers that read there must tell
    /// those versions apart themselves.
    fn object_versions_iter(
        &self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        descending: bool,
    ) -> Result<ObjectVersionsIterator<'_>>;

    fn get_highest_indexed_checkpoint_seq_number(&self)
    -> Result<Option<CheckpointSequenceNumber>>;

    /// Whether a restore left the checkpoint-pinned indexes behind
    /// [`Self::get_object_version_at_checkpoint`] and
    /// [`Self::get_package_at_checkpoint`] still backfilling history below the
    /// restore checkpoint. While it has, those reads can be wrong at any
    /// checkpoint the indexes cover, not just above the indexed tip, or the
    /// indexed tip lies far below the restored live state, so callers must not
    /// serve them.
    fn is_history_backfill_pending(&self) -> Result<bool>;

    /// The highest checkpoint the live-object cohort -- the indexes derivable
    /// from the live object set (owned objects, types, and balances) -- has
    /// committed, or `None` if it has not committed any checkpoint yet.
    ///
    /// This is the frontier the health check measures against. The live-object
    /// indexes are restored to the tip and follow it, whereas the
    /// ledger-history cohort backfills independently after a restore; gating
    /// health on the latter would report a node unhealthy for the whole
    /// backfill even though its live-object reads are already caught up.
    ///
    /// Defaults to [`Self::get_highest_indexed_checkpoint_seq_number`] for
    /// backends without a live/history cohort split, where every index tracks
    /// the tip together.
    fn get_highest_live_indexed_checkpoint_seq_number(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>> {
        self.get_highest_indexed_checkpoint_seq_number()
    }

    /// The chain timestamp, in milliseconds, of the checkpoint at
    /// [`Self::get_highest_indexed_checkpoint_seq_number`], or `None` while
    /// any index pipeline has no watermark yet. `Some(0)` means a watermark
    /// was written without a timestamp (e.g. a restore anchor that only
    /// records its checkpoint), so the time is unknown.
    fn get_highest_indexed_checkpoint_timestamp_ms(&self) -> Result<Option<u64>>;

    /// The chain timestamp, in milliseconds, of the checkpoint at
    /// [`Self::get_highest_live_indexed_checkpoint_seq_number`], or `None` if
    /// the live-object cohort has not committed any checkpoint yet. `Some(0)`
    /// means the time is unknown, as for
    /// [`Self::get_highest_indexed_checkpoint_timestamp_ms`].
    ///
    /// Defaults to [`Self::get_highest_indexed_checkpoint_timestamp_ms`] for
    /// backends without a live/history cohort split.
    fn get_highest_live_indexed_checkpoint_timestamp_ms(&self) -> Result<Option<u64>> {
        self.get_highest_indexed_checkpoint_timestamp_ms()
    }

    fn ledger_tx_seq_digest(&self, tx_seq: u64) -> Result<Option<LedgerTxSeqDigest>>;

    /// The sequence number of transaction `digest`, or `None` if the indexes have not committed
    /// it or it is pruned.
    fn ledger_tx_seq_by_digest(&self, digest: &TransactionDigest) -> Result<Option<u64>>;

    fn ledger_tx_seq_digest_multi_get(
        &self,
        tx_seqs: &[u64],
    ) -> Result<Vec<Option<LedgerTxSeqDigest>>> {
        tx_seqs
            .iter()
            .map(|tx_seq| self.ledger_tx_seq_digest(*tx_seq))
            .collect()
    }

    fn ledger_tx_seq_digest_iter(
        &self,
        start: u64,
        end_exclusive: u64,
        descending: bool,
    ) -> Result<LedgerTxSeqDigestIterator<'_>>;

    fn transaction_bitmap_bucket_iter(
        &self,
        dimension_key: Vec<u8>,
        start_bucket: u64,
        end_bucket_exclusive: u64,
        descending: bool,
    ) -> Result<LedgerBitmapBucketIterator<'_>>;

    fn event_bitmap_bucket_iter(
        &self,
        dimension_key: Vec<u8>,
        start_bucket: u64,
        end_bucket_exclusive: u64,
        descending: bool,
    ) -> Result<LedgerBitmapBucketIterator<'_>>;
}

#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct OwnedObjectInfo {
    pub owner: SuiAddress,
    pub object_type: StructTag,
    pub balance: Option<u64>,
    pub object_id: ObjectID,
    pub version: SequenceNumber,
}

/// Ownership category and optional owner address for querying the `object_by_owner` index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnedObjectOwner {
    Address(SuiAddress),
    Object(ObjectID),
    Shared,
    Immutable,
}

/// Sort position of an entry in an `object_by_owner` listing for a fixed [`OwnedObjectOwner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedObjectKey {
    pub object_type: StructTag,
    pub balance: Option<u64>,
    pub object_id: ObjectID,
}

/// Sort position of an entry in an `object_by_type` listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectByTypeKey {
    pub object_type: StructTag,
    pub object_id: ObjectID,
}

/// Entry yielded by [`RpcIndexes::objects_by_type_iter`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectByTypeInfo {
    pub object_type: StructTag,
    pub object_id: ObjectID,
    pub version: SequenceNumber,
}

/// Entry yielded by [`RpcIndexes::dynamic_field_iter`], carrying both the sort key and the field
/// object's version from the `object_by_owner` index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicFieldEntry {
    pub parent: ObjectID,
    pub field_id: ObjectID,
    pub object_type: StructTag,
    /// Coin balance when the owned child is a `Coin<T>` (e.g. a dynamic object field's value
    /// object or a coin transferred directly to `parent`), `None` for non-coin objects including
    /// `Field<K, V>`.
    pub balance: Option<u64>,
    pub version: SequenceNumber,
}

impl DynamicFieldEntry {
    pub fn key(&self) -> DynamicFieldKey {
        DynamicFieldKey {
            parent: self.parent,
            field_id: self.field_id,
            object_type: self.object_type.clone(),
            balance: self.balance,
        }
    }

    pub fn into_key(self) -> DynamicFieldKey {
        DynamicFieldKey {
            parent: self.parent,
            field_id: self.field_id,
            object_type: self.object_type,
            balance: self.balance,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct DynamicFieldKey {
    pub parent: ObjectID,
    pub field_id: ObjectID,
    /// The object's Move type. The owned-object index sorts by `(type, balance?, object id)`, so
    /// this is needed -- together with `balance` and `field_id` -- to resume a paginated scan at
    /// this entry.
    pub object_type: StructTag,
    /// Coin balance when the entry is a `Coin<T>` indexed under `ObjectOwner(parent)`, `None`
    /// otherwise.
    pub balance: Option<u64>,
}

impl DynamicFieldKey {
    pub fn new<P: Into<ObjectID>>(parent: P, field_id: ObjectID, object_type: StructTag) -> Self {
        Self {
            parent: parent.into(),
            field_id,
            object_type,
            balance: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct DynamicFieldIndexInfo {
    // field_id of this dynamic field is a part of the Key
    pub dynamic_field_kind: DynamicFieldType,

    pub name_type: TypeTag,
    pub name_value: Vec<u8>,
    pub value_type: TypeTag,

    /// ObjectId of the child object when `dynamic_field_type == DynamicFieldType::DynamicObject`
    pub dynamic_object_id: Option<ObjectID>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct CoinInfo {
    pub coin_metadata_object_id: Option<ObjectID>,
    pub treasury_object_id: Option<ObjectID>,
    pub regulated_coin_metadata_object_id: Option<ObjectID>,
}

#[derive(Default, Copy, Clone, Debug, Eq, PartialEq)]
pub struct BalanceInfo {
    pub coin_balance: u64,
    pub address_balance: u64,
}

#[derive(Clone, Serialize, Deserialize, Eq, PartialEq, Debug)]
pub struct TransactionInfo {
    pub checkpoint: u64,
    pub balance_changes: Vec<BalanceChange>,
    pub object_types: HashMap<ObjectID, ObjectType>,
}

impl TransactionInfo {
    pub fn new(
        _transaction: &TransactionData,
        effects: &TransactionEffects,
        input_objects: &[Object],
        output_objects: &[Object],
        checkpoint: u64,
    ) -> TransactionInfo {
        let balance_changes = derive_balance_changes(effects, input_objects, output_objects);

        let object_types = input_objects
            .iter()
            .chain(output_objects)
            .map(|object| (object.id(), ObjectType::from(object)))
            .collect();

        TransactionInfo {
            checkpoint,
            balance_changes,
            object_types,
        }
    }
}

#[derive(Clone, Default, Eq, PartialEq, Debug)]
pub struct EpochInfo {
    pub epoch: u64,
    pub protocol_version: Option<u64>,
    pub start_timestamp_ms: Option<u64>,
    pub end_timestamp_ms: Option<u64>,
    pub start_checkpoint: Option<u64>,
    pub end_checkpoint: Option<u64>,
    pub reference_gas_price: Option<u64>,
    /// System state as of the start of the epoch.
    pub system_state: Option<crate::sui_system_state::SuiSystemState>,
    /// `network_total_transactions` at the epoch's last checkpoint: one past the sequence number
    /// of the epoch's last transaction.
    pub tx_hi: Option<u64>,
    pub safe_mode: Option<bool>,
    pub epoch_commitments: Option<Vec<crate::messages_checkpoint::CheckpointCommitment>>,
    // Counters from the epoch's `SystemEpochInfoEvent`, left `None` when the epoch ended in safe
    // mode, which emits no such event.
    pub total_stake: Option<u64>,
    pub storage_fund_balance: Option<u64>,
    pub storage_fund_reinvestment: Option<u64>,
    pub storage_charge: Option<u64>,
    pub storage_rebate: Option<u64>,
    pub stake_subsidy_amount: Option<u64>,
    pub total_gas_fees: Option<u64>,
    pub total_stake_rewards_distributed: Option<u64>,
    pub leftover_storage_fund_inflow: Option<u64>,
}
