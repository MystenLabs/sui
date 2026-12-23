// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use super::error::Result;
use crate::base_types::VerifiedExecutionData;
use crate::committee::Committee;
use crate::committee::EpochId;
use crate::messages_checkpoint::{
    CheckpointContents, CheckpointSequenceNumber, VerifiedCheckpoint, VerifiedCheckpointContents,
};
use crate::pq_sign_info::PqQuorumSignInfo;
use crate::storage::ReadStore;

pub trait WriteStore: ReadStore {
    fn insert_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()>;
    fn update_highest_synced_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()>;
    fn update_highest_verified_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()>;
    fn insert_checkpoint_contents(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: VerifiedCheckpointContents,
    ) -> Result<()>;

    /// Inserts verified transactions and effects of a checkpoint whose contents are synced in
    /// pages, without the checkpoint contents.
    fn insert_transactions_and_effects(&self, data: &[VerifiedExecutionData]) -> Result<()>;

    /// Records the contents of a checkpoint without its full contents. The caller must have
    /// inserted every transaction and effects of the checkpoint first, because readers treat
    /// stored contents as proof that they are available.
    fn insert_checkpoint_contents_digests(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: CheckpointContents,
    ) -> Result<()>;

    fn insert_committee(&self, new_committee: Committee) -> Result<()>;

    /// Stores the post-quantum signatures of a checkpoint. The caller must have verified them
    /// against the checkpoint summary.
    fn insert_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
        signatures: &PqQuorumSignInfo,
    ) -> Result<()>;

    fn get_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqQuorumSignInfo>;

    fn get_epoch_last_checkpoint(&self, epoch: EpochId) -> Option<VerifiedCheckpoint>;
}

impl<T: WriteStore + ?Sized> WriteStore for &T {
    fn insert_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (*self).insert_checkpoint(checkpoint)
    }

    fn update_highest_synced_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (*self).update_highest_synced_checkpoint(checkpoint)
    }

    fn update_highest_verified_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (*self).update_highest_verified_checkpoint(checkpoint)
    }

    fn insert_checkpoint_contents(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: VerifiedCheckpointContents,
    ) -> Result<()> {
        (*self).insert_checkpoint_contents(checkpoint, contents)
    }

    fn insert_transactions_and_effects(&self, data: &[VerifiedExecutionData]) -> Result<()> {
        (*self).insert_transactions_and_effects(data)
    }

    fn insert_checkpoint_contents_digests(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: CheckpointContents,
    ) -> Result<()> {
        (*self).insert_checkpoint_contents_digests(checkpoint, contents)
    }

    fn insert_committee(&self, new_committee: Committee) -> Result<()> {
        (*self).insert_committee(new_committee)
    }

    fn insert_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
        signatures: &PqQuorumSignInfo,
    ) -> Result<()> {
        (*self).insert_checkpoint_pq_signatures(sequence_number, signatures)
    }

    fn get_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqQuorumSignInfo> {
        (*self).get_checkpoint_pq_signatures(sequence_number)
    }

    fn get_epoch_last_checkpoint(&self, epoch: EpochId) -> Option<VerifiedCheckpoint> {
        (*self).get_epoch_last_checkpoint(epoch)
    }
}

impl<T: WriteStore + ?Sized> WriteStore for Box<T> {
    fn insert_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (**self).insert_checkpoint(checkpoint)
    }

    fn update_highest_synced_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (**self).update_highest_synced_checkpoint(checkpoint)
    }

    fn update_highest_verified_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (**self).update_highest_verified_checkpoint(checkpoint)
    }

    fn insert_checkpoint_contents(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: VerifiedCheckpointContents,
    ) -> Result<()> {
        (**self).insert_checkpoint_contents(checkpoint, contents)
    }

    fn insert_transactions_and_effects(&self, data: &[VerifiedExecutionData]) -> Result<()> {
        (**self).insert_transactions_and_effects(data)
    }

    fn insert_checkpoint_contents_digests(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: CheckpointContents,
    ) -> Result<()> {
        (**self).insert_checkpoint_contents_digests(checkpoint, contents)
    }

    fn insert_committee(&self, new_committee: Committee) -> Result<()> {
        (**self).insert_committee(new_committee)
    }

    fn insert_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
        signatures: &PqQuorumSignInfo,
    ) -> Result<()> {
        (**self).insert_checkpoint_pq_signatures(sequence_number, signatures)
    }

    fn get_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqQuorumSignInfo> {
        (**self).get_checkpoint_pq_signatures(sequence_number)
    }

    fn get_epoch_last_checkpoint(&self, epoch: EpochId) -> Option<VerifiedCheckpoint> {
        (**self).get_epoch_last_checkpoint(epoch)
    }
}

impl<T: WriteStore + ?Sized> WriteStore for Arc<T> {
    fn insert_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (**self).insert_checkpoint(checkpoint)
    }

    fn update_highest_synced_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (**self).update_highest_synced_checkpoint(checkpoint)
    }

    fn update_highest_verified_checkpoint(&self, checkpoint: &VerifiedCheckpoint) -> Result<()> {
        (**self).update_highest_verified_checkpoint(checkpoint)
    }

    fn insert_checkpoint_contents(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: VerifiedCheckpointContents,
    ) -> Result<()> {
        (**self).insert_checkpoint_contents(checkpoint, contents)
    }

    fn insert_transactions_and_effects(&self, data: &[VerifiedExecutionData]) -> Result<()> {
        (**self).insert_transactions_and_effects(data)
    }

    fn insert_checkpoint_contents_digests(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: CheckpointContents,
    ) -> Result<()> {
        (**self).insert_checkpoint_contents_digests(checkpoint, contents)
    }

    fn insert_committee(&self, new_committee: Committee) -> Result<()> {
        (**self).insert_committee(new_committee)
    }

    fn insert_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
        signatures: &PqQuorumSignInfo,
    ) -> Result<()> {
        (**self).insert_checkpoint_pq_signatures(sequence_number, signatures)
    }

    fn get_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqQuorumSignInfo> {
        (**self).get_checkpoint_pq_signatures(sequence_number)
    }

    fn get_epoch_last_checkpoint(&self, epoch: EpochId) -> Option<VerifiedCheckpoint> {
        (**self).get_epoch_last_checkpoint(epoch)
    }
}
