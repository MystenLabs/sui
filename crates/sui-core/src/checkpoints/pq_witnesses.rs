// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The Merkle tree of the checkpoints of an epoch, which post-quantum block witnesses sign, and the
//! post-quantum certificates of checkpoints that the witnesses form.
//!
//! Leaf `i` is the [`checkpoint_leaf`] of checkpoint `first + i`, where `first` is the first
//! checkpoint of the epoch. The tree covers one epoch. On a validator, the checkpoint builder
//! appends each checkpoint before it sends the BLS signature of the checkpoint to consensus. A block
//! that carries the BLS signature of a checkpoint therefore also carries a witness whose tree covers
//! the checkpoint. State sync appends each checkpoint that a verified certificate covers.
//!
//! [`CheckpointWitnesses`] gives consensus the tree that the witness of each own block signs, and
//! keeps the newest verified witness of each validator. The witnesses come from consensus blocks on
//! a validator, and from the certificates that state sync verifies on every node. A witness is
//! verified when its tree equals the local tree at its size. Verified trees of validators with a
//! quorum of stake certify the checkpoints that they cover, and [`CheckpointWitnesses::certificate`]
//! builds the certificate of any of them from those witnesses and the path of the checkpoint in each
//! tree.
//!
//! The checkpoint store keeps the leaves of the current epoch's tree, and one certificate per past
//! epoch: the certificate of its last checkpoint, whose witnesses sign the whole tree of the epoch.
//! A restart rebuilds the tree from the leaves, and does not read checkpoints. The leaf of the last
//! checkpoint of the epoch binds the next epoch's committee, which the store keeps in the same
//! batch. The tree of a past epoch comes from the checkpoint summaries, which nodes keep.
//!
//! [`checkpoint_leaf`]: sui_types::checkpoint_pq_certificate::checkpoint_leaf

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use consensus_config::{AuthorityIndex, Committee as ConsensusCommittee, PqWitness};
use consensus_core::{BlockWitness, BlockWitnessHandler};
use fastcrypto::traits::ToFromBytes as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use shared_crypto::{
    merkle_accumulator::MerkleAccumulator,
    signed_info::{SignedClass, SignedHash, SignedInfo, SignedTree},
    tree_tracker::{Observation, TreeTracker},
};
use sui_types::base_types::AuthorityName;
use sui_types::checkpoint_pq_certificate::{
    PqCertificateEntry, PqCheckpointCertificate, PqCommittee,
};
use sui_types::committee::EpochId;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use tokio::sync::watch;
use tracing::{error, info, warn};
use typed_store::Map as _;

use crate::checkpoints::CheckpointStore;
use crate::epoch::epoch_metrics::EpochMetrics;

/// A leaf of the checkpoint tree, as the checkpoint store keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCheckpointLeaf {
    pub leaf: SignedHash,
    /// Whether the checkpoint is the last of its epoch. Its leaf binds the next epoch's
    /// committee, which the checkpoint store keeps.
    pub last_of_epoch: bool,
}

pub struct CheckpointWitnesses {
    epoch: EpochId,
    first: CheckpointSequenceNumber,
    /// The Sui name of each consensus authority, by authority index.
    names: Vec<AuthorityName>,
    hostnames: Vec<String>,
    metrics: Arc<EpochMetrics>,
    /// Set by [`Self::start`]. The certificate of the last checkpoint is stored only after it.
    store: OnceLock<Arc<CheckpointStore>>,
    /// The highest checkpoint that verified trees of a quorum cover. The last checkpoint of the
    /// epoch appears here once its certificate is stored.
    certified: watch::Sender<Option<CheckpointSequenceNumber>>,
    inner: Mutex<Inner>,
}

struct Inner {
    tree: MerkleAccumulator,
    /// Keeps the serialized witness of each signer.
    tracker: TreeTracker<Bytes>,
    /// The last checkpoint of the epoch and the next epoch's committee, once the tree holds it.
    end_of_epoch: Option<(CheckpointSequenceNumber, Option<PqCommittee>)>,
    /// Whether the store holds the certificate of the last checkpoint of the epoch.
    final_certificate_stored: bool,
}

impl CheckpointWitnesses {
    /// `first` is the first checkpoint of the epoch of `committee`.
    pub fn new(
        committee: &ConsensusCommittee,
        first: CheckpointSequenceNumber,
        metrics: Arc<EpochMetrics>,
    ) -> Self {
        let stakes = committee
            .authorities()
            .map(|(_, authority)| authority.stake)
            .collect();
        let names = committee
            .authorities()
            .map(|(_, authority)| {
                AuthorityName::from_bytes(authority.authority_name.to_bytes())
                    .expect("A consensus authority name is a Sui authority name")
            })
            .collect();
        let hostnames = committee
            .authorities()
            .map(|(_, authority)| authority.hostname.clone())
            .collect();
        metrics.pq_checkpoint_tree_size.set(0);
        metrics.pq_certified_checkpoint.set(0);
        Self {
            epoch: committee.epoch(),
            first,
            names,
            hostnames,
            metrics,
            store: OnceLock::new(),
            certified: watch::Sender::new(None),
            inner: Mutex::new(Inner {
                tree: MerkleAccumulator::new(),
                tracker: TreeTracker::new(
                    SignedClass::Checkpoint,
                    stakes,
                    committee.quorum_threshold(),
                ),
                end_of_epoch: None,
                final_certificate_stored: false,
            }),
        }
    }

    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    /// Rebuilds the tree from the leaves in `store`, deletes the leaves of earlier epochs, and lets
    /// `store` build certificates of the epoch from the tree. Call it before checkpoints of the
    /// epoch are appended. Later calls do nothing.
    pub fn start(self: &Arc<Self>, store: Arc<CheckpointStore>) {
        if self.store.set(store.clone()).is_err() {
            return;
        }
        let tables = &store.tables;
        // The store builds the tree of a past epoch from the checkpoint summaries. Range deletes
        // are not available on every storage backend, so the keys are deleted one by one. This
        // runs once per epoch.
        let earlier: Vec<_> = tables
            .pq_checkpoint_leaves
            .safe_iter_with_bounds(None, Some(self.first))
            .map(|item| item.map(|(sequence_number, _)| sequence_number))
            .collect::<Result<_, _>>()
            .expect("Reading the post-quantum checkpoint leaves should not fail");
        if !earlier.is_empty() {
            let mut batch = tables.pq_checkpoint_leaves.batch();
            batch
                .delete_batch(&tables.pq_checkpoint_leaves, earlier.iter())
                .expect("Deleting the leaves of earlier epochs should not fail");
            batch
                .write()
                .expect("Deleting the leaves of earlier epochs should not fail");
        }
        let next_epoch_pq_committee = store
            .get_pq_committee(self.epoch + 1)
            .expect("Reading the post-quantum committees should not fail");
        let final_certificate_stored = tables
            .pq_epoch_certificates
            .contains_key(&self.epoch)
            .expect("Reading the post-quantum certificates should not fail");
        // State sync writes a leaf and then appends it to the tree that the store has. The tree
        // goes to the store before the leaves are read, and the lock is held until they are
        // appended. A leaf that the read misses was written after the tree went to the store, so
        // state sync appends it after the rebuild.
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        store.set_pq_checkpoint_witnesses(self);
        inner.final_certificate_stored = final_certificate_stored;
        let mut leaves = 0;
        for item in tables
            .pq_checkpoint_leaves
            .safe_iter_with_bounds(Some(self.first), None)
        {
            let (sequence_number, leaf) =
                item.expect("Reading the post-quantum checkpoint leaves should not fail");
            let next = if leaf.last_of_epoch {
                next_epoch_pq_committee.clone()
            } else {
                None
            };
            self.append_locked(inner, sequence_number, &leaf, next);
            leaves += 1;
            // State sync stores the leaves of the next epoch before the node reconfigures.
            if leaf.last_of_epoch {
                break;
            }
        }
        info!(
            "Rebuilt the post-quantum checkpoint tree of epoch {} from {leaves} stored leaves",
            self.epoch
        );
        self.on_certified(inner);
    }

    /// Appends the leaf of a checkpoint. `next_epoch_pq_committee` is the committee that the leaf
    /// of the last checkpoint of the epoch binds. A checkpoint that the tree holds already, for
    /// example one that the builder built again after a restart, is ignored.
    pub fn append(
        &self,
        sequence_number: CheckpointSequenceNumber,
        leaf: &StoredCheckpointLeaf,
        next_epoch_pq_committee: Option<PqCommittee>,
    ) {
        self.append_locked(
            &mut self.inner.lock(),
            sequence_number,
            leaf,
            next_epoch_pq_committee,
        );
    }

    fn append_locked(
        &self,
        inner: &mut Inner,
        sequence_number: CheckpointSequenceNumber,
        leaf: &StoredCheckpointLeaf,
        next_epoch_pq_committee: Option<PqCommittee>,
    ) {
        let next = self.first + inner.tree.num_leaves();
        if sequence_number < next {
            return;
        }
        if sequence_number > next {
            error!(
                "Checkpoint {sequence_number} does not follow checkpoint {} of the post-quantum \
                 checkpoint tree",
                next.saturating_sub(1)
            );
            return;
        }
        inner.tree.append(&leaf.leaf);
        if leaf.last_of_epoch {
            inner.end_of_epoch = Some((sequence_number, next_epoch_pq_committee));
        }
        self.metrics
            .pq_checkpoint_tree_size
            .set(inner.tree.num_leaves() as i64);
        for (signer, observation) in inner.tracker.on_local_growth(&inner.tree) {
            self.record(signer, &observation);
        }
        self.on_certified(inner);
    }

    /// Observes the witnesses of a certificate of a checkpoint of this epoch that the caller
    /// verified. Their trees are verified against the local tree, as the trees in consensus blocks
    /// are.
    pub fn observe_certificate(&self, certificate: &PqCheckpointCertificate) {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
        for entry in certificate.entries() {
            let Some(signer) = self.names.iter().position(|name| *name == entry.authority) else {
                continue;
            };
            let Ok(witness) = bcs::from_bytes::<PqWitness>(&entry.witness) else {
                continue;
            };
            let observation = inner.tracker.observe(
                signer,
                &witness.infos,
                Bytes::from(entry.witness.clone()),
                &inner.tree,
            );
            self.record(signer, &observation);
        }
        self.on_certified(inner);
    }

    fn record(&self, signer: usize, observation: &Observation) {
        let hostname = &self.hostnames[signer];
        if let Observation::Mismatch { signed, local } = observation {
            warn!(
                "The checkpoint tree that {hostname} signed differs from the local tree: \
                 signed {signed:?}, local {local:?}"
            );
        }
        self.metrics
            .pq_checkpoint_tree_observations
            .with_label_values(&[hostname.as_str(), observation.label()])
            .inc();
    }

    fn certified_checkpoint_of(&self, inner: &Inner) -> Option<CheckpointSequenceNumber> {
        let size = inner.tracker.certified_size();
        (size > 0).then(|| self.first + size - 1)
    }

    /// Publishes the certified checkpoint. Once a quorum certifies the last checkpoint of the
    /// epoch, it first stores the certificate of that checkpoint, which is the one certificate
    /// that the store keeps for the epoch.
    fn on_certified(&self, inner: &mut Inner) {
        let Some(certified) = self.certified_checkpoint_of(inner) else {
            return;
        };
        self.metrics.pq_certified_checkpoint.set(certified as i64);
        let Some(store) = self.store.get() else {
            return;
        };
        if let Some((last, _)) = &inner.end_of_epoch
            && certified >= *last
            && !inner.final_certificate_stored
        {
            let certificate = self
                .certificate_of(inner, *last)
                .expect("Verified trees of a quorum cover every certified checkpoint");
            if let Err(e) = store.insert_pq_epoch_certificate(self.epoch, &certificate) {
                error!("Cannot store the post-quantum certificate of checkpoint {last}: {e}");
                return;
            }
            inner.final_certificate_stored = true;
        }
        self.certified.send_replace(Some(certified));
    }

    /// The certificate of `sequence_number`, from the verified trees that cover it. None if those
    /// trees do not hold a quorum of stake.
    fn certificate_of(
        &self,
        inner: &Inner,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqCheckpointCertificate> {
        let index = sequence_number.checked_sub(self.first)?;
        if index >= inner.tracker.certified_size() {
            return None;
        }
        let mut entries = Vec::new();
        let mut proofs = BTreeMap::new();
        for (signer, tree, witness) in inner.tracker.witnesses_covering(index + 1) {
            proofs.entry(tree.num_leaves()).or_insert_with(|| {
                inner
                    .tree
                    .proof_at(index, tree.num_leaves())
                    .expect("A verified tree is not larger than the local tree")
            });
            entries.push(PqCertificateEntry {
                authority: self.names[signer],
                witness: witness.to_vec(),
            });
        }
        let next_epoch_pq_committee = match &inner.end_of_epoch {
            Some((last, committee)) if *last == sequence_number => committee.clone(),
            _ => None,
        };
        Some(PqCheckpointCertificate::new(
            sequence_number,
            entries,
            proofs,
            next_epoch_pq_committee,
        ))
    }

    /// The certificate of the highest certified checkpoint at or below `sequence_number`. None if
    /// no checkpoint of the epoch at or below it is certified.
    pub fn certificate(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqCheckpointCertificate> {
        let inner = self.inner.lock();
        let certified = self.certified_checkpoint_of(&inner)?;
        self.certificate_of(&inner, sequence_number.min(certified))
    }

    /// The highest checkpoint that verified trees of a quorum of stake cover.
    pub fn certified_checkpoint(&self) -> Option<CheckpointSequenceNumber> {
        self.certified_checkpoint_of(&self.inner.lock())
    }

    /// Whether the tree holds `sequence_number`.
    pub fn holds(&self, sequence_number: CheckpointSequenceNumber) -> bool {
        sequence_number >= self.first
            && sequence_number - self.first < self.inner.lock().tree.num_leaves()
    }

    /// Waits until a quorum certifies `sequence_number`. For the last checkpoint of the epoch, it
    /// also waits until the store holds its certificate.
    pub async fn wait_for_certificate(&self, sequence_number: CheckpointSequenceNumber) {
        let mut receiver = self.certified.subscribe();
        let _ = receiver
            .wait_for(|certified| certified.is_some_and(|certified| certified >= sequence_number))
            .await;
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
            witness.serialized().clone(),
            &inner.tree,
        );
        self.record(author.value(), &observation);
        if observation == Observation::Verified {
            self.on_certified(inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use consensus_config::{PqKeyPair, local_committee_and_keys_with_pq_keys};
    use prometheus::Registry;
    use roaring::RoaringBitmap;
    use shared_crypto::signed_info::SignedInfos;
    use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
    use sui_types::base_types::ExecutionDigests;
    use sui_types::checkpoint_pq_certificate::checkpoint_leaf;
    use sui_types::committee::Committee;
    use sui_types::crypto::{AggregateAuthoritySignature, AuthorityStrongQuorumSignInfo};
    use sui_types::digests::{TransactionDigest, TransactionEffectsDigest};
    use sui_types::gas::GasCostSummary;
    use sui_types::message_envelope::Message as _;
    use sui_types::messages_checkpoint::{
        CertifiedCheckpointSummary, CheckpointContents, CheckpointSummary, EndOfEpochData,
        VerifiedCheckpoint,
    };

    use super::*;

    const FIRST: CheckpointSequenceNumber = 11;

    /// Checkpoints `FIRST..FIRST + count` of epoch 1. With `last`, the last one ends the epoch.
    fn summaries(count: u64, last: bool) -> Vec<CheckpointSummary> {
        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
        let mut previous = None;
        (FIRST..FIRST + count)
            .map(|sequence_number| {
                let contents =
                    CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::new(
                        TransactionDigest::random(),
                        TransactionEffectsDigest::ZERO,
                    )]);
                let end_of_epoch_data =
                    (last && sequence_number == FIRST + count - 1).then(|| EndOfEpochData {
                        next_epoch_committee: vec![],
                        next_epoch_protocol_version: ProtocolVersion::MAX,
                        epoch_commitments: vec![],
                    });
                let summary = CheckpointSummary::new(
                    &protocol_config,
                    1,
                    sequence_number,
                    0,
                    &contents,
                    previous,
                    GasCostSummary::default(),
                    end_of_epoch_data,
                    0,
                    vec![],
                    vec![],
                );
                previous = Some(summary.digest());
                summary
            })
            .collect()
    }

    fn stored_leaf(
        summary: &CheckpointSummary,
        next_epoch_pq_committee: Option<&PqCommittee>,
    ) -> StoredCheckpointLeaf {
        StoredCheckpointLeaf {
            leaf: checkpoint_leaf(summary, next_epoch_pq_committee),
            last_of_epoch: summary.end_of_epoch_data.is_some(),
        }
    }

    /// A witness of `author` that signs the tree of `summaries`.
    fn witness(
        keys: &[PqKeyPair],
        author: u32,
        summaries: &[CheckpointSummary],
        next_epoch_pq_committee: Option<&PqCommittee>,
    ) -> Arc<BlockWitness> {
        let leaves = summaries
            .iter()
            .map(|summary| stored_leaf(summary, next_epoch_pq_committee).leaf)
            .collect::<Vec<_>>();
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

    /// `summary` as a certified checkpoint. The tests do not check BLS signatures.
    fn certified(summary: &CheckpointSummary) -> VerifiedCheckpoint {
        VerifiedCheckpoint::new_unchecked(CertifiedCheckpointSummary::new_from_data_and_sig(
            summary.clone(),
            AuthorityStrongQuorumSignInfo {
                epoch: summary.epoch,
                signature: AggregateAuthoritySignature::default(),
                signers_map: RoaringBitmap::new(),
            },
        ))
    }

    /// A checkpoint store that holds `summaries` as certified checkpoints of epoch 1, after the
    /// last checkpoint of epoch 0 at `FIRST - 1`.
    fn store_with(summaries: &[CheckpointSummary]) -> Arc<CheckpointStore> {
        let store = CheckpointStore::new_for_tests();
        store
            .tables
            .epoch_last_checkpoint_map
            .insert(&0, &(FIRST - 1))
            .unwrap();
        for summary in summaries {
            store
                .insert_certified_checkpoint(&certified(summary))
                .unwrap();
        }
        store
    }

    struct Setup {
        committee: ConsensusCommittee,
        keys: Vec<PqKeyPair>,
        metrics: Arc<EpochMetrics>,
    }

    fn setup() -> Setup {
        let (committee, keypairs) =
            local_committee_and_keys_with_pq_keys(1, vec![1; 4], &[true; 4]);
        let keys = keypairs
            .into_iter()
            .map(|(_, _, pq)| pq.unwrap())
            .collect::<Vec<_>>();
        Setup {
            committee,
            keys,
            metrics: EpochMetrics::new(&Registry::new()),
        }
    }

    impl Setup {
        fn witnesses(&self) -> Arc<CheckpointWitnesses> {
            Arc::new(CheckpointWitnesses::new(
                &self.committee,
                FIRST,
                self.metrics.clone(),
            ))
        }

        fn verify(&self, certificate: &PqCheckpointCertificate, summaries: &[CheckpointSummary]) {
            let summary = &summaries[(certificate.sequence_number() - FIRST) as usize];
            certificate
                .verify(summary, &self.sui_committee(), &self.pq_committee())
                .unwrap();
        }

        fn name(&self, index: AuthorityIndex) -> AuthorityName {
            let authority = self.committee.authority(index);
            AuthorityName::from_bytes(authority.authority_name.to_bytes()).unwrap()
        }

        fn sui_committee(&self) -> Committee {
            Committee::new_for_testing_with_normalized_voting_power(
                1,
                self.committee
                    .authorities()
                    .map(|(index, authority)| (self.name(index), authority.stake))
                    .collect(),
            )
        }

        fn pq_committee(&self) -> PqCommittee {
            PqCommittee::new(
                1,
                self.committee
                    .authorities()
                    .map(|(index, authority)| (self.name(index), authority.pq_key.clone().unwrap()))
                    .collect(),
            )
        }
    }

    #[tokio::test]
    async fn trees_of_a_quorum_certify_the_checkpoints_that_they_cover() {
        let setup = setup();
        let keys = &setup.keys;
        let metrics = &setup.metrics;
        let witnesses = setup.witnesses();
        assert!(witnesses.signed_infos().is_empty());

        let all = summaries(6, false);
        let append = |summary: &CheckpointSummary| {
            witnesses.append(summary.sequence_number, &stored_leaf(summary, None), None)
        };
        for summary in &all[..4] {
            append(summary);
        }
        // Checkpoints that the tree holds, and checkpoints after a gap, are ignored.
        append(&all[1]);
        append(&all[5]);
        assert_eq!(metrics.pq_checkpoint_tree_size.get(), 4);

        witnesses.on_witness(authority(0), &witness(keys, 0, &all[..4], None));
        witnesses.on_witness(authority(1), &witness(keys, 1, &all[..4], None));
        assert_eq!(witnesses.certified_checkpoint(), None);
        witnesses.on_witness(authority(2), &witness(keys, 2, &all[..3], None));
        assert_eq!(witnesses.certified_checkpoint(), Some(FIRST + 2));

        // Authority 2 signs more checkpoints than the local tree has. The entry is checked once
        // the local tree reaches its size.
        witnesses.on_witness(authority(2), &witness(keys, 2, &all[..6], None));
        append(&all[4]);
        assert_eq!(witnesses.certified_checkpoint(), Some(FIRST + 2));
        append(&all[5]);
        assert_eq!(witnesses.certified_checkpoint(), Some(FIRST + 3));
        assert_eq!(metrics.pq_certified_checkpoint.get(), (FIRST + 3) as i64);

        // Authority 3 signs a tree of other checkpoints.
        let mut forked = all[..2].to_vec();
        forked.extend(summaries(3, false).into_iter().skip(2));
        witnesses.on_witness(authority(3), &witness(keys, 3, &forked, None));
        let hostname = &setup.committee.authority(authority(3)).hostname;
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

        // A certificate of any certified checkpoint has a path in each tree. A request after the
        // certified checkpoint gets the certificate of the certified checkpoint.
        let certificate = witnesses.certificate(FIRST + 1).unwrap();
        assert_eq!(certificate.sequence_number(), FIRST + 1);
        setup.verify(&certificate, &all);
        let certificate = witnesses.certificate(FIRST + 5).unwrap();
        assert_eq!(certificate.sequence_number(), FIRST + 3);
        setup.verify(&certificate, &all);
        assert!(witnesses.certificate(FIRST - 1).is_none());
    }

    /// The store keeps one certificate for the epoch: the certificate of its last checkpoint.
    /// With the checkpoint summaries it certifies every checkpoint of the epoch after the epoch
    /// ends, with one path. A restart rebuilds the tree from the leaves.
    #[tokio::test]
    async fn one_certificate_certifies_every_checkpoint_of_a_past_epoch() {
        let setup = setup();
        let keys = &setup.keys;
        let all = summaries(20, true);
        let last = all.last().unwrap();
        let next_committee = PqCommittee::new(2, setup.pq_committee().keys().clone());
        let store = store_with(&all);

        // The builder writes each leaf in the batch of its checkpoint, and then appends it.
        let write_leaf = |summary: &CheckpointSummary| {
            let leaf = stored_leaf(summary, Some(&next_committee));
            store
                .tables
                .pq_checkpoint_leaves
                .insert(&summary.sequence_number, &leaf)
                .unwrap();
            leaf
        };
        let witnesses = setup.witnesses();
        witnesses.start(store.clone());
        let half = 10;
        for summary in &all[..half] {
            let leaf = write_leaf(summary);
            witnesses.append(summary.sequence_number, &leaf, None);
        }
        for author in 0..3 {
            witnesses.on_witness(
                authority(author),
                &witness(keys, author, &all[..half], None),
            );
        }
        let certified_through = FIRST + half as u64 - 1;
        assert_eq!(witnesses.certified_checkpoint(), Some(certified_through));
        let certificate = store
            .get_pq_checkpoint_certificate(FIRST + 4)
            .unwrap()
            .unwrap();
        assert_eq!(certificate.sequence_number(), FIRST + 4);
        setup.verify(&certificate, &all);
        let certificate = store
            .get_pq_checkpoint_certificate(last.sequence_number)
            .unwrap()
            .unwrap();
        assert_eq!(certificate.sequence_number(), certified_through);
        assert!(store.get_pq_epoch_certificate(1).unwrap().is_none());

        // A restart: the tree comes back from the stored leaves, and the builder builds the rest
        // of the epoch after it.
        store.insert_pq_committee(&next_committee).unwrap();
        let witnesses = setup.witnesses();
        witnesses.start(store.clone());
        assert!(witnesses.holds(certified_through));
        assert!(!witnesses.holds(certified_through + 1));
        for summary in &all[half..] {
            let leaf = write_leaf(summary);
            let next = leaf.last_of_epoch.then(|| next_committee.clone());
            witnesses.append(summary.sequence_number, &leaf, next);
        }
        let signed = |author| witness(keys, author, &all, Some(&next_committee));
        witnesses.on_witness(authority(0), &signed(0));
        witnesses.on_witness(authority(1), &signed(1));
        assert!(store.get_pq_epoch_certificate(1).unwrap().is_none());
        witnesses.on_witness(authority(3), &signed(3));
        witnesses.wait_for_certificate(last.sequence_number).await;
        let kept = store.get_pq_epoch_certificate(1).unwrap().unwrap();
        assert_eq!(kept.sequence_number(), last.sequence_number);
        assert_eq!(kept.next_epoch_pq_committee(), Some(&next_committee));
        setup.verify(&kept, &all);

        // The next epoch starts and deletes the leaves of this epoch. The store builds the
        // certificates of the past epoch from the one that it keeps, with a path in a tree of the
        // checkpoint summaries.
        let (next_epoch_committee, _) =
            local_committee_and_keys_with_pq_keys(2, vec![1; 4], &[true; 4]);
        let next_epoch = Arc::new(CheckpointWitnesses::new(
            &next_epoch_committee,
            last.sequence_number + 1,
            setup.metrics.clone(),
        ));
        next_epoch.start(store.clone());
        assert_eq!(store.tables.pq_checkpoint_leaves.safe_iter().count(), 0);
        for summary in &all {
            let certificate = store
                .get_pq_checkpoint_certificate(summary.sequence_number)
                .unwrap()
                .unwrap();
            assert_eq!(certificate.sequence_number(), summary.sequence_number);
            assert_eq!(certificate.proofs().len(), 1);
            setup.verify(&certificate, &all);
        }
    }

    /// State sync writes leaves while the tree of a new epoch starts. Each leaf reaches the tree,
    /// either from the store or from state sync after the rebuild.
    #[tokio::test]
    async fn the_tree_keeps_leaves_that_state_sync_writes_while_it_starts() {
        const STORED: usize = 10_000;
        const SYNCED: usize = 10_000;
        let setup = setup();
        let all = summaries((STORED + SYNCED) as u64, false);
        let store = CheckpointStore::new_for_tests();
        for summary in &all[..STORED] {
            store
                .tables
                .pq_checkpoint_leaves
                .insert(&summary.sequence_number, &stored_leaf(summary, None))
                .unwrap();
        }
        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let writer = {
            let store = store.clone();
            let written = written.clone();
            let synced = all[STORED..].to_vec();
            std::thread::spawn(move || {
                for summary in &synced {
                    store
                        .insert_synced_pq_checkpoint_leaf(&certified(summary), None)
                        .unwrap();
                    written.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            })
        };
        while written.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            std::thread::yield_now();
        }
        let witnesses = setup.witnesses();
        witnesses.start(store.clone());
        writer.join().unwrap();
        assert!(witnesses.holds(all.last().unwrap().sequence_number));
    }

    /// A node that syncs checkpoints keeps the witnesses of the certificates that it verifies,
    /// and builds certificates of earlier checkpoints from them.
    #[tokio::test]
    async fn a_node_that_syncs_builds_certificates_from_verified_ones() {
        let setup = setup();
        let keys = &setup.keys;
        let all = summaries(8, false);
        let validator = setup.witnesses();
        for summary in &all {
            validator.append(summary.sequence_number, &stored_leaf(summary, None), None);
        }
        for author in 0..3 {
            validator.on_witness(authority(author), &witness(keys, author, &all, None));
        }
        let newest = validator.certificate(FIRST + 7).unwrap();

        let store = store_with(&all);
        let fullnode = setup.witnesses();
        fullnode.start(store.clone());
        let synced = certified(&all[7]);
        store
            .keep_pq_checkpoint_certificate(&synced, &newest)
            .unwrap();
        assert!(
            store
                .get_pq_checkpoint_certificate(FIRST + 2)
                .unwrap()
                .is_none()
        );
        for summary in &all {
            store
                .insert_synced_pq_checkpoint_leaf(&certified(summary), None)
                .unwrap();
        }
        assert_eq!(fullnode.certified_checkpoint(), Some(FIRST + 7));
        let certificate = store
            .get_pq_checkpoint_certificate(FIRST + 2)
            .unwrap()
            .unwrap();
        assert_eq!(certificate.sequence_number(), FIRST + 2);
        setup.verify(&certificate, &all);
    }
}
