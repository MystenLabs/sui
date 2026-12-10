// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum certificates of checkpoints.
//!
//! Each validator signs a Merkle tree of the checkpoints that it built in the epoch, in the witness
//! of each consensus block that it proposes ([`SignedClass::Checkpoint`]). Leaf `i` is the
//! [`checkpoint_leaf`] of checkpoint `first + i`, where `first` follows the last checkpoint of the
//! previous epoch. Honest validators build the same checkpoints, so their trees are equal at every
//! size.
//!
//! A [`PqCheckpointCertificate`] of a checkpoint holds the witnesses of validators with a quorum of
//! stake whose trees hold the checkpoint's leaf, and the path of the leaf in each tree. A reader
//! that holds the post-quantum keys of the epoch's committee ([`PqCommittee`]) verifies it without
//! BLS or Ed25519.
//!
//! The tree covers one epoch. A node keeps the newest witness of each validator, and builds the
//! certificate of any checkpoint of the epoch from those witnesses and the paths in its own tree.
//! The witnesses that cover the last checkpoint of an epoch sign the whole tree of the epoch, so
//! the certificate of that checkpoint is the one certificate that a node keeps for a past epoch.
//!
//! The leaf of the last checkpoint of an epoch also binds the post-quantum committee of the next
//! epoch, and the certificate of that checkpoint carries the committee. A reader that trusts the
//! keys of one epoch therefore learns the keys of the next epoch from a certificate.

use std::collections::{BTreeMap, BTreeSet};

use consensus_config::{MAX_PQ_WITNESS_BYTES, PqPublicKey, PqWitness};
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use serde::{Deserialize, Serialize};
use shared_crypto::signed_info::{MerkleTreeProof, SignedClass, SignedHash, SignedInfoError};

use crate::base_types::AuthorityName;
use crate::committee::{Committee, CommitteeTrait, EpochId, StakeUnit};
use crate::crypto::DefaultHash;
use crate::message_envelope::Message;
use crate::messages_checkpoint::{CheckpointSequenceNumber, CheckpointSummary};

#[cfg(test)]
#[path = "unit_tests/checkpoint_pq_certificate_tests.rs"]
mod checkpoint_pq_certificate_tests;

/// Whether nodes accept a checkpoint of an epoch with post-quantum keys only when a post-quantum
/// certificate covers it. The BLS certificate is still verified. When it is false, nodes store and
/// serve post-quantum certificates, and the BLS certificate alone authenticates checkpoints.
pub const REQUIRE_PQ_CHECKPOINT_CERTIFICATES: bool = true;

/// The post-quantum keys of the committee of one epoch. Members without a key never count toward
/// a quorum.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqCommittee {
    epoch: EpochId,
    keys: BTreeMap<AuthorityName, PqPublicKey>,
}

impl PqCommittee {
    pub fn new(epoch: EpochId, keys: BTreeMap<AuthorityName, PqPublicKey>) -> Self {
        Self { epoch, keys }
    }

    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    pub fn key(&self, authority: &AuthorityName) -> Option<&PqPublicKey> {
        self.keys.get(authority)
    }

    pub fn keys(&self) -> &BTreeMap<AuthorityName, PqPublicKey> {
        &self.keys
    }
}

/// The leaf of `summary` in the checkpoint tree. It is the checkpoint digest, except for the last
/// checkpoint of an epoch: its leaf is the hash of the digest and of `next_epoch_pq_committee`,
/// the post-quantum committee of the next epoch, or None if the next epoch has no post-quantum
/// keys. `next_epoch_pq_committee` is ignored for other checkpoints.
pub fn checkpoint_leaf(
    summary: &CheckpointSummary,
    next_epoch_pq_committee: Option<&PqCommittee>,
) -> SignedHash {
    let digest = summary.digest().into_inner();
    if summary.end_of_epoch_data.is_none() {
        return SignedHash::new(digest);
    }
    let mut hasher = DefaultHash::default();
    hasher.update(digest);
    bcs::serialize_into(&mut hasher, &next_epoch_pq_committee)
        .expect("Committee serialization should not fail");
    SignedHash::new(hasher.finalize().digest)
}

/// The witness of one validator in a [`PqCheckpointCertificate`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqCertificateEntry {
    pub authority: AuthorityName,
    /// The encoded [`PqWitness`], as it travels next to a consensus block.
    pub witness: Vec<u8>,
}

/// The witnesses of validators with a quorum of stake whose checkpoint trees hold one checkpoint.
/// See the module documentation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqCheckpointCertificate {
    sequence_number: CheckpointSequenceNumber,
    entries: Vec<PqCertificateEntry>,
    /// The path of the checkpoint's leaf in the checkpoint tree of each size that a witness
    /// signs. Honest validators sign equal trees at equal sizes, so witnesses of one size share a
    /// path. After the epoch ends, every witness of the certificate of its last checkpoint signs
    /// the whole tree, and the certificate has one path.
    proofs: BTreeMap<u64, MerkleTreeProof>,
    /// The post-quantum committee of the next epoch, which the leaf of the last checkpoint of an
    /// epoch binds. None for other checkpoints, and when the next epoch has no post-quantum keys.
    next_epoch_pq_committee: Option<PqCommittee>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PqCertificateError {
    #[error("the certificate is of checkpoint {certificate}, not of checkpoint {checkpoint}")]
    WrongCheckpoint {
        certificate: CheckpointSequenceNumber,
        checkpoint: CheckpointSequenceNumber,
    },
    #[error("the committee is of epoch {committee}, and the checkpoint of epoch {checkpoint}")]
    WrongCommittee {
        committee: EpochId,
        checkpoint: EpochId,
    },
    #[error("the certificate carries a next epoch committee that the checkpoint does not bind")]
    UnexpectedNextCommittee,
    #[error("the certificate has more entries than the committee has members")]
    TooManyEntries,
    #[error("{0} is not a committee member, or it signs twice")]
    UnknownOrRepeatedSigner(AuthorityName),
    #[error("{0} has no post-quantum key")]
    NoKey(AuthorityName),
    #[error("the witness of {0} is too large or malformed")]
    MalformedWitness(AuthorityName),
    #[error("the witness of {0} is of epoch {1}")]
    WrongWitnessEpoch(AuthorityName, EpochId),
    #[error("the witness of {0} has an invalid signature: {1}")]
    InvalidSignature(AuthorityName, FastCryptoError),
    #[error("the witness of {0} signs no checkpoint tree that holds the leaf: {1:?}")]
    NotCovered(AuthorityName, Option<SignedInfoError>),
    #[error("the certificate has a path for a tree size that no witness signs")]
    UnusedProof,
    #[error("the signers hold {stake} stake, below the quorum of {quorum}")]
    BelowQuorum { stake: StakeUnit, quorum: StakeUnit },
}

impl PqCheckpointCertificate {
    pub fn new(
        sequence_number: CheckpointSequenceNumber,
        entries: Vec<PqCertificateEntry>,
        proofs: BTreeMap<u64, MerkleTreeProof>,
        next_epoch_pq_committee: Option<PqCommittee>,
    ) -> Self {
        Self {
            sequence_number,
            entries,
            proofs,
            next_epoch_pq_committee,
        }
    }

    pub fn sequence_number(&self) -> CheckpointSequenceNumber {
        self.sequence_number
    }

    pub fn entries(&self) -> &[PqCertificateEntry] {
        &self.entries
    }

    /// The path of the checkpoint's leaf in each signed tree size.
    pub fn proofs(&self) -> &BTreeMap<u64, MerkleTreeProof> {
        &self.proofs
    }

    pub fn next_epoch_pq_committee(&self) -> Option<&PqCommittee> {
        self.next_epoch_pq_committee.as_ref()
    }

    /// Checks that the certificate certifies `summary`: members of `committee` with a quorum of
    /// stake signed, with their keys in `pq_committee`, checkpoint trees that hold the leaf of
    /// `summary`. For the last checkpoint of an epoch, the leaf also binds the next epoch's
    /// committee that the certificate carries.
    ///
    /// The path of each witness names the index of the leaf, and the check does not compare it with
    /// the checkpoint's sequence number. It does not need to: the leaf holds the checkpoint digest,
    /// and an honest validator puts only checkpoints that it built into its tree.
    pub fn verify(
        &self,
        summary: &CheckpointSummary,
        committee: &Committee,
        pq_committee: &PqCommittee,
    ) -> Result<(), PqCertificateError> {
        if self.sequence_number != summary.sequence_number {
            return Err(PqCertificateError::WrongCheckpoint {
                certificate: self.sequence_number,
                checkpoint: summary.sequence_number,
            });
        }
        for epoch in [committee.epoch(), pq_committee.epoch()] {
            if epoch != summary.epoch {
                return Err(PqCertificateError::WrongCommittee {
                    committee: epoch,
                    checkpoint: summary.epoch,
                });
            }
        }
        if let Some(next) = &self.next_epoch_pq_committee
            && (summary.end_of_epoch_data.is_none() || next.epoch() != summary.epoch + 1)
        {
            return Err(PqCertificateError::UnexpectedNextCommittee);
        }
        if self.entries.len() > committee.num_members() {
            return Err(PqCertificateError::TooManyEntries);
        }
        if self.proofs.len() > self.entries.len() {
            return Err(PqCertificateError::UnusedProof);
        }
        let leaf = checkpoint_leaf(summary, self.next_epoch_pq_committee.as_ref());
        let mut signers = BTreeSet::new();
        let mut used_sizes = BTreeSet::new();
        let mut stake: StakeUnit = 0;
        for entry in &self.entries {
            let authority = entry.authority;
            if !committee.authority_exists(&authority) || !signers.insert(authority) {
                return Err(PqCertificateError::UnknownOrRepeatedSigner(authority));
            }
            let key = pq_committee
                .key(&authority)
                .ok_or(PqCertificateError::NoKey(authority))?;
            if entry.witness.len() > MAX_PQ_WITNESS_BYTES {
                return Err(PqCertificateError::MalformedWitness(authority));
            }
            let witness: PqWitness = bcs::from_bytes(&entry.witness)
                .map_err(|_| PqCertificateError::MalformedWitness(authority))?;
            if witness.infos.epoch() != summary.epoch {
                return Err(PqCertificateError::WrongWitnessEpoch(
                    authority,
                    witness.infos.epoch(),
                ));
            }
            witness
                .verify(key)
                .map_err(|e| PqCertificateError::InvalidSignature(authority, e))?;
            let Some(tree) = witness.infos.tree(SignedClass::Checkpoint) else {
                return Err(PqCertificateError::NotCovered(authority, None));
            };
            let Some(proof) = self.proofs.get(&tree.num_leaves()) else {
                return Err(PqCertificateError::NotCovered(authority, None));
            };
            if proof.leaf_index() >= tree.num_leaves() {
                return Err(PqCertificateError::NotCovered(authority, None));
            }
            tree.verify_inclusion(&leaf, proof)
                .map_err(|e| PqCertificateError::NotCovered(authority, Some(e)))?;
            used_sizes.insert(tree.num_leaves());
            stake += committee.weight(&authority);
        }
        if used_sizes.len() != self.proofs.len() {
            return Err(PqCertificateError::UnusedProof);
        }
        let quorum = committee.quorum_threshold();
        if stake < quorum {
            return Err(PqCertificateError::BelowQuorum { stake, quorum });
        }
        Ok(())
    }
}

/// A post-quantum committee for `committee`, and the key pairs of its members.
#[cfg(any(test, feature = "testing"))]
pub fn pq_committee_for_testing(
    committee: &Committee,
    seed: u8,
) -> (
    PqCommittee,
    Vec<(AuthorityName, consensus_config::PqKeyPair)>,
) {
    use rand::SeedableRng as _;

    let mut rng = rand::rngs::StdRng::from_seed([seed; 32]);
    let keys: Vec<_> = committee
        .names()
        .map(|name| {
            let keypair = consensus_config::PqKeyPair::generate(
                consensus_config::PqScheme::MlDsa65,
                &mut rng,
            );
            (*name, keypair)
        })
        .collect();
    let pq_committee = PqCommittee::new(
        committee.epoch(),
        keys.iter()
            .map(|(name, keypair)| (*name, keypair.public()))
            .collect(),
    );
    (pq_committee, keys)
}

/// The certificate of the checkpoint whose leaf is `leaves[index]`. Each signer signs the tree of
/// all of `leaves` in a witness of `epoch`.
#[cfg(any(test, feature = "testing"))]
pub fn sign_pq_certificate_for_testing(
    epoch: EpochId,
    sequence_number: CheckpointSequenceNumber,
    leaves: &[SignedHash],
    index: u64,
    signers: &[(AuthorityName, &consensus_config::PqKeyPair)],
    next_epoch_pq_committee: Option<PqCommittee>,
) -> PqCheckpointCertificate {
    use shared_crypto::merkle_accumulator::MerkleAccumulator;
    use shared_crypto::signed_info::SignedInfos;

    let tree = MerkleAccumulator::from_leaves(leaves);
    let infos = SignedInfos::new(epoch).with(
        SignedClass::Checkpoint,
        tree.signed_tree().expect("leaves must not be empty"),
    );
    let entries = signers
        .iter()
        .map(|(authority, keypair)| PqCertificateEntry {
            authority: *authority,
            witness: bcs::to_bytes(&PqWitness::sign(infos.clone(), keypair)).unwrap(),
        })
        .collect();
    let proofs = BTreeMap::from([(
        tree.num_leaves(),
        tree.proof(index).expect("index must be a leaf"),
    )]);
    PqCheckpointCertificate::new(sequence_number, entries, proofs, next_epoch_pq_committee)
}
