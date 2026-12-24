// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! This module defines ML-DSA-44 authority signatures.
//!
//! The scheme is a byte and not a BCS enum, so that a reader which does not verify signatures
//! can decode a message that was signed with a scheme it does not know.
//!
//! An ML-DSA-44 signer signs the root of a `fastcrypto::merkle::MerkleTree` as an `IntentMessage`
//! with scope `BlockMerkleRoot`, followed by the epoch. No other message uses that scope. Each
//! signature carries the proof that the digest of the message is a leaf of that tree, so one
//! signature covers many messages. A leaf is the `default_hash` of a `BcsSignable` value. That hash
//! starts with the name of the type, so the leaves of different types cannot collide.

use crate::base_types::{AuthorityName, ConciseableName};
use crate::committee::{Committee, EpochId, StakeUnit};
use crate::crypto::{
    Authenticator, BcsSignable, Signable, Signer, ToFromBytes, VALIDATOR_MLDSA44_FLAG,
    VerifyingKey, default_hash,
};
use crate::digests::CheckpointDigest;
use crate::error::{SuiError, SuiErrorKind, SuiResult};
use crate::governance::MAX_VALIDATOR_COUNT;
use crate::sui_serde::{BoundedVec, Readable, SuiBitmap};
use fastcrypto::encoding::Base64;
use fastcrypto::hash::{Blake2b256, HashFunction};
use fastcrypto::merkle::{MerkleProof as FastcryptoMerkleProof, Node};
use fastcrypto_pq::mldsa44::{MLDSA44PublicKey, MLDSA44Signature};
use itertools::Itertools;
use mysten_common::ZipDebugEqIteratorExt;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use serde_with::{Bytes, serde_as};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};
use std::sync::Arc;

#[cfg(test)]
#[path = "unit_tests/pq_sign_info_tests.rs"]
mod pq_sign_info_tests;

/// This is a committee and the ML-DSA-44 keys of its members. Its serialized form is
/// `messages_checkpoint::PQCommittee`. It is separate from `Committee` because the serialized form
/// of `Committee` is persisted.
pub struct PqCommittee {
    committee: Arc<Committee>,
    /// The keys are in order of committee index. A member without a key can never sign, but its stake
    /// still counts toward the total, so the quorum threshold does not change.
    keys: Vec<Option<MLDSA44PublicKey>>,
    /// This is the rule that `subcommittee` draws with. Without it, every certificate needs the
    /// quorum threshold of stake.
    sampled_quorum: Option<SampledQuorum>,
    /// Every draw hashes this, so that the seats of future checkpoints are unknown until the keys of
    /// the committee are final. It is the digest of the checkpoint that committed to this committee.
    salt: CheckpointDigest,
}

impl PqCommittee {
    /// Members may have no key, so that one validator cannot block certificates by not registering a
    /// key. The keys must be the keys for the epoch of the committee, each member must have proved
    /// that it holds its key, and no two members may have the same key. The signed root does not name
    /// the authority, so a signature under a shared key would count for both members.
    pub fn new(
        committee: Arc<Committee>,
        keys: BTreeMap<AuthorityName, MLDSA44PublicKey>,
        sampled_quorum: SampledQuorum,
        salt: CheckpointDigest,
    ) -> SuiResult<Self> {
        sampled_quorum.check(committee.num_members())?;
        Ok(Self::new_unchecked(
            committee,
            keys,
            Some(sampled_quorum),
            salt,
        ))
    }

    /// This builds a committee whose certificates all need the quorum threshold of stake. The
    /// requirements on the keys are those of `new`.
    pub fn new_stake_only(
        committee: Arc<Committee>,
        keys: BTreeMap<AuthorityName, MLDSA44PublicKey>,
        salt: CheckpointDigest,
    ) -> Self {
        Self::new_unchecked(committee, keys, None, salt)
    }

    fn new_unchecked(
        committee: Arc<Committee>,
        mut keys: BTreeMap<AuthorityName, MLDSA44PublicKey>,
        sampled_quorum: Option<SampledQuorum>,
        salt: CheckpointDigest,
    ) -> Self {
        let keys = committee.names().map(|name| keys.remove(name)).collect();
        Self {
            committee,
            keys,
            sampled_quorum,
            salt,
        }
    }

    pub fn committee(&self) -> &Committee {
        &self.committee
    }

    pub fn sampled_quorum(&self) -> Option<SampledQuorum> {
        self.sampled_quorum
    }

    fn check_epoch(&self, epoch: EpochId) -> SuiResult {
        fp_ensure!(
            epoch == self.committee.epoch(),
            SuiErrorKind::WrongEpoch {
                expected_epoch: self.committee.epoch(),
                actual_epoch: epoch,
            }
            .into()
        );
        Ok(())
    }

    fn stake(&self, index: u32) -> SuiResult<StakeUnit> {
        match self.committee.stake_by_index(index) {
            Some(stake) if stake > 0 => Ok(stake),
            // A member with zero stake has a name, so the error can name it.
            _ => Err(SuiErrorKind::UnknownSigner {
                signer: self
                    .committee
                    .authority_by_index(index)
                    .map(|name| name.concise().to_string()),
                index: Some(index),
                committee: Box::new((*self.committee).clone()),
            }
            .into()),
        }
    }

    /// The caller must check the index with `stake` first.
    fn name(&self, index: u32) -> &AuthorityName {
        &self.committee.voting_rights[index as usize].0
    }

    /// Returns the key that verifies a signature of `scheme` by this member.
    fn key(&self, index: u32, scheme: u8) -> SuiResult<&MLDSA44PublicKey> {
        fp_ensure!(
            scheme == VALIDATOR_MLDSA44_FLAG,
            invalid_signature(format!(
                "expected signature scheme {VALIDATOR_MLDSA44_FLAG:#04x}, got {scheme:#04x}"
            ))
        );
        self.keys
            .get(index as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| invalid_signature("the authority has no ML-DSA-44 key"))
    }

    /// Also checks that every signer is a member of the committee with stake. Under a sampled quorum,
    /// signers below the quorum threshold of stake must also all hold seats.
    fn check_quorum(&self, signers_map: &RoaringBitmap, quorum: Quorum<'_>) -> SuiResult {
        match quorum {
            Quorum::Stake => {
                let mut stake = 0;
                for index in signers_map {
                    // A deserialized committee skips the check that stakes sum to 10000.
                    stake = StakeUnit::saturating_add(stake, self.stake(index)?);
                }
                fp_ensure!(
                    stake >= self.committee.quorum_threshold(),
                    SuiErrorKind::CertificateRequiresQuorum.into()
                );
            }
            Quorum::Sampled(subcommittee) => {
                self.check_subcommittee(subcommittee)?;
                let mut stake = 0;
                for index in signers_map {
                    // A deserialized committee skips the check that stakes sum to 10000.
                    stake = StakeUnit::saturating_add(stake, self.stake(index)?);
                }
                // When the subcommittee cannot reach its threshold, signers fall back to the
                // quorum threshold of stake, which is the stronger rule.
                if stake >= self.committee.quorum_threshold() {
                    return Ok(());
                }
                let Some(threshold) = subcommittee.threshold else {
                    return Err(SuiErrorKind::CertificateRequiresQuorum.into());
                };
                let mut seats = 0u64;
                for index in signers_map {
                    seats += u64::from(subcommittee.seats_by_index(self, index)?);
                }
                fp_ensure!(
                    seats >= u64::from(threshold),
                    SuiErrorKind::CertificateRequiresQuorum.into()
                );
            }
        }
        Ok(())
    }

    /// A mismatch is an error of the caller and not of the signers, so it is not reported as
    /// `WrongEpoch`.
    pub(crate) fn check_subcommittee(&self, subcommittee: &Subcommittee) -> SuiResult {
        fp_ensure!(
            subcommittee.epoch == self.committee.epoch(),
            SuiErrorKind::InvalidCommittee(format!(
                "the subcommittee is for epoch {}, but the committee is for epoch {}",
                subcommittee.epoch,
                self.committee.epoch()
            ))
            .into()
        );
        fp_ensure!(
            subcommittee.salt == self.salt,
            SuiErrorKind::InvalidCommittee(format!(
                "the subcommittee is drawn with salt {}, but the committee has salt {}",
                subcommittee.salt, self.salt
            ))
            .into()
        );
        let size = self.sampled_quorum.map(|quorum| quorum.size).unwrap_or(0);
        fp_ensure!(
            subcommittee.threshold == self.sampled_quorum.map(|quorum| quorum.threshold)
                && subcommittee
                    .seats
                    .values()
                    .map(|&seats| u64::from(seats))
                    .sum::<u64>()
                    == u64::from(size),
            SuiErrorKind::InvalidCommittee(format!(
                "the subcommittee has threshold {:?}, but the committee has sampled quorum {:?}",
                subcommittee.threshold, self.sampled_quorum
            ))
            .into()
        );
        Ok(())
    }

    /// Draws the seats of `sampled_quorum` from the members in proportion to stake, with
    /// replacement, so one member can hold several seats. A member without an ML-DSA-44 key can be
    /// drawn, and its seats can never sign. The draw depends only on the committee's stakes, the
    /// number of seats, the salt and `seed`. Checkpoints use their sequence number as the seed. A
    /// committee without a sampled quorum draws no seats, and its subcommittee accepts only the
    /// quorum threshold of stake.
    pub fn subcommittee(&self, seed: u64) -> SuiResult<Subcommittee> {
        let Some(quorum) = self.sampled_quorum else {
            return Ok(Subcommittee {
                epoch: self.committee.epoch(),
                salt: self.salt,
                seed,
                seats: BTreeMap::new(),
                threshold: None,
            });
        };
        // A deserialized committee skips the check that stakes sum to 10000.
        let cumulative: Vec<StakeUnit> = self
            .committee
            .stakes()
            .scan(Some(0u64), |sum, stake| {
                *sum = sum.and_then(|sum| sum.checked_add(stake));
                Some(*sum)
            })
            .collect::<Option<_>>()
            .ok_or_else(|| {
                SuiError::from(SuiErrorKind::InvalidCommittee(
                    "the committee's stake overflows".to_string(),
                ))
            })?;
        let total = cumulative.last().copied().unwrap_or(0);
        fp_ensure!(
            total > 0,
            SuiErrorKind::InvalidCommittee("the committee has no stake".to_string()).into()
        );
        let mut seats = BTreeMap::new();
        for draw in 0..quorum.size {
            let mut hasher = Blake2b256::default();
            hasher.update(SUBCOMMITTEE_DOMAIN);
            hasher.update(self.salt.inner());
            hasher.update(seed.to_le_bytes());
            hasher.update(draw.to_le_bytes());
            let digest = hasher.finalize().digest;
            // The modulo bias is at most total / 2^64. It is negligible for a committee whose stakes
            // sum to 10000.
            let point = u64::from_le_bytes(digest[..8].try_into().unwrap()) % total;
            *seats.entry(seat_owner(&cumulative, point)).or_insert(0) += 1;
        }
        Ok(Subcommittee {
            epoch: self.committee.epoch(),
            salt: self.salt,
            seed,
            seats,
            threshold: Some(quorum.threshold),
        })
    }
}

/// Returns the index of the member whose stake range holds `point`. Member `i` holds the points
/// from `cumulative[i - 1]` up to but not including `cumulative[i]`. A member with zero stake has an
/// empty range, so it is never drawn.
fn seat_owner(cumulative: &[StakeUnit], point: u64) -> u32 {
    cumulative.partition_point(|&sum| sum <= point) as u32
}

/// This is the domain separator for the hash that draws subcommittee seats.
const SUBCOMMITTEE_DOMAIN: &[u8] = b"sui-pq-subcommittee";

/// This is a probabilistic quorum rule. For each message, `PqCommittee::subcommittee` draws `size`
/// seats from the committee by stake, and a certificate needs the signatures of members that hold
/// `threshold` of those seats, or the quorum threshold of stake. Below the quorum threshold of
/// stake, every signer must hold a seat. The last checkpoint of an epoch commits to the rule
/// of the next epoch in `PQCommittee`.
///
/// A minority of stake holds `threshold` seats for some messages, so one certificate gives only a
/// probabilistic guarantee. The salt makes the draws unknown until the committee's keys are final,
/// so a minority cannot choose its place in the committee order to gain seats. A reader of
/// checkpoints must verify them in order through the hash chain, and must check that each sequence
/// number is one more than the previous one, so that only the sequence numbers of real checkpoints
/// are seeds. A checkpoint commits to every checkpoint before it, so a reader
/// that needs finality waits until the distinct signers of the certificates from a checkpoint onward
/// hold the quorum threshold of stake. A forged chain has only byzantine signers, so it never
/// reaches that threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SampledQuorum {
    pub size: u32,
    pub threshold: u32,
}

impl SampledQuorum {
    /// The size is at most the number of members. Seats are drawn with replacement, so a larger
    /// size would be valid, but the rule exists to make certificates small.
    pub(crate) fn check(&self, num_members: usize) -> SuiResult {
        fp_ensure!(
            0 < self.threshold && self.threshold <= self.size && self.size as usize <= num_members,
            SuiErrorKind::InvalidCommittee(format!(
                "a sampled quorum needs 0 < threshold <= size <= {num_members}, got threshold {} \
                 and size {}",
                self.threshold, self.size
            ))
            .into()
        );
        Ok(())
    }
}

/// This holds the seats that `PqCommittee::subcommittee` drew for one message. It records the epoch
/// of the committee but not its members, so it must only be used with the committee that drew it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subcommittee {
    epoch: EpochId,
    seed: u64,
    /// This maps committee index to the number of seats. Every count is at least 1, and the counts
    /// sum to the size of the `SampledQuorum`.
    seats: BTreeMap<u32, u32>,
    /// This is `None` for a committee without a sampled quorum.
    threshold: Option<u32>,
    salt: CheckpointDigest,
}

impl Subcommittee {
    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn threshold(&self) -> Option<u32> {
        self.threshold
    }

    /// Returns the committee index and seat count of each member that holds a seat, in order of
    /// committee index.
    pub fn seats(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.seats.iter().map(|(index, seats)| (*index, *seats))
    }

    fn seats_by_index(&self, committee: &PqCommittee, index: u32) -> SuiResult<u32> {
        self.seats.get(&index).copied().ok_or_else(|| {
            let authority = committee
                .committee
                .authority_by_index(index)
                .map(|name| name.concise().to_string())
                .unwrap_or_else(|| format!("#{index}"));
            invalid_signature(format!(
                "the authority is not in the subcommittee epoch: {} author: {authority}",
                self.epoch
            ))
        })
    }
}

/// This selects the rule that a certificate must meet.
#[derive(Clone, Copy)]
enum Quorum<'a> {
    /// The signers hold the quorum threshold of stake.
    Stake,
    /// The signers hold the quorum threshold of stake, or they all hold seats and together hold the
    /// threshold of the subcommittee's seats.
    Sampled(&'a Subcommittee),
}

/// Proofs longer than this are rejected. A tree of this depth holds far more leaves than a signer
/// will ever sign at once. fastcrypto cannot check a leaf index against a proof of 32 or more nodes
/// on a 32-bit target, so a higher limit would make validity depend on the verifier's platform.
pub const MAX_MERKLE_PROOF_LENGTH: usize = 31;

/// This proves that a leaf is at `leaf_index` in a `fastcrypto::merkle::MerkleTree` that the
/// signer built with `build_from_serialized` over the 32-byte leaves, so that fastcrypto hashes each
/// leaf without a BCS length prefix. The path holds the sibling hashes from the leaf to the root. A hash of all zeros
/// stands for an empty subtree. An empty proof is the proof for a tree with one leaf, whose root is
/// the fastcrypto leaf hash of the leaf and not the leaf itself.
#[serde_as]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerkleProof {
    pub leaf_index: u64,
    #[serde_as(as = "Vec<Readable<Base64, _>>")]
    pub path: Vec<[u8; 32]>,
}

impl MerkleProof {
    fn check_length(&self) -> SuiResult {
        fp_ensure!(
            self.path.len() <= MAX_MERKLE_PROOF_LENGTH,
            invalid_signature(format!(
                "Merkle proof has {} nodes, more than {MAX_MERKLE_PROOF_LENGTH}",
                self.path.len()
            ))
        );
        Ok(())
    }

    /// The signer built the tree, so the trusted-tree check is sufficient. The proof itself is not
    /// trusted, because whoever serves a certificate can change it. A forged proof still has to
    /// produce the root that the signer signed.
    fn root(&self, leaf: &[u8; 32]) -> SuiResult<[u8; 32]> {
        self.check_length()?;
        let path: Vec<Node> = self.path.iter().copied().map(Node::from).collect();
        usize::try_from(self.leaf_index)
            .ok()
            .and_then(|index| {
                FastcryptoMerkleProof::<Blake2b256>::new(&path)
                    .compute_root_for_trusted_tree(leaf, index)
            })
            .map(|root| root.bytes())
            .ok_or_else(|| {
                invalid_signature(format!(
                    "leaf index {} does not fit a Merkle proof of {} nodes",
                    self.leaf_index,
                    self.path.len()
                ))
            })
    }
}

#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct PqSignInfo {
    pub epoch: EpochId,
    pub authority_index: u32,
    /// This is the scheme flag of the signature. It is in the flag space of `SignatureScheme`.
    /// The flag of ML-DSA-44 is `VALIDATOR_MLDSA44_FLAG`, which is not an account scheme.
    pub scheme: u8,
    pub merkle_proof: MerkleProof,
    #[serde_as(as = "Readable<Base64, Bytes>")]
    pub signature: Vec<u8>,
}

impl PqSignInfo {
    /// The intent of the signed message says only that it is a root. So every leaf of a tree that
    /// the key signs must be the digest of a value that the validator endorses, and an attacker
    /// must not be able to choose one. The caller must therefore build `merkle_proof` from a tree
    /// whose leaves it has computed, and never sign with a proof that another party supplied.
    pub fn new_mldsa44<T: BcsSignable>(
        epoch: EpochId,
        value: &T,
        merkle_proof: MerkleProof,
        authority_index: u32,
        secret: &dyn Signer<MLDSA44Signature>,
    ) -> SuiResult<Self> {
        let root = merkle_proof.root(&default_hash(value))?;
        Ok(Self {
            epoch,
            authority_index,
            scheme: VALIDATOR_MLDSA44_FLAG,
            merkle_proof,
            signature: secret.sign(&root_message(&root, epoch)).as_ref().to_vec(),
        })
    }

    pub fn verify_secure<T: BcsSignable>(&self, data: &T, committee: &PqCommittee) -> SuiResult {
        committee.check_epoch(self.epoch)?;
        committee.stake(self.authority_index)?;
        let authority = committee.name(self.authority_index);
        let signer_error = |error| with_signer(error, self.epoch, authority);
        let key = committee
            .key(self.authority_index, self.scheme)
            .map_err(signer_error)?;
        // These checks are cheap, so they run before the message is hashed.
        check_length(&self.signature, MLDSA44Signature::LENGTH).map_err(signer_error)?;
        self.merkle_proof.check_length().map_err(signer_error)?;
        let root = self
            .merkle_proof
            .root(&default_hash(data))
            .map_err(signer_error)?;
        verify_mldsa44(key, &root, &self.signature, self.epoch, authority)
    }
}

/// A certificate with more entries than this in a list does not decode, so that a small encoded
/// certificate cannot decode into a large value before it is verified.
const MAX_SIGNERS: usize = MAX_VALIDATOR_COUNT as usize;

/// This holds the signatures of a quorum of authorities.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct PqQuorumSignInfo {
    pub epoch: EpochId,
    #[serde_as(as = "SuiBitmap")]
    pub signers_map: RoaringBitmap,
    /// There is one scheme flag for each signer, in order of committee index, so that validators can
    /// move to another scheme one at a time. See `PqSignInfo::scheme`.
    #[serde_as(as = "BoundedVec<MAX_SIGNERS>")]
    pub schemes: Vec<u8>,
    /// There is one proof for each signer, in order of committee index.
    #[serde_as(as = "BoundedVec<MAX_SIGNERS>")]
    pub merkle_proofs: Vec<MerkleProof>,
    /// There is one signature for each signer, in order of committee index.
    #[serde_as(as = "BoundedVec<MAX_SIGNERS, Readable<Base64, Bytes>>")]
    pub signatures: Vec<Vec<u8>>,
}

// See the comment on the same assertion for `AuthorityStrongQuorumSignInfo`.
static_assertions::assert_not_impl_any!(PqQuorumSignInfo: std::hash::Hash, Eq, PartialEq);

impl PqQuorumSignInfo {
    /// This does not verify the signatures, so the caller must verify each one first. One invalid
    /// signature makes the certificate invalid. A signature of the wrong length or a signer without a
    /// key makes this fail. If an authority appears more than once, its last signature is kept. Each
    /// signature adds 2420 bytes, so callers should pass only enough signatures to reach the
    /// threshold.
    pub fn new_from_sign_infos(
        sign_infos: Vec<PqSignInfo>,
        committee: &PqCommittee,
    ) -> SuiResult<Self> {
        Self::new(sign_infos, committee, Quorum::Stake)
    }

    /// This is `new_from_sign_infos` for a sampled quorum. The signers must hold the quorum
    /// threshold of stake, or they must all hold seats in `subcommittee` and together hold its
    /// threshold of seats. The caller must draw `subcommittee` with the seed of the signed message,
    /// because this cannot check the seed. For checkpoints, use
    /// `PqCertifiedCheckpointSummary::new_sampled`, which also checks the seed and the rule for the
    /// last checkpoint of an epoch.
    pub(crate) fn new_from_sign_infos_sampled(
        sign_infos: Vec<PqSignInfo>,
        committee: &PqCommittee,
        subcommittee: &Subcommittee,
    ) -> SuiResult<Self> {
        Self::new(sign_infos, committee, Quorum::Sampled(subcommittee))
    }

    fn new(
        sign_infos: Vec<PqSignInfo>,
        committee: &PqCommittee,
        quorum: Quorum<'_>,
    ) -> SuiResult<Self> {
        let mut signatures = BTreeMap::new();
        for info in sign_infos {
            committee.check_epoch(info.epoch)?;
            let index = info.authority_index;
            committee.stake(index)?;
            let signer_error = |error| with_signer(error, info.epoch, committee.name(index));
            committee.key(index, info.scheme).map_err(signer_error)?;
            check_length(&info.signature, MLDSA44Signature::LENGTH).map_err(signer_error)?;
            signatures.insert(index, (info.scheme, info.merkle_proof, info.signature));
        }
        let signers_map: RoaringBitmap = signatures.keys().copied().collect();
        committee.check_quorum(&signers_map, quorum)?;
        let (schemes, merkle_proofs, signatures) = signatures.into_values().multiunzip();
        Ok(Self {
            epoch: committee.committee().epoch(),
            signers_map,
            schemes,
            merkle_proofs,
            signatures,
        })
    }

    pub fn verify_secure<T: BcsSignable>(&self, data: &T, committee: &PqCommittee) -> SuiResult {
        self.verify(data, committee, Quorum::Stake)
    }

    /// This is `verify_secure` for a sampled quorum. The signers must hold the quorum threshold of
    /// stake, or they must all hold seats in `subcommittee` and together hold its threshold of
    /// seats. The caller must draw `subcommittee` with the seed of the signed message, because this
    /// cannot check the seed. For checkpoints, use
    /// `PqCertifiedCheckpointSummary::verify_authority_signatures_sampled`, which also checks the
    /// seed and the rule for the last checkpoint of an epoch.
    pub(crate) fn verify_secure_sampled<T: BcsSignable>(
        &self,
        data: &T,
        committee: &PqCommittee,
        subcommittee: &Subcommittee,
    ) -> SuiResult {
        self.verify(data, committee, Quorum::Sampled(subcommittee))
    }

    fn verify<T: BcsSignable>(
        &self,
        data: &T,
        committee: &PqCommittee,
        quorum: Quorum<'_>,
    ) -> SuiResult {
        committee.check_epoch(self.epoch)?;
        let signers = self.signers_map.len();
        fp_ensure!(
            self.schemes.len() as u64 == signers
                && self.merkle_proofs.len() as u64 == signers
                && self.signatures.len() as u64 == signers,
            invalid_signature(format!(
                "expected {signers} schemes, Merkle proofs and signatures, got {}, {} and {}",
                self.schemes.len(),
                self.merkle_proofs.len(),
                self.signatures.len()
            ))
        );
        committee.check_quorum(&self.signers_map, quorum)?;

        // These checks are cheap, so they run before the message is hashed.
        let signer_keys = self
            .signers_map
            .iter()
            .zip_debug_eq(&self.schemes)
            .zip_debug_eq(&self.merkle_proofs)
            .zip_debug_eq(&self.signatures)
            .map(|(((index, scheme), proof), signature)| {
                let authority = committee.name(index);
                committee
                    .key(index, *scheme)
                    .and_then(|key| {
                        check_length(signature, MLDSA44Signature::LENGTH)?;
                        proof.check_length()?;
                        Ok((authority, key))
                    })
                    .map_err(|error| with_signer(error, self.epoch, authority))
            })
            .collect::<SuiResult<Vec<_>>>()?;

        let digest = default_hash(data);
        for (((authority, key), signature), proof) in signer_keys
            .into_iter()
            .zip_debug_eq(&self.signatures)
            .zip_debug_eq(&self.merkle_proofs)
        {
            let root = proof
                .root(&digest)
                .map_err(|error| with_signer(error, self.epoch, authority))?;
            verify_mldsa44(key, &root, signature, self.epoch, authority)?;
        }
        Ok(())
    }
}

// The Debug impls omit the signature bytes, which total hundreds of kilobytes in a certificate. They
// keep the Merkle proofs, which are at most about 1 KB each.

impl Debug for PqSignInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqSignInfo")
            .field("epoch", &self.epoch)
            .field("authority_index", &self.authority_index)
            .field("scheme", &self.scheme)
            .field("merkle_proof", &self.merkle_proof)
            .finish_non_exhaustive()
    }
}

impl Debug for PqQuorumSignInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqQuorumSignInfo")
            .field("epoch", &self.epoch)
            .field("signers", &self.signers_map.iter().collect::<Vec<_>>())
            .field("schemes", &self.schemes)
            .field("merkle_proofs", &self.merkle_proofs)
            .finish_non_exhaustive()
    }
}

fn root_intent() -> Intent {
    Intent::sui_app(IntentScope::BlockMerkleRoot)
}

/// This is the message that an ML-DSA-44 key signs. It includes the epoch as BLS12381 signatures do,
/// because the leaves of a root need not contain the epoch.
fn root_message(root: &[u8; 32], epoch: EpochId) -> Vec<u8> {
    let mut bytes = bcs::to_bytes(&IntentMessage::new(root_intent(), root))
        .expect("Message serialization should not fail");
    epoch.write(&mut bytes);
    bytes
}

fn verify_mldsa44(
    key: &MLDSA44PublicKey,
    root: &[u8; 32],
    signature: &[u8],
    epoch: EpochId,
    authority: &AuthorityName,
) -> SuiResult {
    MLDSA44Signature::from_bytes(signature)
        .and_then(|signature| key.verify(&root_message(root, epoch), &signature))
        .map_err(|error| {
            invalid_signature(format!(
                "{error} epoch: {epoch} author: {}",
                authority.concise()
            ))
        })
}

fn check_length(signature: &[u8], expected: usize) -> SuiResult {
    fp_ensure!(
        signature.len() == expected,
        invalid_signature(format!(
            "expected {expected} signature bytes, got {}",
            signature.len()
        ))
    );
    Ok(())
}

fn with_signer(error: SuiError, epoch: EpochId, authority: &AuthorityName) -> SuiError {
    invalid_signature(format!(
        "{} epoch: {epoch} author: {}",
        error_text(&error),
        authority.concise()
    ))
}

/// This drops the prefix of `InvalidSignature`, so that a wrapped error does not repeat it.
fn error_text(error: &SuiError) -> String {
    match error.as_inner() {
        SuiErrorKind::InvalidSignature { error } => error.clone(),
        other => other.to_string(),
    }
}

fn invalid_signature(error: impl ToString) -> SuiError {
    SuiErrorKind::InvalidSignature {
        error: error.to_string(),
    }
    .into()
}
