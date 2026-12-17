// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use arc_swap::ArcSwap;
use fastcrypto::ed25519::Ed25519PublicKey;
use fastcrypto::traits::{ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa44::{MLDSA44PublicKey, MLDSA44Signature};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::AlgorithmIdentifier;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::InvalidSignature;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::ServerName;
use rustls::pki_types::SignatureVerificationAlgorithm;
use rustls::pki_types::TrustAnchor;
use rustls::pki_types::UnixTime;
use rustls::pki_types::alg_id;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::auth::AuthPublicKey;

static SUPPORTED_SIG_ALGS: &[&dyn SignatureVerificationAlgorithm] = &[webpki::ring::ED25519];

static SUPPORTED_ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: SUPPORTED_SIG_ALGS,
    mapping: &[(rustls::SignatureScheme::ED25519, SUPPORTED_SIG_ALGS)],
};

/// The above plus ML-DSA-44.
static AUTH_KEY_ALGORITHMS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::ring::ED25519, &MlDsa44Verifier],
    mapping: &[
        (rustls::SignatureScheme::ED25519, SUPPORTED_SIG_ALGS),
        (rustls::SignatureScheme::ML_DSA_44, &[&MlDsa44Verifier]),
    ],
};

/// Lets webpki check certs and handshakes with fastcrypto's ML-DSA-44.
#[derive(Debug)]
pub(crate) struct MlDsa44Verifier;

impl SignatureVerificationAlgorithm for MlDsa44Verifier {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        let public_key = MLDSA44PublicKey::from_bytes(public_key).map_err(|_| InvalidSignature)?;
        let signature = MLDSA44Signature::from_bytes(signature).map_err(|_| InvalidSignature)?;
        public_key
            .verify(message, &signature)
            .map_err(|_| InvalidSignature)
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ML_DSA_44
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ML_DSA_44
    }
}

/// What a verifier lists in the handshake and takes from a peer. A peer only shows the cert of
/// its separate key if the scheme of that key is listed.
fn algorithms(auth_keys: bool) -> &'static WebPkiSupportedAlgorithms {
    if auth_keys {
        &AUTH_KEY_ALGORITHMS
    } else {
        &SUPPORTED_ALGORITHMS
    }
}

/// The Allower trait provides an interface for callers to inject decsions whether
/// to allow a cert to be verified or not.  This does not prform actual cert validation
/// it only acts as a gatekeeper to decide if we should even try.  For example, we may want
/// to filter our actions to well known public keys.
pub trait Allower: std::fmt::Debug + Send + Sync {
    // TODO: change allower interface to use raw key bytes.
    fn allowed(&self, key: &Ed25519PublicKey) -> bool;

    /// The key recorded for this peer next to its Ed25519 one, if any. A peer with one has to
    /// show it. Only asked by a verifier with `auth_keys` on, and only on a full handshake:
    /// rustls does not check the client's cert again when a session is resumed, and a
    /// `TlsOptions` config with `auth_keys` never resumes.
    fn auth_public_key(&self, _key: &Ed25519PublicKey) -> Option<AuthPublicKey> {
        None
    }

    /// The Ed25519 key of the one peer that has `key` on record, or `None` if none or several
    /// do. The cert of a separate key names no Ed25519 key, so this is the peer it stands for.
    /// Asked under the same conditions as `auth_public_key`.
    fn public_key_for(&self, _key: &AuthPublicKey) -> Option<Ed25519PublicKey> {
        None
    }
}

/// AllowAll will allow all public certificates to be validated, it fails open
#[derive(Debug, Clone, Default)]
pub struct AllowAll;

impl Allower for AllowAll {
    fn allowed(&self, _: &Ed25519PublicKey) -> bool {
        true
    }
}

/// AllowPublicKeys restricts keys to those that are found in the member set. non-members will
/// not be allowed.
#[derive(Debug, Clone, Default)]
pub struct AllowPublicKeys {
    inner: Arc<ArcSwap<BTreeSet<Ed25519PublicKey>>>,
    auth_public_keys: Arc<BTreeMap<Ed25519PublicKey, AuthPublicKey>>,
}

impl AllowPublicKeys {
    pub fn new(allowed: BTreeSet<Ed25519PublicKey>) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(allowed)),
            auth_public_keys: Default::default(),
        }
    }

    /// With these keys on record, see [`Allower::auth_public_key`]. `update` leaves them as
    /// they are.
    pub fn with_auth_public_keys(
        mut self,
        auth_public_keys: BTreeMap<Ed25519PublicKey, AuthPublicKey>,
    ) -> Self {
        self.auth_public_keys = Arc::new(auth_public_keys);
        self
    }

    pub fn update(&self, new_allowed: BTreeSet<Ed25519PublicKey>) {
        self.inner.store(Arc::new(new_allowed));
    }
}

impl Allower for AllowPublicKeys {
    fn allowed(&self, key: &Ed25519PublicKey) -> bool {
        self.inner.load().contains(key)
    }

    fn auth_public_key(&self, key: &Ed25519PublicKey) -> Option<AuthPublicKey> {
        self.auth_public_keys.get(key).cloned()
    }

    fn public_key_for(&self, key: &AuthPublicKey) -> Option<Ed25519PublicKey> {
        let mut peers = self
            .auth_public_keys
            .iter()
            .filter(|(_, recorded)| *recorded == key);
        match (peers.next(), peers.next()) {
            (Some((public_key, _)), None) => Some(public_key.clone()),
            _ => None,
        }
    }
}

/// A `rustls::server::ClientCertVerifier` that will ensure that every client provides a valid,
/// expected certificate and that the client's public key is in the validator set.
#[derive(Clone, Debug)]
pub struct ClientCertVerifier<A> {
    allower: A,
    name: String,
    auth_keys: bool,
    auth_keys_only: bool,
}

impl<A> ClientCertVerifier<A> {
    pub fn new(allower: A, name: String) -> Self {
        Self {
            allower,
            name,
            auth_keys: false,
            auth_keys_only: false,
        }
    }

    /// With `on`, takes the cert of a separate key from a client and lists ML-DSA-44 next to
    /// Ed25519 for it.
    pub(crate) fn auth_keys(mut self, on: bool) -> Self {
        self.auth_keys = on;
        self
    }

    /// With `on`, refuses the cert of every client's Ed25519 key. Not used unless `auth_keys`.
    pub(crate) fn auth_keys_only(mut self, on: bool) -> Self {
        self.auth_keys_only = on;
        self
    }
}

impl<A: Allower + 'static> ClientCertVerifier<A> {
    pub fn rustls_server_config(
        self,
        certificates: Vec<CertificateDer<'static>>,
        private_key: PrivateKeyDer<'static>,
    ) -> Result<rustls::ServerConfig, rustls::Error> {
        let mut config = rustls::ServerConfig::builder_with_provider(crate::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(std::sync::Arc::new(self))
            .with_single_cert(certificates, private_key)?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        Ok(config)
    }
}

impl<A: Allower> rustls::server::danger::ClientCertVerifier for ClientCertVerifier<A> {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        // Since we're relying on self-signed certificates and not on CAs, continue the handshake
        // without passing a list of CA DNs
        &[]
    }

    // Verifies this is a valid ed25519 self-signed certificate, or an ML-DSA-44 one with `auth_keys`
    // 1. we prepare arguments for webpki's certificate verification (following the rustls implementation)
    //    placing the public key at the root of the certificate chain (as it should be for a self-signed certificate)
    // 2. we call webpki's certificate verification
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer,
        intermediates: &[CertificateDer],
        now: UnixTime,
    ) -> Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
        // Step 1: Check this matches the key we expect
        let public_key = match cert_key(end_entity, self.auth_keys)? {
            CertKey::Ed25519(_) if self.auth_keys && self.auth_keys_only => {
                return Err(ed25519_refused());
            }
            // A peer with a recorded key has to show it, or its Ed25519 key alone would still
            // get it in.
            CertKey::Ed25519(public_key)
                if self.auth_keys && self.allower.auth_public_key(&public_key).is_some() =>
            {
                return Err(not_the_recorded_key());
            }
            CertKey::Ed25519(public_key) => public_key,
            CertKey::Auth(key) => self
                .allower
                .public_key_for(&key)
                .ok_or_else(not_the_recorded_key)?,
        };
        if !self.allower.allowed(&public_key) {
            return Err(rustls::Error::General(format!(
                "invalid certificate: {:?} is not in the validator set",
                public_key,
            )));
        }

        // Step 2: verify the certificate signature and server name with webpki.
        verify_self_signed_cert(
            end_entity,
            intermediates,
            webpki::KeyUsage::client_auth(),
            &self.name,
            now,
            algorithms(self.auth_keys).all,
        )
        .map(|_| rustls::server::danger::ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms(self.auth_keys))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms(self.auth_keys))
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        algorithms(self.auth_keys).supported_schemes()
    }
}

/// A `rustls::client::ServerCertVerifier` that ensures the client only connects with the
/// expected server.
#[derive(Clone, Debug)]
pub struct ServerCertVerifier {
    public_key: Ed25519PublicKey,
    name: String,
    auth_keys: bool,
    auth_keys_only: bool,
    /// Recorded for the server. If set, the server has to show it.
    auth_public_key: Option<AuthPublicKey>,
}

impl ServerCertVerifier {
    pub fn new(public_key: Ed25519PublicKey, name: String) -> Self {
        Self {
            public_key,
            name,
            auth_keys: false,
            auth_keys_only: false,
            auth_public_key: None,
        }
    }

    /// With `on`, takes the cert of a separate key from the server and lists ML-DSA-44 next to
    /// Ed25519 for it. `recorded` is the key recorded for the server next to its Ed25519 one,
    /// if any. Not used unless `on`.
    pub(crate) fn auth_keys(mut self, on: bool, recorded: Option<AuthPublicKey>) -> Self {
        self.auth_keys = on;
        self.auth_public_key = recorded.filter(|_| on);
        self
    }

    /// With `on`, refuses the cert of the server's Ed25519 key. Not used unless `auth_keys`.
    pub(crate) fn auth_keys_only(mut self, on: bool) -> Self {
        self.auth_keys_only = on;
        self
    }

    pub fn rustls_client_config_with_client_auth(
        self,
        certificates: Vec<CertificateDer<'static>>,
        private_key: PrivateKeyDer<'static>,
    ) -> Result<rustls::ClientConfig, rustls::Error> {
        rustls::ClientConfig::builder_with_provider(crate::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(self))
            .with_client_auth_cert(certificates, private_key)
    }

    pub fn rustls_client_config_with_no_client_auth(
        self,
    ) -> Result<rustls::ClientConfig, rustls::Error> {
        Ok(
            rustls::ClientConfig::builder_with_provider(crate::provider())
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(self))
                .with_no_client_auth(),
        )
    }
}

impl rustls::client::danger::ServerCertVerifier for ServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let shown = match cert_key(end_entity, self.auth_keys)? {
            CertKey::Ed25519(_) if self.auth_keys && self.auth_keys_only => {
                return Err(ed25519_refused());
            }
            CertKey::Ed25519(public_key) if public_key != self.public_key => {
                return Err(rustls::Error::General(format!(
                    "invalid certificate: {:?} is not the expected server public key",
                    public_key,
                )));
            }
            CertKey::Ed25519(_) => None,
            CertKey::Auth(key) => Some(key),
        };
        // A server with a recorded key has to show it, and the cert of a separate key only
        // stands for the server if its key is the one recorded for it.
        if shown != self.auth_public_key {
            return Err(not_the_recorded_key());
        }

        verify_self_signed_cert(
            end_entity,
            intermediates,
            webpki::KeyUsage::server_auth(),
            &self.name,
            now,
            algorithms(self.auth_keys).all,
        )
        .map(|_| rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms(self.auth_keys))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms(self.auth_keys))
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        algorithms(self.auth_keys).supported_schemes()
    }
}

// Verifies this is a valid self-signed certificate signed with one of `supported_sig_algs`
// 1. we prepare arguments for webpki's certificate verification (following the rustls implementation)
//    placing the public key at the root of the certificate chain (as it should be for a self-signed certificate)
// 2. we call webpki's certificate verification
fn verify_self_signed_cert(
    end_entity: &CertificateDer,
    intermediates: &[CertificateDer],
    usage: webpki::KeyUsage,
    name: &str,
    now: UnixTime,
    supported_sig_algs: &[&dyn SignatureVerificationAlgorithm],
) -> Result<(), rustls::Error> {
    // Check we're receiving correctly signed data with the expected key
    // Step 1: prepare arguments
    let (cert, chain, trustroots) = prepare_for_self_signed(end_entity, intermediates)?;

    // Step 2: call verification from webpki
    let verified_cert = cert
        .verify_for_usage(
            supported_sig_algs,
            &trustroots,
            chain,
            now,
            usage,
            None,
            None,
        )
        .map_err(pki_error)?;

    // Ensure the cert is valid for the network name
    let subject_name =
        ServerName::try_from(name).map_err(|_| rustls::Error::UnsupportedNameType)?;
    verified_cert
        .end_entity()
        .verify_is_valid_for_subject_name(&subject_name)
        .map_err(pki_error)
}

type CertChainAndRoots<'a> = (
    webpki::EndEntityCert<'a>,
    &'a [CertificateDer<'a>],
    Vec<TrustAnchor<'a>>,
);

// This prepares arguments for webpki, including a trust anchor which is the end entity of the certificate
// (which embodies a self-signed certificate by definition)
fn prepare_for_self_signed<'a>(
    end_entity: &'a CertificateDer,
    intermediates: &'a [CertificateDer],
) -> Result<CertChainAndRoots<'a>, rustls::Error> {
    // EE cert must appear first.
    let cert = webpki::EndEntityCert::try_from(end_entity).map_err(pki_error)?;

    // reinterpret the certificate as a root, materializing the self-signed policy
    let root = webpki::anchor_from_trusted_cert(end_entity).map_err(pki_error)?;

    Ok((cert, intermediates, vec![root]))
}

fn pki_error(error: webpki::Error) -> rustls::Error {
    use webpki::Error::*;
    match error {
        BadDer | BadDerTime => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        }
        InvalidSignatureForPublicKey
        | UnsupportedSignatureAlgorithmContext(_)
        | UnsupportedSignatureAlgorithmForPublicKeyContext(_) => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature)
        }
        CertNotValidForName(_) => {
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName)
        }
        e => rustls::Error::General(format!("invalid peer certificate: {e}")),
    }
}

fn not_the_recorded_key() -> rustls::Error {
    rustls::Error::General("invalid certificate: not the key recorded for this peer".into())
}

fn ed25519_refused() -> rustls::Error {
    rustls::Error::General("invalid certificate: only the cert of a key on record is taken".into())
}

/// Extracts the public key from a certificate. A cert of a separate key names no Ed25519 key,
/// see [`public_key_from_certificate_with`].
pub fn public_key_from_certificate(
    certificate: &CertificateDer,
) -> Result<Ed25519PublicKey, rustls::Error> {
    public_key_from_certificate_with(certificate, &AllowAll)
}

/// Extracts the public key from a certificate. For the cert of a separate key that is the
/// Ed25519 key of the peer `allower` has that key on record for.
///
/// Only for a cert one of the verifiers here took in a handshake: the cert's own signature is
/// not checked.
pub fn public_key_from_certificate_with(
    certificate: &CertificateDer,
    allower: &impl Allower,
) -> Result<Ed25519PublicKey, rustls::Error> {
    match cert_key(certificate, true)? {
        CertKey::Ed25519(public_key) => Ok(public_key),
        CertKey::Auth(key) => allower
            .public_key_for(&key)
            .ok_or_else(not_the_recorded_key),
    }
}

/// The key of a peer's cert.
#[derive(Debug, PartialEq)]
pub(crate) enum CertKey {
    /// Its Ed25519 network key.
    Ed25519(Ed25519PublicKey),
    /// A separate key. The cert names no Ed25519 key, so it stands for the one peer that has
    /// this key on record.
    Auth(AuthPublicKey),
}

/// The cert of a separate key only passes with `auth_keys`.
pub(crate) fn cert_key(
    certificate: &CertificateDer,
    auth_keys: bool,
) -> Result<CertKey, rustls::Error> {
    use x509_parser::{certificate::X509Certificate, prelude::FromDer};

    let cert = X509Certificate::from_der(certificate.as_ref())
        .map_err(|e| rustls::Error::General(e.to_string()))?;
    let spki = cert.1.public_key();
    if let Some(auth_public_key) = AuthPublicKey::from_spki(spki) {
        if !auth_keys {
            return Err(rustls::Error::General(
                "invalid certificate: not for the Ed25519 key".into(),
            ));
        }
        return Ok(CertKey::Auth(auth_public_key));
    }
    let public_key_bytes =
        <ed25519::pkcs8::PublicKeyBytes as pkcs8::DecodePublicKey>::from_public_key_der(spki.raw)
            .map_err(|e| rustls::Error::General(format!("invalid ed25519 public key: {e}")))?;

    let public_key = Ed25519PublicKey::from_bytes(public_key_bytes.as_ref())
        .map_err(|e| rustls::Error::General(format!("invalid ed25519 public key: {e}")))?;
    Ok(CertKey::Ed25519(public_key))
}
