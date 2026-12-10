// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The Merkle tree of the checkpoints of an epoch, which post-quantum block witnesses sign, and the
//! post-quantum certificates of checkpoints that the witnesses form.
//!
//! Leaf `i` is the [`checkpoint_leaf`] of checkpoint `first + i`, where `first` is the first
//! checkpoint that the checkpoint builder builds in the epoch. The builder appends each checkpoint
//! before it sends the BLS signature of the checkpoint to consensus. A block that carries the BLS
//! signature of a checkpoint therefore also carries a witness whose tree covers the checkpoint.
//!
//! [`CheckpointWitnesses`] gives consensus the tree that the witness of each own block signs, and
//! checks the trees in the witnesses of other validators against the local tree. Verified trees of
//! validators with a quorum of stake certify the checkpoints that they cover. For each certified
//! checkpoint that [`stores_pq_certificate`] selects, it stores a [`PqCheckpointCertificate`] in
//! the checkpoint store, and state sync serves it.
//!
//! The checkpoint store keeps the leaves of the tree, written in the batch of each locally
//! computed checkpoint. A restart rebuilds the tree from them, and does not read checkpoints. The
//! leaf of the last checkpoint of the epoch binds the next epoch's committee, which the store
//! keeps in the same batch.
//!
//! [`checkpoint_leaf`]: sui_types::checkpoint_pq_certificate::checkpoint_leaf
//! [`stores_pq_certificate`]: sui_types::checkpoint_pq_certificate::stores_pq_certificate

use std::sync::{Arc, OnceLock};

use consensus_config::{AuthorityIndex, Committee as ConsensusCommittee};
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
    PQ_CHECKPOINT_CERTIFICATE_INTERVAL, PqCertificateEntry, PqCheckpointCertificate, PqCommittee,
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

/// The smallest checkpoint at or after `sequence_number` whose certificate is stored because of
/// [`PQ_CHECKPOINT_CERTIFICATE_INTERVAL`].
fn next_interval_point(sequence_number: CheckpointSequenceNumber) -> CheckpointSequenceNumber {
    let interval = PQ_CHECKPOINT_CERTIFICATE_INTERVAL;
    sequence_number + (interval - 1 - sequence_number % interval)
}

pub struct CheckpointWitnesses {
    epoch: EpochId,
    first: CheckpointSequenceNumber,
    /// The Sui name of each consensus authority, by authority index.
    names: Vec<AuthorityName>,
    hostnames: Vec<String>,
    metrics: Arc<EpochMetrics>,
    /// Set by [`Self::start`]. Certificates are stored only after it.
    store: OnceLock<Arc<CheckpointStore>>,
    /// The highest checkpoint that verified trees of a quorum cover, once the certificates up to
    /// it are stored.
    certified: watch::Sender<Option<CheckpointSequenceNumber>>,
    inner: Mutex<Inner>,
}

struct Inner {
    tree: MerkleAccumulator,
    tracker: TreeTracker<Arc<BlockWitness>>,
    /// The last checkpoint of the epoch and the next epoch's committee, once the tree holds it.
    end_of_epoch: Option<(CheckpointSequenceNumber, Option<PqCommittee>)>,
    /// Every checkpoint up to this one that needs a stored certificate has one.
    stored_through: CheckpointSequenceNumber,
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
        metrics.pq_stored_checkpoint_certificate.set(0);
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
                stored_through: first.saturating_sub(1),
            }),
        }
    }

    /// Rebuilds the tree from the leaves in `store`, deletes the leaves of earlier epochs, and
    /// stores certificates from now on. Call it once, before the checkpoint builder builds
    /// checkpoints of the epoch.
    pub fn start(&self, store: Arc<CheckpointStore>) {
        let tables = &store.tables;
        // Range deletes are not available on every storage backend, so the keys are deleted one by
        // one. This runs once per epoch.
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
        let stored_certificate = tables
            .pq_checkpoint_certificates
            .reversed_safe_iter_with_bounds(Some(self.first), None)
            .expect("Reading the post-quantum certificates should not fail")
            .next()
            .transpose()
            .expect("Reading the post-quantum certificates should not fail");
        if let Some((sequence_number, _)) = stored_certificate {
            let mut inner = self.inner.lock();
            inner.stored_through = inner.stored_through.max(sequence_number);
        }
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
            self.append(sequence_number, &leaf, next);
            leaves += 1;
        }
        info!(
            "Rebuilt the post-quantum checkpoint tree of epoch {} from {leaves} stored leaves",
            self.epoch
        );
        if self.store.set(store).is_err() {
            error!("The post-quantum checkpoint tree was started twice");
            return;
        }
        let mut inner = self.inner.lock();
        self.store_certificates(&mut inner);
    }

    /// Appends the leaf of a checkpoint that the builder built. `next_epoch_pq_committee` is the
    /// committee that the leaf of the last checkpoint of the epoch binds. A checkpoint that the
    /// tree holds already, for example one that the builder built again after a restart, is
    /// ignored.
    pub fn append(
        &self,
        sequence_number: CheckpointSequenceNumber,
        leaf: &StoredCheckpointLeaf,
        next_epoch_pq_committee: Option<PqCommittee>,
    ) {
        let mut guard = self.inner.lock();
        let inner = &mut *guard;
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
        self.store_certificates(inner);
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

    /// Stores the certificates of the checkpoints that became certified, and publishes the
    /// certified checkpoint.
    fn store_certificates(&self, inner: &mut Inner) {
        let Some(certified) = self.certified_checkpoint_of(inner) else {
            return;
        };
        self.metrics.pq_certified_checkpoint.set(certified as i64);
        let Some(store) = self.store.get() else {
            return;
        };
        if certified <= inner.stored_through {
            return;
        }
        let mut next = inner.stored_through + 1;
        loop {
            let point = match &inner.end_of_epoch {
                Some((last, _)) if *last >= next => next_interval_point(next).min(*last),
                _ => next_interval_point(next),
            };
            if point > certified {
                break;
            }
            let certificate = self
                .certificate(inner, point)
                .expect("Verified trees of a quorum cover every certified checkpoint");
            if let Err(e) = store.insert_pq_checkpoint_certificate(&certificate) {
                error!("Cannot store the post-quantum certificate of checkpoint {point}: {e}");
                return;
            }
            self.metrics
                .pq_stored_checkpoint_certificate
                .set(point as i64);
            next = point + 1;
        }
        inner.stored_through = certified;
        self.certified.send_replace(Some(certified));
    }

    /// The certificate of `sequence_number`, from the verified trees that cover it. None if those
    /// trees do not hold a quorum of stake.
    fn certificate(
        &self,
        inner: &Inner,
        sequence_number: CheckpointSequenceNumber,
    ) -> Option<PqCheckpointCertificate> {
        let index = sequence_number.checked_sub(self.first)?;
        if index >= inner.tracker.certified_size() {
            return None;
        }
        let entries = inner
            .tracker
            .witnesses_covering(index + 1)
            .into_iter()
            .map(|(signer, tree, witness)| PqCertificateEntry {
                authority: self.names[signer],
                witness: witness.serialized().to_vec(),
                proof: inner
                    .tree
                    .proof_at(index, tree.num_leaves())
                    .expect("A verified tree is not larger than the local tree"),
            })
            .collect();
        let next_epoch_pq_committee = match &inner.end_of_epoch {
            Some((last, committee)) if *last == sequence_number => committee.clone(),
            _ => None,
        };
        Some(PqCheckpointCertificate::new(
            sequence_number,
            entries,
            next_epoch_pq_committee,
        ))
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

    /// Waits until a quorum certifies `sequence_number` and its certificate is stored.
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
            witness.clone(),
            &inner.tree,
        );
        self.record(author.value(), &observation);
        if observation == Observation::Verified {
            self.store_certificates(inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use consensus_config::{PqKeyPair, local_committee_and_keys_with_pq_keys};
    use prometheus::Registry;
    use shared_crypto::signed_info::SignedInfos;
    use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
    use sui_types::base_types::ExecutionDigests;
    use sui_types::checkpoint_pq_certificate::checkpoint_leaf;
    use sui_types::committee::Committee;
    use sui_types::digests::{TransactionDigest, TransactionEffectsDigest};
    use sui_types::gas::GasCostSummary;
    use sui_types::message_envelope::Message as _;
    use sui_types::messages_checkpoint::{CheckpointContents, CheckpointSummary, EndOfEpochData};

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
        fn witnesses(&self) -> CheckpointWitnesses {
            CheckpointWitnesses::new(&self.committee, FIRST, self.metrics.clone())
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
    }

    /// Certificates are stored once a quorum covers the checkpoints that need them, and they
    /// verify. After a restart the tree comes from the stored leaves, and the certificate of the
    /// last checkpoint carries the next epoch's committee.
    #[tokio::test]
    async fn certificates_are_stored_and_survive_a_restart() {
        let setup = setup();
        let keys = &setup.keys;
        let store = CheckpointStore::new_for_tests();
        let interval = PQ_CHECKPOINT_CERTIFICATE_INTERVAL;
        let first_point = next_interval_point(FIRST);
        let second_point = first_point + interval;
        let count = second_point - FIRST + 1 + 5;
        let all = summaries(count, true);
        let last = all.last().unwrap();
        let next_committee = PqCommittee::new(2, setup.pq_committee().keys().clone());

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
        let midpoint = (second_point - FIRST + 1) as usize;
        for summary in &all[..midpoint] {
            let leaf = write_leaf(summary);
            witnesses.append(summary.sequence_number, &leaf, None);
        }
        for author in 0..3 {
            witnesses.on_witness(
                authority(author),
                &witness(keys, author, &all[..midpoint], None),
            );
        }
        assert_eq!(witnesses.certified_checkpoint(), Some(second_point));
        for point in [first_point, second_point] {
            let certificate = store.get_pq_checkpoint_certificate(point).unwrap().unwrap();
            let summary = &all[(point - FIRST) as usize];
            certificate
                .verify(summary, &setup.sui_committee(), &setup.pq_committee())
                .unwrap();
        }
        assert!(
            store
                .get_pq_checkpoint_certificate(second_point - 1)
                .unwrap()
                .is_none()
        );

        // A restart: the tree comes back from the stored leaves, and the builder builds the rest
        // of the epoch after it.
        store.insert_pq_committee(&next_committee).unwrap();
        let witnesses = setup.witnesses();
        witnesses.start(store.clone());
        assert!(witnesses.holds(second_point));
        assert!(!witnesses.holds(second_point + 1));
        for summary in &all[midpoint..] {
            let leaf = write_leaf(summary);
            let next = leaf.last_of_epoch.then(|| next_committee.clone());
            witnesses.append(summary.sequence_number, &leaf, next);
        }
        let signed = |author| witness(keys, author, &all, Some(&next_committee));
        witnesses.on_witness(authority(0), &signed(0));
        witnesses.on_witness(authority(1), &signed(1));
        assert!(
            store
                .get_pq_checkpoint_certificate(last.sequence_number)
                .unwrap()
                .is_none()
        );
        witnesses.on_witness(authority(3), &signed(3));
        witnesses.wait_for_certificate(last.sequence_number).await;
        let certificate = store
            .get_pq_checkpoint_certificate(last.sequence_number)
            .unwrap()
            .unwrap();
        assert_eq!(certificate.next_epoch_pq_committee(), Some(&next_committee));
        certificate
            .verify(last, &setup.sui_committee(), &setup.pq_committee())
            .unwrap();

        // A tree rebuilt from the leaves holds the same last leaf.
        let rebuilt = setup.witnesses();
        rebuilt.start(store.clone());
        assert_eq!(rebuilt.signed_tree(), witnesses.signed_tree());

        // The tree of the next epoch deletes the leaves of this epoch.
        let next_epoch = CheckpointWitnesses::new(
            &setup.committee,
            last.sequence_number + 1,
            setup.metrics.clone(),
        );
        next_epoch.start(store.clone());
        assert_eq!(store.tables.pq_checkpoint_leaves.safe_iter().count(), 0);
    }
}
