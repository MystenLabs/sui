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
use crate::error::{SuiError, SuiErrorKind, SuiResult};
use crate::sui_serde::{Readable, SuiBitmap};
use fastcrypto::encoding::Base64;
use fastcrypto::hash::Blake2b256;
use fastcrypto::merkle::{MerkleProof as FastcryptoMerkleProof, Node};
use fastcrypto_pq::mldsa44::{MLDSA44PublicKey, MLDSA44Signature};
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

/// This is a committee and the ML-DSA-44 keys of its members. It is separate from `Committee` because
/// the serialized form of `Committee` is persisted.
pub struct PqCommittee {
    committee: Arc<Committee>,
    /// The keys are in order of committee index. A member without a key can never sign, but its stake
    /// still counts toward the total, so the quorum threshold does not change.
    keys: Vec<Option<MLDSA44PublicKey>>,
}

impl PqCommittee {
    /// Members may have no key, so that one validator cannot block certificates by not registering a
    /// key. The keys must be the keys for the epoch of the committee, each member must have proved
    /// that it holds its key, and no two members may have the same key. The signed root does not name
    /// the authority, so a signature under a shared key would count for both members.
    pub fn new(
        committee: Arc<Committee>,
        mut keys: BTreeMap<AuthorityName, MLDSA44PublicKey>,
    ) -> Self {
        let keys = committee.names().map(|name| keys.remove(name)).collect();
        Self { committee, keys }
    }

    pub fn committee(&self) -> &Committee {
        &self.committee
    }

    fn check_epoch_and_scheme(&self, epoch: EpochId, scheme: u8) -> SuiResult {
        fp_ensure!(
            epoch == self.committee.epoch(),
            SuiErrorKind::WrongEpoch {
                expected_epoch: self.committee.epoch(),
                actual_epoch: epoch,
            }
            .into()
        );
        fp_ensure!(
            scheme == VALIDATOR_MLDSA44_FLAG,
            invalid_signature(format!(
                "expected signature scheme {VALIDATOR_MLDSA44_FLAG:#04x}, got {scheme:#04x}"
            ))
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

    fn key(&self, index: u32) -> SuiResult<&MLDSA44PublicKey> {
        self.keys[index as usize]
            .as_ref()
            .ok_or_else(|| invalid_signature("the authority has no ML-DSA-44 key"))
    }

    /// Also checks that every signer is a member of the committee with stake.
    fn check_quorum(&self, signers_map: &RoaringBitmap) -> SuiResult {
        let mut stake = 0;
        for index in signers_map {
            stake += self.stake(index)?;
        }
        fp_ensure!(
            stake >= self.committee.quorum_threshold(),
            SuiErrorKind::CertificateRequiresQuorum.into()
        );
        Ok(())
    }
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
        committee.check_epoch_and_scheme(self.epoch, self.scheme)?;
        committee.stake(self.authority_index)?;
        let authority = committee.name(self.authority_index);
        let signer_error = |error| with_signer(error, self.epoch, authority);
        let key = committee.key(self.authority_index).map_err(signer_error)?;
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

/// This holds the signatures of a quorum of authorities.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct PqQuorumSignInfo {
    pub epoch: EpochId,
    /// This is the scheme flag of the signature. It is in the flag space of `SignatureScheme`.
    /// The flag of ML-DSA-44 is `VALIDATOR_MLDSA44_FLAG`, which is not an account scheme.
    pub scheme: u8,
    #[serde_as(as = "SuiBitmap")]
    pub signers_map: RoaringBitmap,
    /// There is one proof for each signer, in order of committee index.
    pub merkle_proofs: Vec<MerkleProof>,
    /// There is one signature for each signer, in order of committee index.
    #[serde_as(as = "Vec<Readable<Base64, Bytes>>")]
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
        let mut signatures = BTreeMap::new();
        for info in sign_infos {
            committee.check_epoch_and_scheme(info.epoch, info.scheme)?;
            let index = info.authority_index;
            committee.stake(index)?;
            let signer_error = |error| with_signer(error, info.epoch, committee.name(index));
            committee.key(index).map_err(signer_error)?;
            check_length(&info.signature, MLDSA44Signature::LENGTH).map_err(signer_error)?;
            signatures.insert(index, (info.merkle_proof, info.signature));
        }
        let signers_map: RoaringBitmap = signatures.keys().copied().collect();
        committee.check_quorum(&signers_map)?;
        let (merkle_proofs, signatures) = signatures.into_values().unzip();
        Ok(Self {
            epoch: committee.committee().epoch(),
            scheme: VALIDATOR_MLDSA44_FLAG,
            signers_map,
            merkle_proofs,
            signatures,
        })
    }

    pub fn verify_secure<T: BcsSignable>(&self, data: &T, committee: &PqCommittee) -> SuiResult {
        committee.check_epoch_and_scheme(self.epoch, self.scheme)?;
        let signers = self.signers_map.len();
        fp_ensure!(
            self.merkle_proofs.len() as u64 == signers && self.signatures.len() as u64 == signers,
            invalid_signature(format!(
                "expected {signers} Merkle proofs and signatures, got {} and {}",
                self.merkle_proofs.len(),
                self.signatures.len()
            ))
        );
        committee.check_quorum(&self.signers_map)?;

        // These checks are cheap, so they run before the message is hashed.
        let signer_keys = self
            .signers_map
            .iter()
            .zip_debug_eq(&self.merkle_proofs)
            .zip_debug_eq(&self.signatures)
            .map(|((index, proof), signature)| {
                let authority = committee.name(index);
                check_length(signature, MLDSA44Signature::LENGTH)
                    .and_then(|()| proof.check_length())
                    .and_then(|()| committee.key(index))
                    .map(|key| (authority, key))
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
            .field("scheme", &self.scheme)
            .field("signers_map", &self.signers_map)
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
