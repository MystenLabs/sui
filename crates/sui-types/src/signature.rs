// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::committee::EpochId;
use crate::crypto::{
    CompressedSignature, PasskeyAuthenticatorAsBytes, PublicKey, SignatureScheme, SuiSignature,
    ZkLoginAuthenticatorAsBytes,
};
use crate::digests::ZKLoginInputsDigest;
use crate::error::{SuiError, SuiErrorKind};
use crate::multisig_legacy::MultiSigLegacy;
use crate::passkey_authenticator::PasskeyAuthenticator;
use crate::signature_verification::VerifiedDigestCache;
use crate::zk_login_authenticator::{
    VersionedZkLoginAuthenticator, ZkLoginAuthenticator, ZkLoginWithEnclave,
};
use crate::{base_types::SuiAddress, crypto::Signature, error::SuiResult, multisig::MultiSig};
pub use enum_dispatch::enum_dispatch;
use fastcrypto::ed25519::{Ed25519PublicKey, Ed25519Signature};
use fastcrypto::secp256k1::{Secp256k1PublicKey, Secp256k1Signature};
use fastcrypto::secp256r1::{Secp256r1PublicKey, Secp256r1Signature};
use fastcrypto::secp384r1::{Secp384r1PublicKey, Secp384r1Signature};
use fastcrypto::{
    error::FastCryptoError,
    traits::{EncodeDecodeBase64, ToFromBytes},
};
use fastcrypto_pq::mldsa65::{MLDSA65PublicKey, MLDSA65Signature};
use fastcrypto_zkp::bn254::zk_login::{JWK, JwkId, OIDCProvider};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use imbl::hashmap::HashMap as ImHashMap;
use schemars::JsonSchema;
use serde::Serialize;
use shared_crypto::intent::IntentMessage;
use std::collections::BTreeSet;
use std::hash::Hash;
use std::sync::Arc;
#[derive(Debug, Clone)]
pub struct VerifyParams {
    // map from JwkId (iss, kid) => JWK
    pub oidc_provider_jwks: ImHashMap<JwkId, JWK>,
    pub supported_providers: Vec<OIDCProvider>,
    pub zk_login_env: ZkLoginEnv,
    pub guardian: Option<crate::zklogin_guardian::GuardianSnapshot>,
    pub zklogin_v2_auth: bool,
    pub verify_legacy_zklogin_address: bool,
    pub accept_zklogin_in_multisig: bool,
    pub accept_passkey_in_multisig: bool,
    pub accept_mldsa65_in_multisig: bool,
    pub accept_secp384r1: bool,
    pub zklogin_max_epoch_upper_bound_delta: Option<u64>,
    pub zklogin_v2_max_epoch_upper_bound_delta: Option<u64>,
    pub additional_multisig_checks: bool,
    pub validate_zklogin_public_identifier: bool,
    pub secp256r1_strict_public_keys: bool,
    pub strict_multisig_signature_count: bool,
}

/// For verifiers with no protocol config, like keytool. Every bool flag is on except
/// `zklogin_v2_auth`, `secp256r1_strict_public_keys` and `strict_multisig_signature_count`. A pass does not
/// mean that a network accepts the signature: the scheme may be disabled, and a multisig
/// may carry signatures that its bitmap does not mark and that go unverified. A zkLogin
/// proof still cannot verify with these alone, since the JWK map is empty. Validators take
/// the flags from the protocol config.
impl Default for VerifyParams {
    fn default() -> Self {
        Self {
            oidc_provider_jwks: Default::default(),
            supported_providers: Default::default(),
            zk_login_env: Default::default(),
            guardian: None,
            zklogin_v2_auth: false,
            verify_legacy_zklogin_address: true,
            accept_zklogin_in_multisig: true,
            accept_passkey_in_multisig: true,
            accept_mldsa65_in_multisig: true,
            accept_secp384r1: true,
            // No bound: these callers may not have the current epoch.
            zklogin_max_epoch_upper_bound_delta: None,
            zklogin_v2_max_epoch_upper_bound_delta: None,
            additional_multisig_checks: true,
            validate_zklogin_public_identifier: true,
            // Off: signatures accepted before these flags must still verify.
            secp256r1_strict_public_keys: false,
            strict_multisig_signature_count: false,
        }
    }
}

impl VerifyParams {
    pub fn new(
        oidc_provider_jwks: ImHashMap<JwkId, JWK>,
        supported_providers: Vec<OIDCProvider>,
        zk_login_env: ZkLoginEnv,
        verify_legacy_zklogin_address: bool,
        accept_zklogin_in_multisig: bool,
        accept_passkey_in_multisig: bool,
        zklogin_max_epoch_upper_bound_delta: Option<u64>,
        additional_multisig_checks: bool,
        validate_zklogin_public_identifier: bool,
    ) -> Self {
        Self {
            oidc_provider_jwks,
            supported_providers,
            zk_login_env,
            guardian: None,
            zklogin_v2_auth: false,
            verify_legacy_zklogin_address,
            accept_zklogin_in_multisig,
            accept_passkey_in_multisig,
            accept_mldsa65_in_multisig: false,
            accept_secp384r1: false,
            zklogin_max_epoch_upper_bound_delta,
            zklogin_v2_max_epoch_upper_bound_delta: None,
            additional_multisig_checks,
            validate_zklogin_public_identifier,
            secp256r1_strict_public_keys: false,
            strict_multisig_signature_count: false,
        }
    }

    /// Whether versioned zkLogin V2 authenticators are accepted.
    pub fn with_zklogin_v2_auth(mut self, accept: bool) -> Self {
        self.zklogin_v2_auth = accept;
        self
    }

    /// Upper bound delta on `max_epoch` for zkLogin V2 authenticators.
    pub fn with_zklogin_v2_max_epoch_upper_bound_delta(mut self, delta: Option<u64>) -> Self {
        self.zklogin_v2_max_epoch_upper_bound_delta = delta;
        self
    }

    /// Whether ML-DSA-65 signatures are accepted, standalone or as a multisig
    /// member. Validators set it from the `mldsa65_auth` protocol flag.
    pub fn with_mldsa65_in_multisig(mut self, accept: bool) -> Self {
        self.accept_mldsa65_in_multisig = accept;
        self
    }

    /// Whether secp384r1 signatures are accepted, standalone or as a multisig member. Validators
    /// set it from the `secp384r1_auth` protocol flag.
    pub fn with_secp384r1(mut self, accept: bool) -> Self {
        self.accept_secp384r1 = accept;
        self
    }

    /// Whether secp256r1 public keys in the SEC1 compact encoding are rejected. Set from the
    /// `secp256r1_strict_public_keys` protocol flag.
    pub fn with_secp256r1_strict_public_keys(mut self, strict: bool) -> Self {
        self.secp256r1_strict_public_keys = strict;
        self
    }

    /// Whether a multisig whose signature count differs from the number of members its bitmap
    /// marks is rejected. Set from the `strict_multisig_signature_count` protocol flag.
    pub fn with_strict_multisig_signature_count(mut self, strict: bool) -> Self {
        self.strict_multisig_signature_count = strict;
        self
    }

    /// Parse a secp256r1 public key, rejecting the SEC1 compact encoding if
    /// `secp256r1_strict_public_keys` is set.
    pub(crate) fn parse_secp256r1_public_key(
        &self,
        bytes: &[u8],
    ) -> Result<Secp256r1PublicKey, FastCryptoError> {
        if self.secp256r1_strict_public_keys {
            Secp256r1PublicKey::from_bytes_strict(bytes)
        } else {
            Secp256r1PublicKey::from_bytes(bytes)
        }
    }

    /// If `secp256r1_strict_public_keys` is set, reject `pk` if it was parsed from the SEC1 compact
    /// encoding.
    pub(crate) fn reject_compact_secp256r1_key(&self, pk: &Secp256r1PublicKey) -> SuiResult {
        self.reject_compact_secp256r1_key_bytes(pk.as_ref())
    }

    /// If `secp256r1_strict_public_keys` is set, reject `signature` if it is a secp256r1 signature
    /// whose public key is in the SEC1 compact encoding.
    pub(crate) fn reject_compact_signature_key(&self, signature: &Signature) -> SuiResult {
        if signature.scheme() == SignatureScheme::Secp256r1 {
            self.reject_compact_secp256r1_key_bytes(signature.public_key_bytes())?;
        }
        Ok(())
    }

    /// This function does the same check as [Self::reject_compact_secp256r1_key] on bytes that the
    /// caller knows to be a secp256r1 public key. It does not parse the bytes.
    fn reject_compact_secp256r1_key_bytes(&self, bytes: &[u8]) -> SuiResult {
        if self.secp256r1_strict_public_keys && is_compact_encoding(bytes) {
            return Err(SuiErrorKind::InvalidSignature {
                error: "secp256r1 public key in the SEC1 compact encoding".to_string(),
            }
            .into());
        }
        Ok(())
    }
}

fn is_compact_encoding(bytes: &[u8]) -> bool {
    const SEC1_COMPACT_TAG: u8 = 0x05;
    bytes.first() == Some(&SEC1_COMPACT_TAG)
}

/// A lightweight trait that all members of [enum GenericSignature] implement.
#[enum_dispatch]
pub trait AuthenticatorTrait {
    fn verify_user_authenticator_epoch(
        &self,
        epoch: EpochId,
        max_epoch_upper_bound_delta: Option<u64>,
        v2_max_epoch_upper_bound_delta: Option<u64>,
    ) -> SuiResult;

    fn verify_claims<T>(
        &self,
        value: &IntentMessage<T>,
        author: SuiAddress,
        aux_verify_data: &VerifyParams,
        zklogin_inputs_cache: Arc<VerifiedDigestCache<ZKLoginInputsDigest>>,
    ) -> SuiResult
    where
        T: Serialize;
}

/// Due to the incompatibility of [enum Signature] (which dispatches a trait that
/// assumes signature and pubkey bytes for verification), here we add a wrapper
/// enum where member can just implement a lightweight [trait AuthenticatorTrait].
/// This way MultiSig (and future Authenticators) can implement its own `verify`.
#[enum_dispatch(AuthenticatorTrait)]
#[derive(Debug, Clone, PartialEq, Eq, JsonSchema, Hash)]
pub enum GenericSignature {
    MultiSig,
    MultiSigLegacy,
    Signature,
    ZkLoginAuthenticator,
    VersionedZkLoginAuthenticator,
    PasskeyAuthenticator,
}

impl From<ZkLoginWithEnclave> for GenericSignature {
    fn from(value: ZkLoginWithEnclave) -> Self {
        Self::VersionedZkLoginAuthenticator(value.into())
    }
}

impl CompressedSignature {
    pub(crate) fn zklogin_authenticator(&self) -> SuiResult<Option<GenericSignature>> {
        let auth = match self {
            Self::ZkLogin(z) => ZkLoginAuthenticator::from_bytes(&z.0).map(GenericSignature::from),
            Self::ZkLoginV2(z) => {
                VersionedZkLoginAuthenticator::from_bytes(&z.0).map(GenericSignature::from)
            }
            _ => return Ok(None),
        };
        Ok(Some(auth.map_err(|_| SuiErrorKind::InvalidSignature {
            error: "Invalid zklogin authenticator bytes".into(),
        })?))
    }

    fn collect_schemes(&self, schemes: &mut BTreeSet<SignatureScheme>) -> SuiResult {
        match self {
            CompressedSignature::Ed25519(_) => {
                schemes.insert(SignatureScheme::ED25519);
            }
            CompressedSignature::Secp256k1(_) => {
                schemes.insert(SignatureScheme::Secp256k1);
            }
            CompressedSignature::Secp256r1(_) => {
                schemes.insert(SignatureScheme::Secp256r1);
            }
            CompressedSignature::MLDSA65(_) => {
                schemes.insert(SignatureScheme::MLDSA65);
            }
            CompressedSignature::Secp384r1(_) => {
                schemes.insert(SignatureScheme::Secp384r1);
            }
            CompressedSignature::Passkey(_) => schemes.extend([
                SignatureScheme::PasskeyAuthenticator,
                SignatureScheme::Secp256r1,
            ]),
            CompressedSignature::ZkLogin(z) => {
                let authenticator = ZkLoginAuthenticator::from_bytes(&z.0).map_err(|_| {
                    SuiErrorKind::InvalidSignature {
                        error: "Invalid zklogin authenticator bytes".to_string(),
                    }
                })?;
                schemes.extend([
                    SignatureScheme::ZkLoginAuthenticator,
                    authenticator.user_signature.scheme(),
                ]);
            }
            CompressedSignature::ZkLoginV2(z) => {
                let auth = VersionedZkLoginAuthenticator::from_bytes(&z.0).map_err(|_| {
                    SuiErrorKind::InvalidSignature {
                        error: "Invalid zkLogin V2 authenticator".into(),
                    }
                })?;
                schemes.extend([
                    SignatureScheme::VersionedZkLoginAuthenticator,
                    auth.user_signature().scheme(),
                ]);
            }
        }
        Ok(())
    }
}

/// `bitmap_len` is the number of members that the bitmap marks as signers.
fn multisig_denied_schemes(
    member_sigs: &[CompressedSignature],
    bitmap_len: usize,
    is_denied: impl Fn(SignatureScheme) -> bool,
) -> SuiResult<BTreeSet<SignatureScheme>> {
    if is_denied(SignatureScheme::MultiSig) {
        return Ok(BTreeSet::from([SignatureScheme::MultiSig]));
    }
    // Without `strict_multisig_signature_count`, verification ignores signatures beyond the
    // bitmap, so an unverified extra signature that uses an enabled scheme must not clear the
    // denial.
    if member_sigs.len() != bitmap_len {
        return Err(SuiErrorKind::InvalidSignature {
            error: "Multisig bitmap does not match the number of signatures".to_string(),
        }
        .into());
    }
    let mut denied = BTreeSet::new();
    for sig in member_sigs {
        let mut schemes = BTreeSet::new();
        sig.collect_schemes(&mut schemes)?;
        schemes.retain(|s| is_denied(*s));
        if schemes.is_empty() {
            return Ok(BTreeSet::new());
        }
        denied.extend(schemes);
    }
    Ok(denied)
}

impl GenericSignature {
    pub fn uses_guardian(&self) -> SuiResult<bool> {
        let mut indices = BTreeSet::new();
        self.collect_guardian_indices(&mut indices)?;
        Ok(!indices.is_empty())
    }

    pub fn collect_guardian_indices(&self, indices: &mut BTreeSet<u8>) -> SuiResult {
        let mut collect = |auth: &VersionedZkLoginAuthenticator| {
            if let sui_sdk_types::ZkLoginSecondSignature::EnokiEnclave(sig) =
                auth.second_signature()
            {
                indices.insert(sig.key_index());
            }
        };
        let members = match self {
            Self::VersionedZkLoginAuthenticator(auth) => {
                collect(auth);
                return Ok(());
            }
            Self::MultiSig(m) => m.get_sigs(),
            Self::MultiSigLegacy(m) => m.get_sigs(),
            _ => return Ok(()),
        };
        for member in members {
            if matches!(member, CompressedSignature::ZkLoginV2(_))
                && let Some(Self::VersionedZkLoginAuthenticator(auth)) =
                    member.zklogin_authenticator()?
            {
                collect(&auth);
            }
        }
        Ok(())
    }

    /// Includes non-signing committee members since older nodes must decode their keys too.
    pub fn uses_zklogin_v2(&self) -> bool {
        match self {
            Self::VersionedZkLoginAuthenticator(_) => true,
            Self::MultiSig(m) => m.uses_zklogin_v2(),
            Self::MultiSigLegacy(m) => m.uses_zklogin_v2(),
            _ => false,
        }
    }

    pub fn is_zklogin(&self) -> bool {
        matches!(
            self,
            Self::ZkLoginAuthenticator(_) | Self::VersionedZkLoginAuthenticator(_)
        )
    }

    pub fn is_passkey(&self) -> bool {
        matches!(self, GenericSignature::PasskeyAuthenticator(_))
    }

    pub fn is_mldsa65(&self) -> bool {
        matches!(self, GenericSignature::Signature(s) if s.scheme() == SignatureScheme::MLDSA65)
    }

    /// Returns whether older binaries fail to decode this signature because it has a secp384r1 part:
    /// a standalone signature, a multisig member or signature, or a zkLogin ephemeral signature.
    /// A zkLogin signature inside a multisig does not count. Older binaries decode it as bytes, so
    /// they accept a block that contains it, and block validation must do the same.
    /// [`MultiSig::verify_claims`] always rejects it instead.
    pub fn uses_secp384r1(&self) -> bool {
        match self {
            GenericSignature::Signature(s) => s.scheme() == SignatureScheme::Secp384r1,
            GenericSignature::MultiSig(multisig) => multisig.uses_secp384r1(),
            GenericSignature::MultiSigLegacy(multisig) => multisig.uses_secp384r1(),
            GenericSignature::ZkLoginAuthenticator(zklogin) => {
                zklogin.user_signature.scheme() == SignatureScheme::Secp384r1
            }
            GenericSignature::VersionedZkLoginAuthenticator(zklogin) => {
                zklogin.user_signature().scheme() == SignatureScheme::Secp384r1
            }
            // Decoding rejects a passkey whose signature is not secp256r1.
            GenericSignature::PasskeyAuthenticator(_) => false,
        }
    }

    /// Returns the denied schemes that prevent this signature from authorizing a transaction,
    /// or an empty set if it may authorize one. A zkLogin or passkey signature relies on its
    /// inner key's scheme as well as its own. A multisig is denied only if every member
    /// signature relies on a denied scheme, so that a member that uses an enabled scheme, such
    /// as a post-quantum key, keeps the multisig usable. Denying `MultiSig` denies every multisig.
    pub fn denied_schemes(
        &self,
        is_denied: impl Fn(SignatureScheme) -> bool,
    ) -> SuiResult<BTreeSet<SignatureScheme>> {
        let schemes = match self {
            GenericSignature::MultiSig(m) => {
                return multisig_denied_schemes(m.get_sigs(), m.get_indices()?.len(), is_denied);
            }
            GenericSignature::MultiSigLegacy(m) => {
                let bitmap_len = m.get_bitmap().len() as usize;
                return multisig_denied_schemes(m.get_sigs(), bitmap_len, is_denied);
            }
            GenericSignature::Signature(s) => BTreeSet::from([s.scheme()]),
            GenericSignature::ZkLoginAuthenticator(z) => BTreeSet::from([
                SignatureScheme::ZkLoginAuthenticator,
                z.user_signature.scheme(),
            ]),
            GenericSignature::VersionedZkLoginAuthenticator(z) => BTreeSet::from([
                SignatureScheme::VersionedZkLoginAuthenticator,
                z.user_signature().scheme(),
            ]),
            GenericSignature::PasskeyAuthenticator(_) => BTreeSet::from([
                SignatureScheme::PasskeyAuthenticator,
                SignatureScheme::Secp256r1,
            ]),
        };
        Ok(schemes.into_iter().filter(|s| is_denied(*s)).collect())
    }

    pub fn is_upgraded_multisig(&self) -> bool {
        matches!(self, GenericSignature::MultiSig(_))
    }

    pub fn verify_authenticator<T>(
        &self,
        value: &IntentMessage<T>,
        author: SuiAddress,
        epoch: EpochId,
        verify_params: &VerifyParams,
        zklogin_inputs_cache: Arc<VerifiedDigestCache<ZKLoginInputsDigest>>,
    ) -> SuiResult
    where
        T: Serialize,
    {
        self.verify_user_authenticator_epoch(
            epoch,
            verify_params.zklogin_max_epoch_upper_bound_delta,
            verify_params.zklogin_v2_max_epoch_upper_bound_delta,
        )?;
        self.verify_claims(value, author, verify_params, zklogin_inputs_cache)
    }

    /// Parse [enum CompressedSignature] from trait SuiSignature `flag || sig || pk`.
    /// This is useful for the MultiSig to combine partial signature into a MultiSig public key.
    pub fn to_compressed(&self) -> Result<CompressedSignature, SuiError> {
        match self {
            GenericSignature::Signature(s) => {
                let bytes = s.signature_bytes();
                match s.scheme() {
                    SignatureScheme::ED25519 => Ok(CompressedSignature::Ed25519(
                        (&Ed25519Signature::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::InvalidSignature {
                                error: "Cannot parse ed25519 sig".to_string(),
                            }
                        })?)
                            .into(),
                    )),
                    SignatureScheme::Secp256k1 => Ok(CompressedSignature::Secp256k1(
                        (&Secp256k1Signature::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::InvalidSignature {
                                error: "Cannot parse secp256k1 sig".to_string(),
                            }
                        })?)
                            .into(),
                    )),
                    SignatureScheme::MLDSA65 => Ok(CompressedSignature::MLDSA65(Box::new(
                        (&MLDSA65Signature::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::InvalidSignature {
                                error: "Cannot parse mldsa65 sig".to_string(),
                            }
                        })?)
                            .into(),
                    ))),
                    SignatureScheme::Secp384r1 => Ok(CompressedSignature::Secp384r1(
                        (&Secp384r1Signature::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::InvalidSignature {
                                error: "Cannot parse secp384r1 sig".to_string(),
                            }
                        })?)
                            .into(),
                    )),
                    SignatureScheme::Secp256r1 | SignatureScheme::PasskeyAuthenticator => {
                        Ok(CompressedSignature::Secp256r1(
                            (&Secp256r1Signature::from_bytes(bytes).map_err(|_| {
                                SuiErrorKind::InvalidSignature {
                                    error: "Cannot parse secp256r1 sig".to_string(),
                                }
                            })?)
                                .into(),
                        ))
                    }

                    _ => Err(SuiErrorKind::UnsupportedFeatureError {
                        error: "Unsupported signature scheme".to_string(),
                    }
                    .into()),
                }
            }
            GenericSignature::ZkLoginAuthenticator(s) => Ok(CompressedSignature::ZkLogin(
                ZkLoginAuthenticatorAsBytes(s.as_ref().to_vec()),
            )),
            GenericSignature::VersionedZkLoginAuthenticator(s) => Ok(
                CompressedSignature::ZkLoginV2(ZkLoginAuthenticatorAsBytes(s.as_ref().to_vec())),
            ),
            GenericSignature::PasskeyAuthenticator(s) => Ok(CompressedSignature::Passkey(
                PasskeyAuthenticatorAsBytes(s.as_ref().to_vec()),
            )),
            _ => Err(SuiErrorKind::UnsupportedFeatureError {
                error: "Unsupported signature scheme".to_string(),
            }
            .into()),
        }
    }

    /// Parse [struct PublicKey] from trait SuiSignature `flag || sig || pk`.
    /// This is useful for the MultiSig to construct the bitmap in [struct MultiPublicKey].
    pub fn to_public_key(&self) -> Result<PublicKey, SuiError> {
        match self {
            GenericSignature::Signature(s) => {
                let bytes = s.public_key_bytes();
                match s.scheme() {
                    SignatureScheme::ED25519 => Ok(PublicKey::Ed25519(
                        (&Ed25519PublicKey::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::KeyConversionError("Cannot parse ed25519 pk".to_string())
                        })?)
                            .into(),
                    )),
                    SignatureScheme::Secp256k1 => Ok(PublicKey::Secp256k1(
                        (&Secp256k1PublicKey::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::KeyConversionError(
                                "Cannot parse secp256k1 pk".to_string(),
                            )
                        })?)
                            .into(),
                    )),
                    SignatureScheme::MLDSA65 => Ok(PublicKey::MLDSA65(Box::new(
                        (&MLDSA65PublicKey::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::KeyConversionError("Cannot parse mldsa65 pk".to_string())
                        })?)
                            .into(),
                    ))),
                    SignatureScheme::Secp256r1 => Ok(PublicKey::Secp256r1(
                        (&Secp256r1PublicKey::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::KeyConversionError(
                                "Cannot parse secp256r1 pk".to_string(),
                            )
                        })?)
                            .into(),
                    )),
                    SignatureScheme::Secp384r1 => Ok(PublicKey::Secp384r1(
                        (&Secp384r1PublicKey::from_bytes(bytes).map_err(|_| {
                            SuiErrorKind::KeyConversionError(
                                "Cannot parse secp384r1 pk".to_string(),
                            )
                        })?)
                            .into(),
                    )),
                    _ => Err(SuiErrorKind::UnsupportedFeatureError {
                        error: "Unsupported signature scheme in MultiSig".to_string(),
                    }
                    .into()),
                }
            }
            GenericSignature::ZkLoginAuthenticator(s) => s.get_pk(),
            GenericSignature::VersionedZkLoginAuthenticator(s) => Ok(s.get_pk()),
            GenericSignature::PasskeyAuthenticator(s) => s.get_pk(),
            _ => Err(SuiErrorKind::UnsupportedFeatureError {
                error: "Unsupported signature scheme".to_string(),
            }
            .into()),
        }
    }
}

/// GenericSignature encodes a single signature [enum Signature] as is `flag || signature || pubkey`.
/// It encodes [struct MultiSigLegacy] as the MultiSig flag (0x03) concat with the bcs serializedbytes
/// of [struct MultiSigLegacy] i.e. `flag || bcs_bytes(MultiSigLegacy)`.
/// [struct Multisig] is encodede as the MultiSig flag (0x03) concat with the bcs serializedbytes
/// of [struct Multisig] i.e. `flag || bcs_bytes(Multisig)`.
impl ToFromBytes for GenericSignature {
    fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        match SignatureScheme::from_flag_byte(
            bytes.first().ok_or(FastCryptoError::InputTooShort(0))?,
        ) {
            Ok(x) => match x {
                SignatureScheme::ED25519
                | SignatureScheme::Secp256k1
                | SignatureScheme::Secp256r1
                | SignatureScheme::MLDSA65
                | SignatureScheme::Secp384r1 => Ok(GenericSignature::Signature(
                    Signature::from_bytes(bytes).map_err(|_| FastCryptoError::InvalidSignature)?,
                )),
                SignatureScheme::MultiSig => match MultiSig::from_bytes(bytes) {
                    Ok(multisig) => Ok(GenericSignature::MultiSig(multisig)),
                    Err(_) => {
                        let multisig = MultiSigLegacy::from_bytes(bytes)?;
                        Ok(GenericSignature::MultiSigLegacy(multisig))
                    }
                },
                SignatureScheme::ZkLoginAuthenticator => {
                    let zk_login = ZkLoginAuthenticator::from_bytes(bytes)?;
                    Ok(GenericSignature::ZkLoginAuthenticator(zk_login))
                }
                SignatureScheme::VersionedZkLoginAuthenticator => {
                    VersionedZkLoginAuthenticator::from_bytes(bytes).map(Into::into)
                }
                SignatureScheme::PasskeyAuthenticator => {
                    let passkey = PasskeyAuthenticator::from_bytes(bytes)?;
                    Ok(GenericSignature::PasskeyAuthenticator(passkey))
                }
                _ => Err(FastCryptoError::InvalidInput),
            },
            Err(_) => Err(FastCryptoError::InvalidInput),
        }
    }
}

/// Trait useful to get the bytes reference for [enum GenericSignature].
impl AsRef<[u8]> for GenericSignature {
    fn as_ref(&self) -> &[u8] {
        match self {
            GenericSignature::MultiSig(s) => s.as_ref(),
            GenericSignature::MultiSigLegacy(s) => s.as_ref(),
            GenericSignature::Signature(s) => s.as_ref(),
            GenericSignature::ZkLoginAuthenticator(s) => s.as_ref(),
            GenericSignature::VersionedZkLoginAuthenticator(s) => s.as_ref(),
            GenericSignature::PasskeyAuthenticator(s) => s.as_ref(),
        }
    }
}

impl ::serde::Serialize for GenericSignature {
    fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            #[derive(serde::Serialize)]
            struct GenericSignature(String);
            GenericSignature(self.encode_base64()).serialize(serializer)
        } else {
            #[derive(serde::Serialize)]
            struct GenericSignature<'a>(&'a [u8]);
            GenericSignature(self.as_ref()).serialize(serializer)
        }
    }
}

impl<'de> ::serde::Deserialize<'de> for GenericSignature {
    fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        if deserializer.is_human_readable() {
            #[derive(serde::Deserialize)]
            struct GenericSignature(String);
            let s = GenericSignature::deserialize(deserializer)?;
            Self::decode_base64(&s.0).map_err(::serde::de::Error::custom)
        } else {
            #[derive(serde::Deserialize)]
            struct GenericSignature(Vec<u8>);

            let data = GenericSignature::deserialize(deserializer)?;
            Self::from_bytes(&data.0).map_err(|e| Error::custom(e.to_string()))
        }
    }
}

/// This ports the wrapper trait to the verify_secure defined on [enum Signature].
impl AuthenticatorTrait for Signature {
    fn verify_user_authenticator_epoch(
        &self,
        _: EpochId,
        _: Option<EpochId>,
        _: Option<EpochId>,
    ) -> SuiResult {
        Ok(())
    }

    fn verify_claims<T>(
        &self,
        value: &IntentMessage<T>,
        author: SuiAddress,
        verify_params: &VerifyParams,
        _zklogin_inputs_cache: Arc<VerifiedDigestCache<ZKLoginInputsDigest>>,
    ) -> SuiResult
    where
        T: Serialize,
    {
        // Same gate as the multisig member check, so the ML-DSA verifier never runs on a
        // network that has not enabled the scheme. Fullnodes verify before `validity_check`.
        if self.scheme() == SignatureScheme::MLDSA65 && !verify_params.accept_mldsa65_in_multisig {
            return Err(SuiErrorKind::InvalidSignature {
                error: "ML-DSA-65 signatures not supported".to_string(),
            }
            .into());
        }
        if self.scheme() == SignatureScheme::Secp384r1 && !verify_params.accept_secp384r1 {
            return Err(SuiErrorKind::InvalidSignature {
                error: "secp384r1 signatures not supported".to_string(),
            }
            .into());
        }
        verify_params.reject_compact_signature_key(self)?;
        self.verify_secure(value, author, self.scheme())
    }
}
