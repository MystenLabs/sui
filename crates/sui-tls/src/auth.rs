// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use fastcrypto::traits::{KeyPair as _, Signer as _, ToFromBytes as _};
use fastcrypto_pq::mldsa44::{MLDSA44_PUBLIC_KEY_LENGTH, MLDSA44KeyPair};
use rcgen::{CertificateParams, PublicKeyData};
use rustls::SignatureScheme;
use rustls::sign::CertifiedKey;
use x509_parser::x509::SubjectPublicKeyInfo;

/// id-ml-dsa-44
const ML_DSA_44_OID: &str = "2.16.840.1.101.3.4.3.17";

/// A node's private key to authenticate with that is not its Ed25519 network key. The variant
/// names the signature scheme.
// ML-DSA-44 is the one scheme for now. To switch to ML-DSA-65, ML-DSA-87 or another scheme, add
// its variant here and in `AuthPublicKey`, its arms below, and its entry in the verifier's lists
// in `verifier.rs`. Not Ed25519 though: a verifier reads the key of an Ed25519 cert as the
// network key. The scheme must also be one that
// `sui_types::sui_system_state::validator_pq_pubkey::ValidatorPqPublicKey` accepts.
#[derive(Clone)]
pub enum AuthPrivateKey {
    /// ML-DSA-44 (FIPS 204) seed.
    MlDsa44([u8; 32]),
}

// Keeps the key out of logs.
impl std::fmt::Debug for AuthPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MlDsa44(_) => f.write_str("MlDsa44(..)"),
        }
    }
}

/// The public key of an [`AuthPrivateKey`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthPublicKey {
    /// ML-DSA-44 (FIPS 204) public key, the raw 1312 bytes.
    MlDsa44(Vec<u8>),
}

impl AuthPrivateKey {
    pub fn public_key(&self) -> AuthPublicKey {
        match self {
            Self::MlDsa44(seed) => {
                AuthPublicKey::MlDsa44(ml_dsa_44_keypair(seed).public().as_ref().to_vec())
            }
        }
    }

    /// What a peer has to list in the handshake to be shown this key's cert.
    pub(crate) fn scheme(&self) -> SignatureScheme {
        match self {
            Self::MlDsa44(_) => SignatureScheme::ML_DSA_44,
        }
    }
}

// The 32 bytes are the FIPS 204 seed, so other tools get the same key from them.
fn ml_dsa_44_keypair(seed: &[u8; 32]) -> MLDSA44KeyPair {
    MLDSA44KeyPair::from_bytes(seed).expect("a seed is any 32 bytes")
}

impl AuthPublicKey {
    /// The key of a cert, if it is of a scheme we take for a separate key.
    pub(crate) fn from_spki(spki: &SubjectPublicKeyInfo) -> Option<Self> {
        let key = spki.subject_public_key.data.as_ref();
        match spki.algorithm.algorithm.to_id_string().as_str() {
            // Raw key only. Records are looked up by these bytes.
            ML_DSA_44_OID if key.len() == MLDSA44_PUBLIC_KEY_LENGTH => {
                Some(Self::MlDsa44(key.to_vec()))
            }
            _ => None,
        }
    }
}

/// Lets rcgen and rustls sign with fastcrypto: rcgen the cert, rustls the handshake.
#[derive(Clone, Debug)]
pub(crate) struct PqKeyPair(Arc<MLDSA44KeyPair>);

impl PqKeyPair {
    pub(crate) fn ml_dsa_44(seed: &[u8; 32]) -> Self {
        Self(Arc::new(ml_dsa_44_keypair(seed)))
    }
}

impl PublicKeyData for PqKeyPair {
    fn der_bytes(&self) -> &[u8] {
        self.0.public().as_ref()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ML_DSA_44
    }
}

impl rcgen::SigningKey for PqKeyPair {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        Ok(self.0.sign(message).as_ref().to_vec())
    }
}

impl rustls::sign::SigningKey for PqKeyPair {
    fn choose_scheme(&self, offered: &[SignatureScheme]) -> Option<Box<dyn rustls::sign::Signer>> {
        if offered.contains(&SignatureScheme::ML_DSA_44) {
            Some(Box::new(self.clone()))
        } else {
            None
        }
    }

    // Only matters for TLS 1.2, which has no value for ML-DSA. rustls gives its own ML-DSA keys
    // this one too.
    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        rustls::SignatureAlgorithm::Unknown(0)
    }
}

impl rustls::sign::Signer for PqKeyPair {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rustls::Error> {
        Ok(self.0.sign(message).as_ref().to_vec())
    }

    fn scheme(&self) -> SignatureScheme {
        SignatureScheme::ML_DSA_44
    }
}

/// Cert for our separate key. It names no Ed25519 key: a peer takes it for whichever peer has
/// this key on record.
pub(crate) fn generate_auth_cert(
    auth_private_key: &AuthPrivateKey,
    server_name: &str,
) -> CertifiedKey {
    match auth_private_key {
        AuthPrivateKey::MlDsa44(seed) => {
            let key = PqKeyPair::ml_dsa_44(seed);
            let cert = CertificateParams::new(vec![server_name.to_owned()])
                .unwrap()
                .self_signed(&key)
                .unwrap();
            CertifiedKey::new(vec![cert.der().to_owned()], Arc::new(key))
        }
    }
}
