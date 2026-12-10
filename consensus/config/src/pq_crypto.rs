// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum keys and signatures for consensus.
//!
//! Each type is an enum with one variant per scheme, so a new scheme can be added without a change
//! to the encoding of the existing ones. A public key, a signature or a private key encodes as
//! `flag || bytes`. The flag values match `SignatureScheme::flag()` in sui-types, so the on-chain
//! key and the keys that tooling handles use the same encoding.

use std::fmt;

use fastcrypto::{
    encoding::{Base64, Encoding as _},
    error::FastCryptoError,
    traits::{AllowedRng, KeyPair as _, Signer as _, ToFromBytes as _, VerifyingKey as _},
};
use fastcrypto_pq::mldsa65::{
    MLDSA65_KEYPAIR_LENGTH, MLDSA65_PUBLIC_KEY_LENGTH, MLDSA65_SIGNATURE_LENGTH, MLDSA65KeyPair,
    MLDSA65PublicKey, MLDSA65Signature,
};
use serde::{Deserialize, Serialize};
use shared_crypto::signed_info::SignedInfos;

/// A post-quantum signature scheme that consensus accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PqScheme {
    MlDsa65,
}

impl PqScheme {
    pub const fn flag(self) -> u8 {
        match self {
            PqScheme::MlDsa65 => 0x07,
        }
    }

    pub fn from_flag(flag: u8) -> Result<Self, FastCryptoError> {
        match flag {
            0x07 => Ok(PqScheme::MlDsa65),
            _ => Err(FastCryptoError::InvalidInput),
        }
    }

    pub const fn public_key_length(self) -> usize {
        match self {
            PqScheme::MlDsa65 => MLDSA65_PUBLIC_KEY_LENGTH,
        }
    }

    pub const fn signature_length(self) -> usize {
        match self {
            PqScheme::MlDsa65 => MLDSA65_SIGNATURE_LENGTH,
        }
    }

    pub const fn private_key_length(self) -> usize {
        match self {
            PqScheme::MlDsa65 => MLDSA65_KEYPAIR_LENGTH,
        }
    }
}

/// Splits `flag || bytes`, and checks that `bytes` has the length that `expected_len` gives for the
/// scheme.
fn split_flagged(
    bytes: &[u8],
    expected_len: fn(PqScheme) -> usize,
) -> Result<(PqScheme, &[u8]), FastCryptoError> {
    let (flag, rest) = bytes.split_first().ok_or(FastCryptoError::InvalidInput)?;
    let scheme = PqScheme::from_flag(*flag)?;
    let expected = expected_len(scheme);
    if rest.len() != expected {
        return Err(FastCryptoError::InputLengthWrong(expected + 1));
    }
    Ok((scheme, rest))
}

fn flagged(scheme: PqScheme, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.push(scheme.flag());
    out.extend_from_slice(bytes);
    out
}

/// Formats the flag and the first bytes of a long encoding, so logs stay readable.
fn fmt_prefix(f: &mut fmt::Formatter<'_>, name: &str, bytes: &[u8]) -> fmt::Result {
    let shown = bytes.len().min(12);
    write!(f, "{name}({}..)", Base64::encode(&bytes[..shown]))
}

/// Serializes flagged bytes as base64 for human-readable formats and as bytes otherwise.
macro_rules! serde_with_flagged_bytes {
    ($ty:ty) => {
        impl Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let bytes = self.to_bytes();
                if serializer.is_human_readable() {
                    serializer.serialize_str(&Base64::encode(&bytes))
                } else {
                    serializer.serialize_bytes(&bytes)
                }
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let bytes = if deserializer.is_human_readable() {
                    let s = String::deserialize(deserializer)?;
                    Base64::decode(&s).map_err(serde::de::Error::custom)?
                } else {
                    <Vec<u8>>::deserialize(deserializer)?
                };
                Self::from_bytes(&bytes).map_err(serde::de::Error::custom)
            }
        }
    };
}

/// A post-quantum public key that verifies block signatures.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PqPublicKey {
    MlDsa65(Box<MLDSA65PublicKey>),
}

impl PqPublicKey {
    pub fn scheme(&self) -> PqScheme {
        match self {
            PqPublicKey::MlDsa65(_) => PqScheme::MlDsa65,
        }
    }

    /// Returns `flag || key`.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            PqPublicKey::MlDsa65(pk) => flagged(self.scheme(), pk.as_bytes()),
        }
    }

    /// Parses `flag || key`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        match split_flagged(bytes, PqScheme::public_key_length)? {
            (PqScheme::MlDsa65, key) => Ok(PqPublicKey::MlDsa65(Box::new(
                MLDSA65PublicKey::from_bytes(key)?,
            ))),
        }
    }

    pub fn verify(&self, message: &[u8], signature: &PqSignature) -> Result<(), FastCryptoError> {
        match (self, signature) {
            (PqPublicKey::MlDsa65(pk), PqSignature::MlDsa65(sig)) => pk.verify(message, sig),
        }
    }
}

impl fmt::Debug for PqPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_prefix(f, "PqPublicKey", &self.to_bytes())
    }
}

serde_with_flagged_bytes!(PqPublicKey);

/// A post-quantum signature. The signer's public key is not part of it.
#[derive(Clone, PartialEq, Eq)]
pub enum PqSignature {
    MlDsa65(Box<MLDSA65Signature>),
}

impl PqSignature {
    pub fn scheme(&self) -> PqScheme {
        match self {
            PqSignature::MlDsa65(_) => PqScheme::MlDsa65,
        }
    }

    /// Returns `flag || signature`.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            PqSignature::MlDsa65(sig) => flagged(self.scheme(), sig.as_bytes()),
        }
    }

    /// Parses `flag || signature`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        match split_flagged(bytes, PqScheme::signature_length)? {
            (PqScheme::MlDsa65, sig) => Ok(PqSignature::MlDsa65(Box::new(
                MLDSA65Signature::from_bytes(sig)?,
            ))),
        }
    }
}

impl fmt::Debug for PqSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt_prefix(f, "PqSignature", &self.to_bytes())
    }
}

serde_with_flagged_bytes!(PqSignature);

/// A post-quantum key pair that signs blocks.
pub enum PqKeyPair {
    MlDsa65(Box<MLDSA65KeyPair>),
}

impl PqKeyPair {
    pub fn generate<R: rand::Rng + AllowedRng>(scheme: PqScheme, rng: &mut R) -> Self {
        match scheme {
            PqScheme::MlDsa65 => PqKeyPair::MlDsa65(Box::new(MLDSA65KeyPair::generate(rng))),
        }
    }

    pub fn scheme(&self) -> PqScheme {
        match self {
            PqKeyPair::MlDsa65(_) => PqScheme::MlDsa65,
        }
    }

    pub fn public(&self) -> PqPublicKey {
        match self {
            PqKeyPair::MlDsa65(kp) => PqPublicKey::MlDsa65(Box::new(kp.public().clone())),
        }
    }

    pub fn sign(&self, message: &[u8]) -> PqSignature {
        match self {
            PqKeyPair::MlDsa65(kp) => PqSignature::MlDsa65(Box::new(kp.sign(message))),
        }
    }

    /// Returns `flag || private key`. The output is secret.
    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            PqKeyPair::MlDsa65(kp) => flagged(self.scheme(), kp.as_bytes()),
        }
    }

    /// Parses `flag || private key` and derives the public key from it.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        match split_flagged(bytes, PqScheme::private_key_length)? {
            (PqScheme::MlDsa65, key) => Ok(PqKeyPair::MlDsa65(Box::new(
                MLDSA65KeyPair::from_bytes(key)?,
            ))),
        }
    }
}

impl Clone for PqKeyPair {
    fn clone(&self) -> Self {
        match self {
            PqKeyPair::MlDsa65(kp) => PqKeyPair::MlDsa65(Box::new(kp.copy())),
        }
    }
}

impl fmt::Debug for PqKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PqKeyPair({:?})", self.public())
    }
}

#[cfg(test)]
mod tests {
    use rand::{SeedableRng as _, rngs::StdRng};

    use super::*;

    fn keypair(seed: u64) -> PqKeyPair {
        PqKeyPair::generate(PqScheme::MlDsa65, &mut StdRng::seed_from_u64(seed))
    }

    #[test]
    fn public_key_encoding_is_flag_then_key() {
        let pk = keypair(0).public();
        let bytes = pk.to_bytes();
        assert_eq!(bytes.len(), 1 + MLDSA65_PUBLIC_KEY_LENGTH);
        assert_eq!(bytes[0], 0x07);
        assert_eq!(PqPublicKey::from_bytes(&bytes).unwrap(), pk);

        let mut bcs_expected = bcs::to_bytes(&bytes).unwrap();
        assert_eq!(bcs::to_bytes(&pk).unwrap(), bcs_expected);
        assert_eq!(bcs::from_bytes::<PqPublicKey>(&bcs_expected).unwrap(), pk);

        let json = serde_json::to_string(&pk).unwrap();
        assert_eq!(serde_json::from_str::<PqPublicKey>(&json).unwrap(), pk);

        // A truncated length prefix must not decode.
        bcs_expected.pop();
        assert!(bcs::from_bytes::<PqPublicKey>(&bcs_expected).is_err());
    }

    #[test]
    fn decoding_rejects_unknown_flag_and_wrong_length() {
        let pk_bytes = keypair(0).public().to_bytes();

        let mut wrong_flag = pk_bytes.clone();
        wrong_flag[0] = 0x00;
        assert!(PqPublicKey::from_bytes(&wrong_flag).is_err());

        assert!(PqPublicKey::from_bytes(&pk_bytes[..pk_bytes.len() - 1]).is_err());
        assert!(PqPublicKey::from_bytes(&[]).is_err());
        assert!(PqPublicKey::from_bytes(&[0x07]).is_err());

        let sig_bytes = keypair(0).sign(b"m").to_bytes();
        assert_eq!(sig_bytes.len(), 1 + MLDSA65_SIGNATURE_LENGTH);
        assert!(PqSignature::from_bytes(&sig_bytes[..sig_bytes.len() - 1]).is_err());
        let mut sig_wrong_flag = sig_bytes.clone();
        sig_wrong_flag[0] = 0x05;
        assert!(PqSignature::from_bytes(&sig_wrong_flag).is_err());
    }

    #[test]
    fn sign_and_verify() {
        let kp = keypair(1);
        let other = keypair(2);
        let sig = kp.sign(b"block root");

        let decoded = PqSignature::from_bytes(&sig.to_bytes()).unwrap();
        assert_eq!(decoded, sig);
        kp.public().verify(b"block root", &decoded).unwrap();

        assert!(kp.public().verify(b"other root", &sig).is_err());
        assert!(other.public().verify(b"block root", &sig).is_err());
    }

    #[test]
    fn keypair_roundtrips_through_private_bytes() {
        let kp = keypair(3);
        let bytes = kp.to_bytes();
        assert_eq!(bytes.len(), 1 + MLDSA65_KEYPAIR_LENGTH);
        assert_eq!(bytes[0], 0x07);

        let restored = PqKeyPair::from_bytes(&bytes).unwrap();
        assert_eq!(restored.public(), kp.public());
        assert_eq!(kp.clone().public(), kp.public());

        let sig = restored.sign(b"m");
        kp.public().verify(b"m", &sig).unwrap();
    }
}

/// The largest encoded [`PqWitness`] that a receiver decodes. A witness travels outside the data
/// that it signs, so no other size limit covers it. A witness of this version is about 3.5 KB:
/// 3.3 KB of ML-DSA-65 signature and at most 73 bytes per entry. The cap leaves room for the
/// entries of classes that later versions add.
pub const MAX_PQ_WITNESS_BYTES: usize = 8 * 1024;

/// A [`SignedInfos`] and the post-quantum signature of its signer: the witness that a validator
/// signs for each block it proposes. Consensus carries the encoded witness next to the block, and
/// a checkpoint certificate carries the encoded witnesses of a quorum, so both use this encoding.
#[derive(Clone, Serialize, Deserialize)]
pub struct PqWitness {
    pub infos: SignedInfos,
    pub signature: PqSignature,
}

impl PqWitness {
    pub fn sign(infos: SignedInfos, keypair: &PqKeyPair) -> Self {
        let signature = keypair.sign(&infos.signing_bytes());
        Self { infos, signature }
    }

    /// Checks that the holder of `key` signed `infos`.
    pub fn verify(&self, key: &PqPublicKey) -> Result<(), FastCryptoError> {
        key.verify(&self.infos.signing_bytes(), &self.signature)
    }
}

impl fmt::Debug for PqWitness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PqWitness({:?})", self.infos)
    }
}
