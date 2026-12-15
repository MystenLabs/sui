// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use aws_lc_rs::signature::{KeyPair as _, ML_DSA_44_SIGNING, PqdsaKeyPair};
use rcgen::{CertificateParams, PublicKeyData};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use x509_parser::x509::SubjectPublicKeyInfo;

/// id-ml-dsa-44
const ML_DSA_44_OID: &str = "2.16.840.1.101.3.4.3.17";

/// A node's private key to authenticate with that is not its Ed25519 network key. The variant
/// names the signature scheme.
// ML-DSA-44 is the one scheme for now. To switch to ML-DSA-65, ML-DSA-87 or another scheme, add
// its variant here and in `AuthPublicKey`, its arms below, and its entry in the verifier's lists
// in `verifier.rs`. The validator registry accepts ML-DSA-44 keys only, for every role: add the
// scheme to `sui_types::sui_system_state::validator_pq_pubkey::ValidatorPqPublicKey` too. Not
// Ed25519 though: a verifier reads the key of an Ed25519 cert as the network key.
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
                AuthPublicKey::MlDsa44(ml_dsa_44_keypair(seed).public_key().as_ref().to_vec())
            }
        }
    }

    /// What a peer has to list in the handshake to be shown this key's cert.
    pub(crate) fn scheme(&self) -> rustls::SignatureScheme {
        match self {
            Self::MlDsa44(_) => rustls::SignatureScheme::ML_DSA_44,
        }
    }
}

// The 32 bytes are the FIPS 204 seed, so other tools get the same key from them.
// TODO: use fastcrypto-pq's ML-DSA-44 (MystenLabs/fastcrypto#1197) here once Sui's fastcrypto
// rev has it. The bump is a separate PR.
fn ml_dsa_44_keypair(seed: &[u8; 32]) -> PqdsaKeyPair {
    PqdsaKeyPair::from_seed(&ML_DSA_44_SIGNING, seed).unwrap()
}

impl AuthPublicKey {
    /// The key of a cert, if it is of a scheme we take for a separate key.
    pub(crate) fn from_spki(spki: &SubjectPublicKeyInfo) -> Option<Self> {
        let key = spki.subject_public_key.data.as_ref();
        match spki.algorithm.algorithm.to_id_string().as_str() {
            // Raw key only, aws-lc takes a whole SPKI here too and one key would get two encodings.
            ML_DSA_44_OID if key.len() == 1312 => Some(Self::MlDsa44(key.to_vec())),
            _ => None,
        }
    }
}

/// rcgen 0.14.10 can't load an ML-DSA key (`from_der_and_sign_algo` panics on it), so it signs
/// the cert through ours.
pub(crate) struct PqKeyPair(PqdsaKeyPair, &'static rcgen::SignatureAlgorithm);

impl PqKeyPair {
    pub(crate) fn ml_dsa_44(seed: &[u8; 32]) -> Self {
        Self(ml_dsa_44_keypair(seed), &rcgen::PKCS_ML_DSA_44)
    }
}

impl PublicKeyData for PqKeyPair {
    fn der_bytes(&self) -> &[u8] {
        self.0.public_key().as_ref()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        self.1
    }
}

impl rcgen::SigningKey for PqKeyPair {
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut signature = vec![0; self.0.algorithm().signature_len()];
        let len = self
            .0
            .sign(message, &mut signature)
            .map_err(|_| rcgen::Error::RingUnspecified)?;
        signature.truncate(len);
        Ok(signature)
    }
}

/// Cert for our separate key. It names no Ed25519 key: a peer takes it for whichever peer has
/// this key on record.
pub(crate) fn generate_auth_cert(
    auth_private_key: &AuthPrivateKey,
    server_name: &str,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    match auth_private_key {
        AuthPrivateKey::MlDsa44(seed) => {
            let keypair = PqKeyPair::ml_dsa_44(seed);
            let pkcs8 = keypair.0.to_pkcs8v1().unwrap();
            let key_der = PrivateKeyDer::Pkcs8(pkcs8.as_ref().to_vec().into());
            let cert = CertificateParams::new(vec![server_name.to_owned()])
                .unwrap()
                .self_signed(&keypair)
                .unwrap();
            (cert.der().to_owned(), key_der)
        }
    }
}
