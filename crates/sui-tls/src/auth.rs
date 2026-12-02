// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use aws_lc_rs::signature::{
    ED25519, Ed25519KeyPair, KeyPair as _, ML_DSA_44_SIGNING, PqdsaKeyPair, UnparsedPublicKey,
};
use fastcrypto::ed25519::Ed25519PublicKey;
use fastcrypto::traits::ToFromBytes;
use pkcs8::EncodePrivateKey;
use rcgen::{CertificateParams, PublicKeyData};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use x509_parser::certificate::X509Certificate;
use x509_parser::x509::SubjectPublicKeyInfo;

/// id-Ed25519
const ED25519_OID: &str = "1.3.101.112";
/// id-ml-dsa-44
const ML_DSA_44_OID: &str = "2.16.840.1.101.3.4.3.17";

// TODO: placeholder under the documentation arc (RFC 5612), needs an OID we own before it ships.
pub(crate) const IDENTITY_OID: &[u64] = &[1, 3, 6, 1, 4, 1, 32473, 1];

// Not sui-specific on purpose: a cert for anemo is meant to carry the same endorsement.
const IDENTITY_CONTEXT: &[u8] = b"anemo-peer-identity:";

/// A node's private key to authenticate with that is not its Ed25519 network key. The variant
/// names the signature scheme.
// ML-DSA-44 is the one post-quantum scheme for now. To switch to ML-DSA-65, ML-DSA-87 or
// another scheme, add its variant here and in `AuthPublicKey`, its arms below, and its entry
// in the verifier's lists in `verifier.rs`.
#[derive(Clone)]
pub enum AuthPrivateKey {
    /// Ed25519 private key.
    Ed25519([u8; 32]),
    /// ML-DSA-44 (FIPS 204) seed.
    MlDsa44([u8; 32]),
}

// Keeps the key out of logs.
impl std::fmt::Debug for AuthPrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ed25519(_) => f.write_str("Ed25519(..)"),
            Self::MlDsa44(_) => f.write_str("MlDsa44(..)"),
        }
    }
}

/// The public key of an [`AuthPrivateKey`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthPublicKey {
    /// Ed25519 public key.
    Ed25519([u8; 32]),
    /// ML-DSA-44 (FIPS 204) public key, the raw 1312 bytes.
    MlDsa44(Vec<u8>),
}

impl AuthPrivateKey {
    pub fn public_key(&self) -> AuthPublicKey {
        match self {
            Self::Ed25519(private_key) => {
                let keypair = Ed25519KeyPair::from_seed_unchecked(private_key).unwrap();
                AuthPublicKey::Ed25519(keypair.public_key().as_ref().try_into().unwrap())
            }
            Self::MlDsa44(seed) => {
                AuthPublicKey::MlDsa44(ml_dsa_44_keypair(seed).public_key().as_ref().to_vec())
            }
        }
    }

    /// What a peer has to list in the handshake to be shown this key's cert.
    pub(crate) fn scheme(&self) -> rustls::SignatureScheme {
        match self {
            Self::Ed25519(_) => rustls::SignatureScheme::ED25519,
            Self::MlDsa44(_) => rustls::SignatureScheme::ML_DSA_44,
        }
    }
}

// The 32 bytes are the FIPS 204 seed, so other tools get the same key from them.
fn ml_dsa_44_keypair(seed: &[u8; 32]) -> PqdsaKeyPair {
    PqdsaKeyPair::from_seed(&ML_DSA_44_SIGNING, seed).unwrap()
}

impl AuthPublicKey {
    /// The key of a cert, if it is of a scheme we take for a separate key.
    pub(crate) fn from_spki(spki: &SubjectPublicKeyInfo) -> Option<Self> {
        let key = spki.subject_public_key.data.as_ref();
        match spki.algorithm.algorithm.to_id_string().as_str() {
            ED25519_OID => Some(Self::Ed25519(key.try_into().ok()?)),
            ML_DSA_44_OID => Some(Self::MlDsa44(key.to_vec())),
            _ => None,
        }
    }
}

/// The Ed25519 key the way rcgen signs a cert with it.
pub(crate) fn ed25519_keypair(private_key: &[u8; 32]) -> rcgen::KeyPair {
    let pkcs8 = ed25519::KeypairBytes {
        secret_key: *private_key,
        public_key: None,
    }
    .to_pkcs8_der()
    .unwrap();
    let key_der = PrivateKeyDer::Pkcs8(pkcs8.as_bytes().to_vec().into());
    rcgen::KeyPair::from_der_and_sign_algo(&key_der, &rcgen::PKCS_ED25519).unwrap()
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

/// Cert for our separate key. The extension ties that key to the Ed25519 network key, so a
/// peer reads the same Ed25519 key from either cert.
pub(crate) fn generate_auth_cert(
    private_key: &[u8; 32],
    auth_private_key: &AuthPrivateKey,
    server_name: &str,
) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    match auth_private_key {
        AuthPrivateKey::Ed25519(auth_private_key) => {
            let keypair = ed25519_keypair(auth_private_key);
            let key_der = PrivateKeyDer::Pkcs8(keypair.serialize_der().into());
            (endorsed_cert(private_key, &keypair, server_name), key_der)
        }
        AuthPrivateKey::MlDsa44(seed) => {
            let keypair = PqKeyPair::ml_dsa_44(seed);
            let pkcs8 = keypair.0.to_pkcs8v1().unwrap();
            let key_der = PrivateKeyDer::Pkcs8(pkcs8.as_ref().to_vec().into());
            (endorsed_cert(private_key, &keypair, server_name), key_der)
        }
    }
}

/// Self-signed cert for `keypair` that carries the network key's signature over it.
fn endorsed_cert(
    private_key: &[u8; 32],
    keypair: &impl rcgen::SigningKey,
    server_name: &str,
) -> CertificateDer<'static> {
    let mut params = CertificateParams::new(vec![server_name.to_owned()]).unwrap();
    params
        .custom_extensions
        .push(rcgen::CustomExtension::from_oid_content(
            IDENTITY_OID,
            identity_extension(private_key, &keypair.subject_public_key_info()),
        ));
    params.self_signed(keypair).unwrap().der().to_owned()
}

/// What the cert of a separate key carries so a peer still learns our Ed25519 key: that key
/// and its signature over the cert's key, as one DER OCTET STRING.
pub(crate) fn identity_extension(private_key: &[u8; 32], spki: &[u8]) -> Vec<u8> {
    let ed25519 = Ed25519KeyPair::from_seed_unchecked(private_key).unwrap();

    let mut extension = vec![0x04, 96];
    extension.extend_from_slice(ed25519.public_key().as_ref());
    extension.extend_from_slice(ed25519.sign(&endorsed_message(spki)).as_ref());
    extension
}

/// The signature is over the SubjectPublicKeyInfo and not the bare key, so it also names the
/// scheme the key is for.
fn endorsed_message(spki: &[u8]) -> Vec<u8> {
    [IDENTITY_CONTEXT, spki].concat()
}

/// A cert with the identity extension is for a separate key, and the key it stands for is the
/// Ed25519 key that signed for the cert's key there. `None` for a cert without the extension.
/// Without the signature check a cert could claim any Ed25519 key.
pub(crate) fn separate_key_identity(
    cert: &X509Certificate,
) -> Result<Option<(Ed25519PublicKey, AuthPublicKey)>, rustls::Error> {
    let invalid = |why: &str| rustls::Error::General(format!("invalid identity: {why}"));

    let oid = x509_parser::asn1_rs::Oid::from(IDENTITY_OID).unwrap();
    let Some(extension) = cert
        .get_extension_unique(&oid)
        .map_err(|_| invalid("more than one identity extension"))?
    else {
        return Ok(None);
    };
    let [0x04, 96, endorsement @ ..] = extension.value else {
        return Err(invalid("malformed identity extension"));
    };
    if endorsement.len() != 96 {
        return Err(invalid("malformed identity extension"));
    }
    let (ed25519_public_key, signature) = endorsement.split_at(32);

    UnparsedPublicKey::new(&ED25519, ed25519_public_key)
        .verify(&endorsed_message(cert.public_key().raw), signature)
        .map_err(|_| invalid("bad ed25519 signature over the certificate's key"))?;

    let auth_public_key = AuthPublicKey::from_spki(cert.public_key())
        .ok_or_else(|| invalid("unsupported key scheme"))?;
    let public_key = Ed25519PublicKey::from_bytes(ed25519_public_key)
        .map_err(|e| rustls::Error::General(format!("invalid ed25519 public key: {e}")))?;
    Ok(Some((public_key, auth_public_key)))
}
