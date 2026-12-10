// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The Merkle tree of the checkpoints of an epoch, which post-quantum block witnesses sign.
//!
//! Leaf `i` is the digest of checkpoint `first + i`, where `first` is the first checkpoint that the
//! checkpoint builder builds in the epoch. The builder appends each checkpoint before it sends the
//! BLS signature of the checkpoint to consensus. A block that carries the BLS signature of a
//! checkpoint therefore also carries a witness whose tree covers the checkpoint.
//!
//! [`CheckpointWitnesses`] gives consensus the tree that the witness of each own block signs, and
//! checks the trees in the witnesses of other validators against the local tree. Verified trees of
//! validators with a quorum of stake certify the checkpoints that they cover.

use std::sync::Arc;

use consensus_config::{AuthorityIndex, Committee as ConsensusCommittee};
use consensus_core::{BlockWitness, BlockWitnessHandler};
use parking_lot::Mutex;
use shared_crypto::{
    merkle_accumulator::MerkleAccumulator,
    signed_info::{SignedClass, SignedHash, SignedInfo, SignedTree},
    tree_tracker::{Observation, TreeTracker},
};
use sui_types::message_envelope::Message as _;
use sui_types::messages_checkpoint::{CheckpointSequenceNumber, CheckpointSummary};
use tracing::{error, warn};

use crate::epoch::epoch_metrics::EpochMetrics;

/// The leaf of a checkpoint in the checkpoint tree.
pub fn checkpoint_hash(summary: &CheckpointSummary) -> SignedHash {
    SignedHash::new(summary.digest().into_inner())
}

pub struct CheckpointWitnesses {
    first: CheckpointSequenceNumber,
    hostnames: Vec<String>,
    metrics: Arc<EpochMetrics>,
    inner: Mutex<Inner>,
}

struct Inner {
    tree: MerkleAccumulator,
    tracker: TreeTracker<Arc<BlockWitness>>,
}

impl CheckpointWitnesses {
    /// `first` is the first checkpoint that the checkpoint builder builds in the epoch of
    /// `committee`.
    pub fn new(
        committee: &ConsensusCommittee,
        first: CheckpointSequenceNumber,
        metrics: Arc<EpochMetrics>,
    ) -> Self {
        let stakes = committee
            .authorities()
            .map(|(_, authority)| authority.stake)
            .collect();
        let hostnames = committee
            .authorities()
            .map(|(_, authority)| authority.hostname.clone())
            .collect();
        metrics.pq_checkpoint_tree_size.set(0);
        metrics.pq_certified_checkpoint.set(0);
        Self {
            first,
            hostnames,
            metrics,
            inner: Mutex::new(Inner {
                tree: MerkleAccumulator::new(),
                tracker: TreeTracker::new(
                    SignedClass::Checkpoint,
                    stakes,
                    committee.quorum_threshold(),
                ),
            }),
        }
    }

    /// Appends a checkpoint that the builder built. A checkpoint that the tree holds already, for
    /// example one that the builder built again after a restart, is ignored.
    pub fn append(&self, summary: &CheckpointSummary) {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        let next = self.first + inner.tree.num_leaves();
        if summary.sequence_number < next {
            return;
        }
        if summary.sequence_number > next {
            error!(
                "Checkpoint {} does not follow checkpoint {} of the post-quantum checkpoint tree",
                summary.sequence_number,
                next.saturating_sub(1)
            );
            return;
        }
        inner.tree.append(&checkpoint_hash(summary));
        self.metrics
            .pq_checkpoint_tree_size
            .set(inner.tree.num_leaves() as i64);
        for (signer, observation) in inner.tracker.on_local_growth(&inner.tree) {
            self.record(&inner.tracker, signer, observation);
        }
    }

    fn record(
        &self,
        tracker: &TreeTracker<Arc<BlockWitness>>,
        signer: usize,
        observation: Observation,
    ) {
        let hostname = &self.hostnames[signer];
        if let Observation::Mismatch { signed, local } = &observation {
            warn!(
                "The checkpoint tree that {hostname} signed differs from the local tree: \
                 signed {signed:?}, local {local:?}"
            );
        }
        self.metrics
            .pq_checkpoint_tree_observations
            .with_label_values(&[hostname.as_str(), observation.label()])
            .inc();
        if observation == Observation::Verified
            && let Some(certified) = self.certified_checkpoint_of(tracker)
        {
            self.metrics.pq_certified_checkpoint.set(certified as i64);
        }
    }

    fn certified_checkpoint_of(
        &self,
        tracker: &TreeTracker<Arc<BlockWitness>>,
    ) -> Option<CheckpointSequenceNumber> {
        let size = tracker.certified_size();
        (size > 0).then(|| self.first + size - 1)
    }

    /// The highest checkpoint that verified trees of a quorum of stake cover.
    pub fn certified_checkpoint(&self) -> Option<CheckpointSequenceNumber> {
        self.certified_checkpoint_of(&self.inner.lock().tracker)
    }

    /// The tree that the witness of the next own block signs, or None before the first checkpoint.
    pub fn signed_tree(&self) -> Option<SignedTree> {
        self.inner.lock().tree.signed_tree()
    }
}

impl BlockWitnessHandler for CheckpointWitnesses {
    fn signed_infos(&self) -> Vec<(SignedClass, SignedInfo)> {
        self.signed_tree()
            .map(|tree| (SignedClass::Checkpoint, tree.into()))
            .into_iter()
            .collect()
    }

    fn on_witness(&self, author: AuthorityIndex, witness: &Arc<BlockWitness>) {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        let observation = inner.tracker.observe(
            author.value(),
            witness.infos(),
            witness.clone(),
            &inner.tree,
        );
        self.record(&inner.tracker, author.value(), observation);
    }
}

#[cfg(test)]
mod tests {
    use consensus_config::{PqKeyPair, local_committee_and_keys_with_pq_keys};
    use prometheus::Registry;
    use shared_crypto::signed_info::SignedInfos;
    use sui_protocol_config::ProtocolConfig;
    use sui_types::base_types::ExecutionDigests;
    use sui_types::digests::{TransactionDigest, TransactionEffectsDigest};
    use sui_types::gas::GasCostSummary;
    use sui_types::messages_checkpoint::CheckpointContents;

    use super::*;

    const FIRST: CheckpointSequenceNumber = 11;

    fn summaries(count: u64) -> Vec<CheckpointSummary> {
        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
        let mut previous = None;
        (FIRST..FIRST + count)
            .map(|sequence_number| {
                let contents =
                    CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::new(
                        TransactionDigest::random(),
                        TransactionEffectsDigest::ZERO,
                    )]);
                let summary = CheckpointSummary::new(
                    &protocol_config,
                    1,
                    sequence_number,
                    0,
                    &contents,
                    previous,
                    GasCostSummary::default(),
                    None,
                    0,
                    vec![],
                    vec![],
                );
                previous = Some(summary.digest());
                summary
            })
            .collect()
    }

    /// A witness of `author` that signs the tree of `summaries`.
    fn witness(
        keys: &[PqKeyPair],
        author: u32,
        summaries: &[CheckpointSummary],
    ) -> Arc<BlockWitness> {
        let leaves = summaries.iter().map(checkpoint_hash).collect::<Vec<_>>();
        let tree = MerkleAccumulator::from_leaves(&leaves);
        let infos = SignedInfos::new(1)
            .with(
                SignedClass::ConsensusBlock,
                SignedHash::new([author as u8; 32]),
            )
            .with(SignedClass::Checkpoint, tree.signed_tree().unwrap());
        Arc::new(BlockWitness::sign(infos, &keys[author as usize]))
    }

    fn authority(index: u32) -> AuthorityIndex {
        AuthorityIndex::new_for_test(index)
    }

    #[tokio::test]
    async fn trees_of_a_quorum_certify_the_checkpoints_that_they_cover() {
        let (committee, keypairs) =
            local_committee_and_keys_with_pq_keys(1, vec![1; 4], &[true; 4]);
        let keys = keypairs
            .into_iter()
            .map(|(_, _, pq)| pq.unwrap())
            .collect::<Vec<_>>();
        let metrics = EpochMetrics::new(&Registry::new());
        let witnesses = CheckpointWitnesses::new(&committee, FIRST, metrics.clone());
        assert!(witnesses.signed_infos().is_empty());

        let all = summaries(6);
        for summary in &all[..4] {
            witnesses.append(summary);
        }
        // Checkpoints that the tree holds, and checkpoints after a gap, are ignored.
        witnesses.append(&all[1]);
        witnesses.append(&all[5]);
        assert_eq!(metrics.pq_checkpoint_tree_size.get(), 4);

        witnesses.on_witness(authority(0), &witness(&keys, 0, &all[..4]));
        witnesses.on_witness(authority(1), &witness(&keys, 1, &all[..4]));
        assert_eq!(witnesses.certified_checkpoint(), None);
        witnesses.on_witness(authority(2), &witness(&keys, 2, &all[..3]));
        assert_eq!(witnesses.certified_checkpoint(), Some(FIRST + 2));

        // Authority 2 signs more checkpoints than the local tree has. The entry is checked once
        // the local tree reaches its size.
        witnesses.on_witness(authority(2), &witness(&keys, 2, &all[..6]));
        witnesses.append(&all[4]);
        assert_eq!(witnesses.certified_checkpoint(), Some(FIRST + 2));
        witnesses.append(&all[5]);
        assert_eq!(witnesses.certified_checkpoint(), Some(FIRST + 3));
        assert_eq!(metrics.pq_certified_checkpoint.get(), (FIRST + 3) as i64);

        // Authority 3 signs a tree of other checkpoints.
        let mut forked = all[..2].to_vec();
        forked.extend(summaries(3).into_iter().skip(2));
        witnesses.on_witness(authority(3), &witness(&keys, 3, &forked));
        let hostname = &committee.authority(authority(3)).hostname;
        assert_eq!(
            metrics
                .pq_checkpoint_tree_observations
                .with_label_values(&[hostname.as_str(), "mismatch"])
                .get(),
            1
        );

        let infos = witnesses.signed_infos();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].0, SignedClass::Checkpoint);
        assert_eq!(infos[0].1.as_tree().unwrap().num_leaves(), 6);
    }
}
