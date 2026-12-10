// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use super::error::Result;
use crate::base_types::VerifiedExecutionData;
use crate::checkpoint_pq_certificate::{PqCheckpointCertificate, PqCommittee};
use crate::committee::Committee;
use crate::messages_checkpoint::{
    CheckpointContents, VerifiedCheckpoint, VerifiedCheckpointContents,
};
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

    /// Keeps a post-quantum certificate of `checkpoint` that the caller verified. A store keeps one
    /// certificate per epoch: the newest one of the current epoch, and the one of the last
    /// checkpoint of a past epoch.
    fn insert_pq_checkpoint_certificate(
        &self,
        _checkpoint: &VerifiedCheckpoint,
        _certificate: &PqCheckpointCertificate,
    ) -> Result<()> {
        Ok(())
    }

    /// Adds `checkpoint`, which a verified post-quantum certificate covers, to the post-quantum
    /// checkpoint tree of its epoch, so that the store can build certificates of it.
    /// `next_epoch_pq_committee` is the committee that the leaf of the last checkpoint of an epoch
    /// binds.
    fn insert_pq_checkpoint_leaf(
        &self,
        _checkpoint: &VerifiedCheckpoint,
        _next_epoch_pq_committee: Option<&PqCommittee>,
    ) -> Result<()> {
        Ok(())
    }

    /// Stores the post-quantum keys of the committee of an epoch, which the caller learned from a
    /// verified certificate of the last checkpoint of the previous epoch.
    fn insert_pq_committee(&self, _committee: &PqCommittee) -> Result<()> {
        Ok(())
    }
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

    fn insert_pq_checkpoint_certificate(
        &self,
        checkpoint: &VerifiedCheckpoint,
        certificate: &PqCheckpointCertificate,
    ) -> Result<()> {
        (*self).insert_pq_checkpoint_certificate(checkpoint, certificate)
    }

    fn insert_pq_checkpoint_leaf(
        &self,
        checkpoint: &VerifiedCheckpoint,
        next_epoch_pq_committee: Option<&PqCommittee>,
    ) -> Result<()> {
        (*self).insert_pq_checkpoint_leaf(checkpoint, next_epoch_pq_committee)
    }

    fn insert_pq_committee(&self, committee: &PqCommittee) -> Result<()> {
        (*self).insert_pq_committee(committee)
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

    fn insert_pq_checkpoint_certificate(
        &self,
        checkpoint: &VerifiedCheckpoint,
        certificate: &PqCheckpointCertificate,
    ) -> Result<()> {
        (**self).insert_pq_checkpoint_certificate(checkpoint, certificate)
    }

    fn insert_pq_checkpoint_leaf(
        &self,
        checkpoint: &VerifiedCheckpoint,
        next_epoch_pq_committee: Option<&PqCommittee>,
    ) -> Result<()> {
        (**self).insert_pq_checkpoint_leaf(checkpoint, next_epoch_pq_committee)
    }

    fn insert_pq_committee(&self, committee: &PqCommittee) -> Result<()> {
        (**self).insert_pq_committee(committee)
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

    fn insert_pq_checkpoint_certificate(
        &self,
        checkpoint: &VerifiedCheckpoint,
        certificate: &PqCheckpointCertificate,
    ) -> Result<()> {
        (**self).insert_pq_checkpoint_certificate(checkpoint, certificate)
    }

    fn insert_pq_checkpoint_leaf(
        &self,
        checkpoint: &VerifiedCheckpoint,
        next_epoch_pq_committee: Option<&PqCommittee>,
    ) -> Result<()> {
        (**self).insert_pq_checkpoint_leaf(checkpoint, next_epoch_pq_committee)
    }

    fn insert_pq_committee(&self, committee: &PqCommittee) -> Result<()> {
        (**self).insert_pq_committee(committee)
    }
}
