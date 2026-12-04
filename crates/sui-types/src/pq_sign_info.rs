// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Authority signatures whose wire format does not depend on the signature scheme.
//!
//! The scheme is a byte and not a BCS enum, so that a reader which does not verify signatures
//! can decode a message that was signed with a scheme it does not know.

use crate::base_types::{AuthorityName, ConciseableName};
use crate::committee::{Committee, EpochId, StakeUnit};
use crate::crypto::{
    AggregateAuthoritySignature, Authenticator, AuthorityQuorumSignInfo, AuthoritySignInfo,
    AuthoritySignInfoTrait, AuthoritySignature, DefaultHash, Signable, SignatureScheme, Signer,
    ToFromBytes, VerifyingKey,
};
use crate::error::{SuiError, SuiErrorKind, SuiResult};
use crate::sui_serde::{Readable, SuiBitmap};
use fastcrypto::encoding::Base64;
use fastcrypto::hash::HashFunction;
use fastcrypto_pq::mldsa65::{MLDSA65PublicKey, MLDSA65Signature};
use mysten_common::ZipDebugEqIteratorExt;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use serde_with::{Bytes, serde_as};
use shared_crypto::intent::{Intent, IntentMessage};
use std::collections::BTreeMap;
use std::fmt::{Debug, Formatter};
use std::sync::Arc;

#[cfg(test)]
#[path = "unit_tests/pq_sign_info_tests.rs"]
mod pq_sign_info_tests;

enum AuthorityKeys {
    /// The keys are the authority names.
    BLS12381,
    /// The keys are in order of committee index.
    MLDSA65(Vec<MLDSA65PublicKey>),
}

/// This is a committee and the one scheme that a verifier accepts from it. The caller must learn the
/// scheme from trusted data and not from the certificate. This is separate from `Committee` because the
/// serialized form of `Committee` is persisted.
pub struct PqCommittee {
    committee: Arc<Committee>,
    keys: AuthorityKeys,
}

impl PqCommittee {
    pub fn new_bls12381(committee: Arc<Committee>) -> Self {
        Self {
            committee,
            keys: AuthorityKeys::BLS12381,
        }
    }

    /// Fails if any committee member has no key. The keys must be the keys for the epoch of the committee,
    /// and each member must have proved that it holds its key.
    pub fn new_mldsa65(
        committee: Arc<Committee>,
        mut keys: BTreeMap<AuthorityName, MLDSA65PublicKey>,
    ) -> SuiResult<Self> {
        let keys = committee
            .names()
            .map(|name| {
                keys.remove(name).ok_or_else(|| {
                    SuiErrorKind::InvalidCommittee(format!(
                        "Authority {} has no ML-DSA-65 key",
                        name.concise()
                    ))
                    .into()
                })
            })
            .collect::<SuiResult<_>>()?;
        Ok(Self {
            committee,
            keys: AuthorityKeys::MLDSA65(keys),
        })
    }

    pub fn committee(&self) -> &Committee {
        &self.committee
    }

    pub fn scheme(&self) -> SignatureScheme {
        match self.keys {
            AuthorityKeys::BLS12381 => SignatureScheme::BLS12381,
            AuthorityKeys::MLDSA65(_) => SignatureScheme::MLDSA65,
        }
    }

    /// The scheme must come from the committee and not from the message. Otherwise an attacker who
    /// can forge signatures under one scheme could forge messages for every epoch.
    fn check_epoch_and_scheme(&self, epoch: EpochId, scheme: u8) -> SuiResult {
        fp_ensure!(
            epoch == self.committee.epoch(),
            SuiErrorKind::WrongEpoch {
                expected_epoch: self.committee.epoch(),
                actual_epoch: epoch,
            }
            .into()
        );
        check_scheme(scheme, self.scheme())
    }

    fn stake(&self, index: u32) -> SuiResult<StakeUnit> {
        match self.committee.stake_by_index(index) {
            Some(stake) if stake > 0 => Ok(stake),
            _ => Err(SuiErrorKind::UnknownSigner {
                signer: None,
                index: Some(index),
                committee: Box::new((*self.committee).clone()),
            }
            .into()),
        }
    }

    fn index(&self, authority: &AuthorityName) -> SuiResult<u32> {
        self.committee.authority_index(authority).ok_or_else(|| {
            SuiErrorKind::UnknownSigner {
                signer: Some(authority.concise().to_string()),
                index: None,
                committee: Box::new((*self.committee).clone()),
            }
            .into()
        })
    }
}

#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct PqSignInfo {
    pub epoch: EpochId,
    pub authority: AuthorityName,
    /// This is a `SignatureScheme` flag.
    pub scheme: u8,
    #[serde_as(as = "Readable<Base64, Bytes>")]
    pub signature: Vec<u8>,
}

impl PqSignInfo {
    pub fn new_mldsa65<T: Serialize>(
        epoch: EpochId,
        value: &T,
        intent: Intent,
        authority: AuthorityName,
        secret: &dyn Signer<MLDSA65Signature>,
    ) -> Self {
        Self {
            epoch,
            authority,
            scheme: SignatureScheme::MLDSA65.flag(),
            signature: secret
                .sign(&signed_digest(value, intent, epoch))
                .as_ref()
                .to_vec(),
        }
    }

    pub fn verify_secure<T: Serialize>(
        &self,
        data: &T,
        intent: Intent,
        committee: &PqCommittee,
    ) -> SuiResult {
        committee.check_epoch_and_scheme(self.epoch, self.scheme)?;
        match &committee.keys {
            AuthorityKeys::BLS12381 => {
                to_legacy_sign_info(self)?.verify_secure(data, intent, committee.committee())
            }
            AuthorityKeys::MLDSA65(keys) => {
                let index = committee.index(&self.authority)?;
                committee.stake(index)?;
                verify_mldsa65(
                    &keys[index as usize],
                    &signed_digest(data, intent, self.epoch),
                    &self.signature,
                    self.epoch,
                    &self.authority,
                )
            }
        }
    }
}

/// This holds the signatures of a quorum of authorities. See `AuthorityQuorumSignInfo` for the meaning of
/// `STRONG_THRESHOLD`.
#[serde_as]
#[derive(Clone, Serialize, Deserialize)]
pub struct PqQuorumSignInfo<const STRONG_THRESHOLD: bool> {
    pub epoch: EpochId,
    /// This is a `SignatureScheme` flag.
    pub scheme: u8,
    #[serde_as(as = "SuiBitmap")]
    pub signers_map: RoaringBitmap,
    /// For BLS12381, this is one aggregate signature. For MLDSA65, it is the signature of each signer,
    /// concatenated in order of committee index.
    #[serde_as(as = "Readable<Base64, Bytes>")]
    pub signature: Vec<u8>,
}

pub type PqStrongQuorumSignInfo = PqQuorumSignInfo<true>;

// See the comment on the same assertion for `AuthorityStrongQuorumSignInfo`.
static_assertions::assert_not_impl_any!(PqStrongQuorumSignInfo: std::hash::Hash, Eq, PartialEq);

impl<const STRONG_THRESHOLD: bool> PqQuorumSignInfo<STRONG_THRESHOLD> {
    /// This does not verify the signatures, so the caller must. One malformed signature makes this fail,
    /// and one invalid signature makes the certificate invalid.
    pub fn new_from_sign_infos(
        sign_infos: Vec<PqSignInfo>,
        committee: &PqCommittee,
    ) -> SuiResult<Self> {
        for info in &sign_infos {
            committee.check_epoch_and_scheme(info.epoch, info.scheme)?;
        }

        let signers_map = sign_infos
            .iter()
            .map(|info| committee.index(&info.authority))
            .collect::<SuiResult<RoaringBitmap>>()?;
        Self::check_quorum(&signers_map, committee)?;

        match committee.keys {
            AuthorityKeys::BLS12381 => {
                let sign_infos = sign_infos
                    .iter()
                    .map(to_legacy_sign_info)
                    .collect::<SuiResult<_>>()?;
                AuthorityQuorumSignInfo::new_from_auth_sign_infos(sign_infos, committee.committee())
                    .map(Into::into)
            }
            AuthorityKeys::MLDSA65(_) => {
                let mut signatures = BTreeMap::new();
                for info in sign_infos {
                    check_length(&info.signature, MLDSA65Signature::LENGTH)?;
                    signatures.insert(committee.index(&info.authority)?, info.signature);
                }
                Ok(Self {
                    epoch: committee.committee().epoch(),
                    scheme: committee.scheme().flag(),
                    signers_map,
                    signature: signatures.into_values().flatten().collect(),
                })
            }
        }
    }

    pub fn verify_secure<T: Serialize>(
        &self,
        data: &T,
        intent: Intent,
        committee: &PqCommittee,
    ) -> SuiResult {
        committee.check_epoch_and_scheme(self.epoch, self.scheme)?;
        match &committee.keys {
            AuthorityKeys::BLS12381 => {
                to_legacy_quorum_sign_info(self)?.verify_secure(data, intent, committee.committee())
            }
            AuthorityKeys::MLDSA65(keys) => {
                Self::check_quorum(&self.signers_map, committee)?;
                check_length(
                    &self.signature,
                    self.signers_map.len() as usize * MLDSA65Signature::LENGTH,
                )?;

                let digest = signed_digest(data, intent, self.epoch);
                let (signatures, _) = self.signature.as_chunks::<{ MLDSA65Signature::LENGTH }>();
                for (index, signature) in self.signers_map.iter().zip_debug_eq(signatures) {
                    let authority = &committee.committee().voting_rights[index as usize].0;
                    let key = &keys[index as usize];
                    verify_mldsa65(key, &digest, signature, self.epoch, authority)?;
                }
                Ok(())
            }
        }
    }

    /// Also checks that every signer is a member of the committee.
    fn check_quorum(signers_map: &RoaringBitmap, committee: &PqCommittee) -> SuiResult {
        let mut stake = 0;
        for index in signers_map {
            stake += committee.stake(index)?;
        }
        fp_ensure!(
            stake >= committee.committee().threshold::<STRONG_THRESHOLD>(),
            SuiErrorKind::CertificateRequiresQuorum.into()
        );
        Ok(())
    }
}

impl From<AuthoritySignInfo> for PqSignInfo {
    fn from(info: AuthoritySignInfo) -> Self {
        Self {
            epoch: info.epoch,
            authority: info.authority,
            scheme: SignatureScheme::BLS12381.flag(),
            signature: info.signature.as_ref().to_vec(),
        }
    }
}

impl<const S: bool> From<AuthorityQuorumSignInfo<S>> for PqQuorumSignInfo<S> {
    fn from(info: AuthorityQuorumSignInfo<S>) -> Self {
        Self {
            epoch: info.epoch,
            scheme: SignatureScheme::BLS12381.flag(),
            signers_map: info.signers_map,
            signature: info.signature.as_ref().to_vec(),
        }
    }
}

// The Debug impls omit the signature bytes, which can be hundreds of kilobytes.

impl Debug for PqSignInfo {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqSignInfo")
            .field("epoch", &self.epoch)
            .field("authority", &self.authority.concise())
            .field("scheme", &self.scheme)
            .finish_non_exhaustive()
    }
}

impl<const S: bool> Debug for PqQuorumSignInfo<S> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PqQuorumSignInfo")
            .field("epoch", &self.epoch)
            .field("scheme", &self.scheme)
            .field("signers_map", &self.signers_map)
            .finish_non_exhaustive()
    }
}

/// This must produce the same bytes as `SuiAuthoritySignature::new_secure`.
fn signed_bytes<T: Serialize>(data: &T, intent: Intent, epoch: EpochId) -> Vec<u8> {
    let mut bytes = bcs::to_bytes(&IntentMessage::new(intent, data))
        .expect("Message serialization should not fail");
    epoch.write(&mut bytes);
    bytes
}

/// The ML-DSA-65 signature covers a digest, so that the message is hashed once for a certificate and not
/// once for each signer.
fn signed_digest<T: Serialize>(data: &T, intent: Intent, epoch: EpochId) -> [u8; 32] {
    DefaultHash::digest(signed_bytes(data, intent, epoch)).digest
}

fn verify_mldsa65(
    key: &MLDSA65PublicKey,
    digest: &[u8; 32],
    signature: &[u8],
    epoch: EpochId,
    authority: &AuthorityName,
) -> SuiResult {
    MLDSA65Signature::from_bytes(signature)
        .and_then(|signature| key.verify(digest, &signature))
        .map_err(|error| {
            invalid_signature(format!(
                "{error} epoch: {epoch} author: {}",
                authority.concise()
            ))
        })
}

/// `from_bytes` also accepts the uncompressed encoding, so the length check is required to make the
/// encoding unique.
fn parse_bls12381<Sig: ToFromBytes>(bytes: &[u8]) -> SuiResult<Sig> {
    check_length(bytes, AuthoritySignature::LENGTH)?;
    Sig::from_bytes(bytes).map_err(invalid_signature)
}

fn check_scheme(actual: u8, expected: SignatureScheme) -> SuiResult {
    fp_ensure!(
        actual == expected.flag(),
        invalid_signature(format!(
            "expected signature scheme {}, got {actual}",
            expected.flag()
        ))
    );
    Ok(())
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

fn invalid_signature(error: impl ToString) -> SuiError {
    SuiErrorKind::InvalidSignature {
        error: error.to_string(),
    }
    .into()
}

// The legacy types accept BLS12381 in every epoch, so these conversions are private and run only after
// the scheme of the committee is checked.

fn to_legacy_sign_info(info: &PqSignInfo) -> SuiResult<AuthoritySignInfo> {
    check_scheme(info.scheme, SignatureScheme::BLS12381)?;
    Ok(AuthoritySignInfo {
        epoch: info.epoch,
        authority: info.authority,
        signature: parse_bls12381(&info.signature)?,
    })
}

fn to_legacy_quorum_sign_info<const S: bool>(
    info: &PqQuorumSignInfo<S>,
) -> SuiResult<AuthorityQuorumSignInfo<S>> {
    check_scheme(info.scheme, SignatureScheme::BLS12381)?;
    Ok(AuthorityQuorumSignInfo {
        epoch: info.epoch,
        signature: parse_bls12381::<AggregateAuthoritySignature>(&info.signature)?,
        signers_map: info.signers_map.clone(),
    })
}
