// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum validator signatures over [`SignedInfos`].
//!
//! A validator signs a `SignedInfos` with its post-quantum key. One signature covers the
//! validator's consensus blocks and the checkpoints that it built, each as one hash or as a
//! Merkle tree.
//!
//! - [`PqSignedInfos`] is the message and the signature.
//! - [`PqSignedProof`] shows that the signature covers one hash of one class.
//! - [`PqQuorumProof`] holds such a proof from validators with a quorum of stake. For the
//!   checkpoint class it is a post-quantum checkpoint certificate.

use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};

use fastcrypto::encoding::Base64;
use fastcrypto::error::FastCryptoError;
use fastcrypto::traits::{Authenticator, Signer, ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa65::MLDSA65Signature;
use mysten_common::ZipDebugEqIteratorExt;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use serde_with::{Bytes, serde_as};
use shared_crypto::signed_info::{InclusionProof, SignedClass, SignedHash, SignedInfos};

use crate::base_types::{AuthorityName, ConciseableName};
use crate::committee::{Committee, EpochId, StakeUnit};
use crate::crypto::SignatureScheme;
use crate::digests::CheckpointDigest;
use crate::error::{SuiError, SuiErrorKind, SuiResult};
use crate::message_envelope::Message;
use crate::messages_checkpoint::CheckpointSummary;
use crate::sui_serde::{Readable, SuiBitmap};
use crate::sui_system_state::validator_pq_pubkey::ValidatorPqPublicKey;

#[cfg(test)]
#[path = "unit_tests/pq_signed_info_tests.rs"]
mod pq_signed_info_tests;

/// The post-quantum public keys of the members of a committee. A validator has one post-quantum
/// key, and that key signs both its consensus blocks and its checkpoints. A member without a key
/// cannot sign, and its stake still counts toward the total.
pub type PqCommitteeKeys = BTreeMap<AuthorityName, ValidatorPqPublicKey>;

impl From<CheckpointDigest> for SignedHash {
    /// The hash of a checkpoint in [`SignedClass::Checkpoint`].
    fn from(digest: CheckpointDigest) -> Self {
        SignedHash::new(digest.into_inner())
    }
}

/// A post-quantum signature of a validator. Its byte encoding is
/// `SignatureScheme::flag() || signature bytes`, like the encoding of [`ValidatorPqPublicKey`],
/// so that validators can move to another scheme one at a time.
#[serde_as]
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ValidatorPqSignature(#[serde_as(as = "Readable<Base64, Bytes>")] Vec<u8>);

impl ValidatorPqSignature {
    pub fn from_mldsa65(signature: &MLDSA65Signature) -> Self {
        let mut bytes = Vec::with_capacity(1 + MLDSA65Signature::LENGTH);
        bytes.push(SignatureScheme::MLDSA65.flag());
        bytes.extend_from_slice(signature.as_ref());
        Self(bytes)
    }

    /// Does not check the bytes. `verify` rejects bytes that are not a signature.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn scheme_flag(&self) -> Option<u8> {
        self.0.first().copied()
    }

    /// Verifies the signature of `key` over `message`. The scheme of the signature must be the
    /// scheme of the key.
    pub fn verify(
        &self,
        key: &ValidatorPqPublicKey,
        message: &[u8],
    ) -> Result<(), FastCryptoError> {
        let (flag, signature) = self.0.split_first().ok_or(FastCryptoError::InvalidInput)?;
        if *flag != key.scheme().flag() {
            return Err(FastCryptoError::InvalidInput);
        }
        match key {
            ValidatorPqPublicKey::MLDSA65(key) => {
                key.verify(message, &MLDSA65Signature::from_bytes(signature)?)
            }
        }
    }
}

// A signature is about 3.3 KB, so `Debug` omits its bytes.
impl Debug for ValidatorPqSignature {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatorPqSignature")
            .field("scheme", &self.scheme_flag())
            .field("len", &self.0.len())
            .finish()
    }
}

/// A [`SignedInfos`] and the post-quantum signature of one validator over it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqSignedInfos {
    infos: SignedInfos,
    signature: ValidatorPqSignature,
}

impl PqSignedInfos {
    pub fn new_mldsa65(infos: SignedInfos, signer: &dyn Signer<MLDSA65Signature>) -> Self {
        let signature = ValidatorPqSignature::from_mldsa65(&infos.sign(signer));
        Self { infos, signature }
    }

    pub fn from_parts(infos: SignedInfos, signature: ValidatorPqSignature) -> Self {
        Self { infos, signature }
    }

    pub fn infos(&self) -> &SignedInfos {
        &self.infos
    }

    pub fn signature(&self) -> &ValidatorPqSignature {
        &self.signature
    }

    pub fn epoch(&self) -> EpochId {
        self.infos.epoch()
    }

    pub fn verify(&self, key: &ValidatorPqPublicKey) -> SuiResult {
        self.signature
            .verify(key, &self.infos.signing_bytes())
            .map_err(invalid_signature)
    }

    /// Adds the proof that the signature covers one hash.
    pub fn with_proof(self, inclusion: impl Into<InclusionProof>) -> PqSignedProof {
        PqSignedProof {
            signed: self,
            inclusion: inclusion.into(),
        }
    }
}

/// Shows that one validator signed one hash of one class. The verifier names the class and the
/// hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqSignedProof {
    signed: PqSignedInfos,
    inclusion: InclusionProof,
}

impl PqSignedProof {
    pub fn signed(&self) -> &PqSignedInfos {
        &self.signed
    }

    pub fn inclusion(&self) -> &InclusionProof {
        &self.inclusion
    }

    pub fn epoch(&self) -> EpochId {
        self.signed.epoch()
    }

    pub fn verify(
        &self,
        key: &ValidatorPqPublicKey,
        class: SignedClass,
        hash: &SignedHash,
    ) -> SuiResult {
        // The inclusion check hashes at most 64 nodes, so it runs before the signature check.
        self.signed
            .infos
            .verify_inclusion(class, hash, &self.inclusion)
            .map_err(invalid_signature)?;
        self.signed.verify(key)
    }
}

/// Shows that validators with a quorum of stake signed one hash of one class.
///
/// Each signer has its own [`SignedInfos`], because each validator signs its own blocks and its
/// own trees. A signer adds its signature, about 85 bytes of `SignedInfos`, and 32 bytes for each
/// level of its tree.
#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqQuorumProof {
    epoch: EpochId,
    #[serde_as(as = "SuiBitmap")]
    signers_map: RoaringBitmap,
    /// One proof for each signer, in order of committee index.
    proofs: Vec<PqSignedProof>,
}

impl PqQuorumProof {
    /// Collects the proofs of a quorum. This does not verify the proofs, so the caller verifies
    /// each one first. If an authority appears more than once, its last proof is kept.
    pub fn new(
        committee: &Committee,
        proofs: impl IntoIterator<Item = (AuthorityName, PqSignedProof)>,
    ) -> SuiResult<Self> {
        let mut by_index = BTreeMap::new();
        for (authority, proof) in proofs {
            check_epoch(committee, proof.epoch())?;
            let index = committee.authority_index(&authority).ok_or_else(|| {
                SuiError::from(SuiErrorKind::UnknownSigner {
                    signer: Some(authority.concise().to_string()),
                    index: None,
                    committee: Box::new(committee.clone()),
                })
            })?;
            by_index.insert(index, proof);
        }
        let signers_map: RoaringBitmap = by_index.keys().copied().collect();
        check_quorum(committee, &signers_map)?;
        Ok(Self {
            epoch: committee.epoch(),
            signers_map,
            proofs: by_index.into_values().collect(),
        })
    }

    pub fn epoch(&self) -> EpochId {
        self.epoch
    }

    pub fn signers_map(&self) -> &RoaringBitmap {
        &self.signers_map
    }

    pub fn proofs(&self) -> &[PqSignedProof] {
        &self.proofs
    }

    /// The signers and their proofs, in order of committee index. A signer that is not a member
    /// of `committee` is skipped.
    pub fn signers<'a>(
        &'a self,
        committee: &'a Committee,
    ) -> impl Iterator<Item = (&'a AuthorityName, &'a PqSignedProof)> {
        // A decoded value can hold fewer proofs than signers, so this does not zip the two.
        self.signers_map
            .iter()
            .enumerate()
            .filter_map(|(position, index)| {
                Some((
                    committee.authority_by_index(index)?,
                    self.proofs.get(position)?,
                ))
            })
    }

    /// Verifies that members of `committee` with a quorum of stake signed `hash` for `class`.
    pub fn verify(
        &self,
        committee: &Committee,
        keys: &PqCommitteeKeys,
        class: SignedClass,
        hash: &SignedHash,
    ) -> SuiResult {
        check_epoch(committee, self.epoch)?;
        fp_ensure!(
            self.proofs.len() as u64 == self.signers_map.len(),
            invalid_signature(format!(
                "expected {} proofs, got {}",
                self.signers_map.len(),
                self.proofs.len()
            ))
        );
        check_quorum(committee, &self.signers_map)?;
        for (index, proof) in self.signers_map.iter().zip_debug_eq(&self.proofs) {
            // `check_quorum` found every signer in the committee.
            let authority = &committee.voting_rights[index as usize].0;
            let signer_error = |error: SuiError| {
                invalid_signature(format!(
                    "{error} epoch: {} author: {}",
                    self.epoch,
                    authority.concise()
                ))
            };
            check_epoch(committee, proof.epoch()).map_err(signer_error)?;
            let key = keys.get(authority).ok_or_else(|| {
                signer_error(invalid_signature("the authority has no post-quantum key"))
            })?;
            proof.verify(key, class, hash).map_err(signer_error)?;
        }
        Ok(())
    }

    /// Verifies this as the post-quantum certificate of the checkpoint with `summary`.
    pub fn verify_checkpoint(
        &self,
        summary: &CheckpointSummary,
        committee: &Committee,
        keys: &PqCommitteeKeys,
    ) -> SuiResult {
        fp_ensure!(
            summary.epoch == self.epoch,
            SuiErrorKind::WrongEpoch {
                expected_epoch: summary.epoch,
                actual_epoch: self.epoch,
            }
            .into()
        );
        self.verify(
            committee,
            keys,
            SignedClass::Checkpoint,
            &summary.digest().into(),
        )
    }
}

fn check_epoch(committee: &Committee, epoch: EpochId) -> SuiResult {
    fp_ensure!(
        epoch == committee.epoch(),
        SuiErrorKind::WrongEpoch {
            expected_epoch: committee.epoch(),
            actual_epoch: epoch,
        }
        .into()
    );
    Ok(())
}

/// Also checks that every signer is a member of the committee.
fn check_quorum(committee: &Committee, signers_map: &RoaringBitmap) -> SuiResult {
    let mut stake: StakeUnit = 0;
    for index in signers_map {
        stake += committee.stake_by_index(index).ok_or_else(|| {
            SuiError::from(SuiErrorKind::UnknownSigner {
                signer: None,
                index: Some(index),
                committee: Box::new(committee.clone()),
            })
        })?;
    }
    fp_ensure!(
        stake >= committee.quorum_threshold(),
        SuiErrorKind::CertificateRequiresQuorum.into()
    );
    Ok(())
}

fn invalid_signature(error: impl ToString) -> SuiError {
    SuiErrorKind::InvalidSignature {
        error: error.to_string(),
    }
    .into()
}
