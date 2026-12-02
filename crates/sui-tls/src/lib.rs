// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

mod acceptor;
mod auth;
mod certgen;
mod verifier;

use std::sync::Arc;

pub use acceptor::{TlsAcceptor, TlsConnectionInfo};
pub use auth::{AuthPrivateKey, AuthPublicKey};
pub use certgen::SelfSignedCertificate;
use rustls::ClientConfig;
use rustls::SignatureScheme;
use rustls::crypto::CryptoProvider;
use rustls::sign::CertifiedKey;
pub use verifier::{
    AllowAll, AllowPublicKeys, Allower, ClientCertVerifier, ServerCertVerifier,
    public_key_from_certificate,
};

pub use rustls;

use fastcrypto::ed25519::{Ed25519PrivateKey, Ed25519PublicKey};
use tokio_rustls::rustls::ServerConfig;

pub const SUI_VALIDATOR_SERVER_NAME: &str = "sui";

pub fn create_rustls_server_config(
    private_key: Ed25519PrivateKey,
    server_name: String,
) -> ServerConfig {
    // TODO: refactor to use key bytes
    let self_signed_cert = SelfSignedCertificate::new(private_key, server_name.as_str());
    let tls_cert = self_signed_cert.rustls_certificate();
    let tls_private_key = self_signed_cert.rustls_private_key();
    let mut tls_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e))
    .with_no_client_auth()
    .with_single_cert(vec![tls_cert], tls_private_key)
    .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e));
    tls_config.alpn_protocols = vec![b"h2".to_vec()];
    tls_config
}

/// Create a TLS server config which requires mTLS, eg the client to also provide a cert and be
/// verified by the server based on the provided policy
pub fn create_rustls_server_config_with_client_verifier<A: Allower + 'static>(
    private_key: Ed25519PrivateKey,
    server_name: String,
    allower: A,
) -> ServerConfig {
    let verifier = ClientCertVerifier::new(allower, server_name.clone());
    // TODO: refactor to use key bytes
    let self_signed_cert = SelfSignedCertificate::new(private_key, server_name.as_str());
    let tls_cert = self_signed_cert.rustls_certificate();
    let tls_private_key = self_signed_cert.rustls_private_key();
    let mut tls_config = verifier
        .rustls_server_config(vec![tls_cert], tls_private_key)
        .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e));
    tls_config.alpn_protocols = vec![b"h2".to_vec()];
    tls_config
}

pub fn create_rustls_client_config(
    target_public_key: Ed25519PublicKey,
    server_name: String,
    client_key: Option<Ed25519PrivateKey>, // optional self-signed cert for client verification
) -> ClientConfig {
    let tls_config = ServerCertVerifier::new(target_public_key, server_name.clone());
    if let Some(private_key) = client_key {
        let self_signed_cert = SelfSignedCertificate::new(private_key, server_name.as_str());
        let tls_cert = self_signed_cert.rustls_certificate();
        let tls_private_key = self_signed_cert.rustls_private_key();
        tls_config.rustls_client_config_with_client_auth(vec![tls_cert], tls_private_key)
    } else {
        tls_config.rustls_client_config_with_no_client_auth()
    }
    .unwrap_or_else(|e| panic!("Failed to create TLS client config: {e:?}"))
}

/// Settings of a TLS config. With the default, each method returns what its `create_rustls_*`
/// function returns, unless `client_config` is given a recorded key.
///
/// Any other config never resumes a session: a resumed handshake skips the cert checks, so a
/// recorded key that changed would go unseen.
#[derive(Clone, Debug, Default)]
pub struct TlsOptions {
    /// Offer X25519MLKEM768 ahead of the classical groups.
    pub pq_key_exchange: bool,
    /// Take the cert of a key that is not the peer's Ed25519 one, if that key signs for it.
    pub auth_keys: bool,
    /// Our key of that kind. Its cert goes to peers that list the scheme. Not used unless
    /// `auth_keys`.
    pub auth_private_key: Option<AuthPrivateKey>,
}

impl TlsOptions {
    /// Either part needs aws-lc-rs: ring has no X25519MLKEM768 and no ML-DSA.
    fn any_on(&self) -> bool {
        self.pq_key_exchange || self.auth_keys
    }

    pub fn server_config(
        &self,
        private_key: Ed25519PrivateKey,
        server_name: String,
    ) -> ServerConfig {
        if !self.any_on() {
            return create_rustls_server_config(private_key, server_name);
        }

        let provider = self.provider();
        let certs = self.certified_keys(private_key, &server_name, &provider);
        let mut tls_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e))
            .with_no_client_auth()
            .with_cert_resolver(certs);
        tls_config.alpn_protocols = vec![b"h2".to_vec()];
        tls_config.send_tls13_tickets = 0;
        tls_config
    }

    /// A server config which requires mTLS, like
    /// [`create_rustls_server_config_with_client_verifier`].
    pub fn server_config_with_client_verifier<A: Allower + 'static>(
        &self,
        private_key: Ed25519PrivateKey,
        server_name: String,
        allower: A,
    ) -> ServerConfig {
        if !self.any_on() {
            return create_rustls_server_config_with_client_verifier(
                private_key,
                server_name,
                allower,
            );
        }

        let verifier =
            ClientCertVerifier::new(allower, server_name.clone()).auth_keys(self.auth_keys);
        let provider = self.provider();
        let certs = self.certified_keys(private_key, &server_name, &provider);
        let mut tls_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e))
            .with_client_cert_verifier(Arc::new(verifier))
            .with_cert_resolver(certs);
        tls_config.alpn_protocols = vec![b"h2".to_vec()];
        tls_config.send_tls13_tickets = 0;
        tls_config
    }

    /// `target_auth_public_key` is the key recorded for the target next to its Ed25519 one, if
    /// any. A target with one has to show it.
    pub fn client_config(
        &self,
        target_public_key: Ed25519PublicKey,
        target_auth_public_key: Option<AuthPublicKey>,
        server_name: String,
        client_key: Option<Ed25519PrivateKey>, // optional self-signed cert for client verification
    ) -> ClientConfig {
        // `create_rustls_client_config` takes no recorded key.
        if !self.any_on() && target_auth_public_key.is_none() {
            return create_rustls_client_config(target_public_key, server_name, client_key);
        }

        let verifier = ServerCertVerifier::new(target_public_key, server_name.clone())
            .auth_keys(self.auth_keys, target_auth_public_key);
        let provider = self.provider();
        let tls_config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap_or_else(|e| panic!("Failed to create TLS client config: {e:?}"))
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier));
        let mut tls_config = if let Some(private_key) = client_key {
            let certs = self.certified_keys(private_key, &server_name, &provider);
            tls_config.with_client_cert_resolver(certs)
        } else {
            tls_config.with_no_client_auth()
        };
        // Also for a server that hands out tickets, like one built by `create_rustls_*`.
        tls_config.resumption = rustls::client::Resumption::disabled();
        tls_config
    }

    /// The aws-lc-rs default groups change with rustls' `prefer-post-quantum` feature, so set
    /// ours.
    fn provider(&self) -> Arc<CryptoProvider> {
        use rustls::crypto::aws_lc_rs::{default_provider, kx_group};

        let mut groups = vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];
        if self.pq_key_exchange {
            groups.insert(0, kx_group::X25519MLKEM768);
        }

        let mut provider = default_provider();
        provider.kx_groups = groups;
        Arc::new(provider)
    }

    fn certified_keys(
        &self,
        private_key: Ed25519PrivateKey,
        server_name: &str,
        provider: &CryptoProvider,
    ) -> Arc<CertifiedKeys> {
        let certified_key = |cert, key_der| {
            let key = provider
                .key_provider
                .load_private_key(key_der)
                .unwrap_or_else(|e| panic!("Failed to load TLS private key: {e:?}"));
            Arc::new(CertifiedKey::new(vec![cert], key))
        };

        let auth = match &self.auth_private_key {
            Some(auth_private_key) if self.auth_keys => {
                let (cert, key_der) = auth::generate_auth_cert(
                    &private_key.0.to_bytes(),
                    auth_private_key,
                    server_name,
                );
                Some((auth_private_key.scheme(), certified_key(cert, key_der)))
            }
            _ => None,
        };
        let self_signed_cert = SelfSignedCertificate::new(private_key, server_name);
        Arc::new(CertifiedKeys {
            ed25519: certified_key(
                self_signed_cert.rustls_certificate(),
                self_signed_cert.rustls_private_key(),
            ),
            auth,
        })
    }
}

/// Our certs for one config. Both stand for the same Ed25519 key.
#[derive(Debug)]
struct CertifiedKeys {
    ed25519: Arc<CertifiedKey>,
    /// The cert of our separate key, with the scheme a peer has to list to be shown it. A peer
    /// that does not list it gets the one above.
    auth: Option<(SignatureScheme, Arc<CertifiedKey>)>,
}

impl CertifiedKeys {
    /// Picks by the peer's signature schemes and never by SNI, which rustls only sends when
    /// it dials a DNS name.
    fn pick(&self, sigschemes: &[SignatureScheme]) -> Arc<CertifiedKey> {
        match &self.auth {
            Some((scheme, auth)) if sigschemes.contains(scheme) => auth.clone(),
            _ => self.ed25519.clone(),
        }
    }
}

impl rustls::server::ResolvesServerCert for CertifiedKeys {
    fn resolve(&self, client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.pick(client_hello.signature_schemes()))
    }
}

impl rustls::client::ResolvesClientCert for CertifiedKeys {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        sigschemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        Some(self.pick(sigschemes))
    }

    fn has_certs(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use super::*;
    use fastcrypto::ed25519::Ed25519KeyPair;
    use fastcrypto::traits::KeyPair;
    use fastcrypto::traits::ToFromBytes;
    use rand::RngCore;
    use rcgen::PublicKeyData;
    use rustls::HandshakeKind;
    use rustls::NamedGroup;
    use rustls::client::danger::ServerCertVerifier as _;
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::ServerName;
    use rustls::pki_types::UnixTime;
    use rustls::server::danger::ClientCertVerifier as _;
    use x509_parser::certificate::X509Certificate;
    use x509_parser::prelude::FromDer;

    #[test]
    fn verify_allowall() {
        let mut rng = rand::thread_rng();
        let allowed = Ed25519KeyPair::generate(&mut rng);
        let disallowed = Ed25519KeyPair::generate(&mut rng);
        let random_cert_bob =
            SelfSignedCertificate::new(allowed.private(), SUI_VALIDATOR_SERVER_NAME);
        let random_cert_alice =
            SelfSignedCertificate::new(disallowed.private(), SUI_VALIDATOR_SERVER_NAME);

        let verifier = ClientCertVerifier::new(AllowAll, SUI_VALIDATOR_SERVER_NAME.to_string());

        // The bob passes validation
        verifier
            .verify_client_cert(&random_cert_bob.rustls_certificate(), &[], UnixTime::now())
            .unwrap();

        // The alice passes validation
        verifier
            .verify_client_cert(
                &random_cert_alice.rustls_certificate(),
                &[],
                UnixTime::now(),
            )
            .unwrap();
    }

    #[test]
    fn verify_server_cert() {
        let mut rng = rand::thread_rng();
        let allowed = Ed25519KeyPair::generate(&mut rng);
        let disallowed = Ed25519KeyPair::generate(&mut rng);
        let allowed_public_key = allowed.public().to_owned();
        let random_cert_bob =
            SelfSignedCertificate::new(allowed.private(), SUI_VALIDATOR_SERVER_NAME);
        let random_cert_alice =
            SelfSignedCertificate::new(disallowed.private(), SUI_VALIDATOR_SERVER_NAME);

        let verifier =
            ServerCertVerifier::new(allowed_public_key, SUI_VALIDATOR_SERVER_NAME.to_string());

        // The bob passes validation
        verifier
            .verify_server_cert(
                &random_cert_bob.rustls_certificate(),
                &[],
                &ServerName::try_from("example.com").unwrap(),
                &[],
                UnixTime::now(),
            )
            .unwrap();

        // The alice does not pass validation
        let err = verifier
            .verify_server_cert(
                &random_cert_alice.rustls_certificate(),
                &[],
                &ServerName::try_from("example.com").unwrap(),
                &[],
                UnixTime::now(),
            )
            .unwrap_err();
        assert!(
            matches!(err, rustls::Error::General(_)),
            "Actual error: {err:?}"
        );
    }

    #[test]
    fn verify_hashset() {
        let mut rng = rand::thread_rng();
        let allowed = Ed25519KeyPair::generate(&mut rng);
        let disallowed = Ed25519KeyPair::generate(&mut rng);

        let allowed_public_keys = BTreeSet::from([allowed.public().to_owned()]);
        let allowed_cert = SelfSignedCertificate::new(allowed.private(), SUI_VALIDATOR_SERVER_NAME);

        let disallowed_cert =
            SelfSignedCertificate::new(disallowed.private(), SUI_VALIDATOR_SERVER_NAME);

        let allowlist = AllowPublicKeys::new(allowed_public_keys);
        let verifier =
            ClientCertVerifier::new(allowlist.clone(), SUI_VALIDATOR_SERVER_NAME.to_string());

        // The allowed cert passes validation
        verifier
            .verify_client_cert(&allowed_cert.rustls_certificate(), &[], UnixTime::now())
            .unwrap();

        // The disallowed cert fails validation
        let err = verifier
            .verify_client_cert(&disallowed_cert.rustls_certificate(), &[], UnixTime::now())
            .unwrap_err();
        assert!(
            matches!(err, rustls::Error::General(_)),
            "Actual error: {err:?}"
        );

        // After removing the allowed public key from the set it now fails validation
        allowlist.update(BTreeSet::new());
        let err = verifier
            .verify_client_cert(&allowed_cert.rustls_certificate(), &[], UnixTime::now())
            .unwrap_err();
        assert!(
            matches!(err, rustls::Error::General(_)),
            "Actual error: {err:?}"
        );
    }

    #[test]
    fn invalid_server_name() {
        let mut rng = rand::thread_rng();
        let keypair = Ed25519KeyPair::generate(&mut rng);
        let public_key = keypair.public().to_owned();
        let cert = SelfSignedCertificate::new(keypair.private(), "not-sui");

        let allowlist = AllowPublicKeys::new(BTreeSet::from([public_key.clone()]));
        let client_verifier =
            ClientCertVerifier::new(allowlist.clone(), SUI_VALIDATOR_SERVER_NAME.to_string());

        // Allowed public key but the server-name in the cert is not the required "sui"
        let err = client_verifier
            .verify_client_cert(&cert.rustls_certificate(), &[], UnixTime::now())
            .unwrap_err();
        assert_eq!(
            err,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName),
            "Actual error: {err:?}"
        );

        let server_verifier =
            ServerCertVerifier::new(public_key, SUI_VALIDATOR_SERVER_NAME.to_string());

        // Allowed public key but the server-name in the cert is not the required "sui"
        let err = server_verifier
            .verify_server_cert(
                &cert.rustls_certificate(),
                &[],
                &ServerName::try_from("example.com").unwrap(),
                &[],
                UnixTime::now(),
            )
            .unwrap_err();
        assert_eq!(
            err,
            rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForName),
            "Actual error: {err:?}"
        );
    }

    #[tokio::test]
    async fn axum_acceptor() {
        use fastcrypto::ed25519::Ed25519KeyPair;
        use fastcrypto::traits::KeyPair;

        let mut rng = rand::thread_rng();
        let client_keypair = Ed25519KeyPair::generate(&mut rng);
        let client_public_key = client_keypair.public().to_owned();
        let client_certificate =
            SelfSignedCertificate::new(client_keypair.private(), SUI_VALIDATOR_SERVER_NAME);
        let server_keypair = Ed25519KeyPair::generate(&mut rng);
        let server_certificate = SelfSignedCertificate::new(server_keypair.private(), "localhost");

        let client = reqwest::Client::builder()
            .add_root_certificate(server_certificate.reqwest_certificate())
            .identity(client_certificate.reqwest_identity())
            .https_only(true)
            .build()
            .unwrap();

        let allowlist = AllowPublicKeys::new(BTreeSet::new());
        let tls_config =
            ClientCertVerifier::new(allowlist.clone(), SUI_VALIDATOR_SERVER_NAME.to_string())
                .rustls_server_config(
                    vec![server_certificate.rustls_certificate()],
                    server_certificate.rustls_private_key(),
                )
                .unwrap();

        async fn handler(tls_info: axum::Extension<TlsConnectionInfo>) -> String {
            tls_info.public_key().unwrap().to_string()
        }

        let app = axum::Router::new().route("/", axum::routing::get(handler));
        let listener = tokio::net::TcpListener::bind("localhost:0").await.unwrap();
        let server_address = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::new(tls_config);
        let _server = tokio::spawn(async move {
            axum_server::Server::<std::net::SocketAddr>::from_listener(listener)
                .acceptor(acceptor)
                .serve(app.into_make_service())
                .await
                .unwrap()
        });

        let server_url = format!("https://localhost:{}", server_address.port());
        // Client request is rejected because it isn't in the allowlist
        client.get(&server_url).send().await.unwrap_err();

        // Insert the client's public key into the allowlist and verify the request is successful
        allowlist.update(BTreeSet::from([client_public_key.clone()]));

        let res = client.get(&server_url).send().await.unwrap();
        let body = res.text().await.unwrap();
        assert_eq!(client_public_key.to_string(), body);
    }

    fn sha256_hex(data: &[u8]) -> String {
        use fastcrypto::encoding::{Encoding, Hex};
        use fastcrypto::hash::{HashFunction, Sha256};

        Hex::encode(Sha256::digest(data))
    }

    /// The hash is of the cert that rcgen 0.13.1 on ring makes for this key.
    #[test]
    fn ed25519_cert_is_unchanged() {
        let private_key = Ed25519PrivateKey::from_bytes(&[7; 32]).unwrap();
        let cert = SelfSignedCertificate::new(private_key, "sui");
        assert_eq!(
            sha256_hex(&cert.rustls_certificate()),
            "332f79ff32fd184c95000a9a34dc47f521e2657c89ee58129610c04500ab4206"
        );
    }

    /// Peers record this key, so what a private key gives can't change between releases.
    #[test]
    fn auth_public_key_is_stable() {
        use fastcrypto::encoding::{Encoding, Hex};

        let AuthPublicKey::Ed25519(public_key) = AuthPrivateKey::Ed25519([9; 32]).public_key()
        else {
            panic!("not an Ed25519 key");
        };
        assert_eq!(
            Hex::encode(public_key),
            "fd1724385aa0c75b64fb78cd602fa1d991fdebf76b13c58ed702eac835e9f618"
        );

        let AuthPublicKey::MlDsa44(public_key) = AuthPrivateKey::MlDsa44([7; 32]).public_key()
        else {
            panic!("not an ML-DSA-44 key");
        };
        assert_eq!(public_key.len(), 1312);
        assert_eq!(
            sha256_hex(&public_key),
            "86c769d3b468de487eb9a09f242f7fa0b997a07ef4ded49627e7bf9539f28b62"
        );
    }

    /// Peers read our Ed25519 key from this extension, so its bytes can't change between releases.
    #[test]
    fn identity_extension_is_stable() {
        let digest = |auth_private_key| {
            let (cert, _) = auth::generate_auth_cert(&[7; 32], &auth_private_key, "sui");
            let cert = X509Certificate::from_der(&cert).unwrap().1;
            let mut extensions = cert
                .extensions()
                .iter()
                .filter(|extension| extension.oid.to_id_string() == "1.3.6.1.4.1.32473.1");
            let extension = extensions.next().unwrap();
            assert!(extensions.next().is_none());

            assert!(!extension.critical);
            assert_eq!(extension.value.len(), 98);
            sha256_hex(extension.value)
        };

        assert_eq!(
            digest(AuthPrivateKey::Ed25519([9; 32])),
            "fc5ad8c17c62790636b70c0cdd5da1db286ed1f0788271c84f590353e6b4363c"
        );
        assert_eq!(
            digest(AuthPrivateKey::MlDsa44([9; 32])),
            "457a76248b779277b810d4fd51158909fc59dab360c893bb14e1fa570a8b8e8d"
        );
    }

    fn name() -> String {
        SUI_VALIDATOR_SERVER_NAME.to_string()
    }

    fn public_key(private_key: &[u8; 32]) -> Ed25519PublicKey {
        (&Ed25519PrivateKey::from_bytes(private_key).unwrap()).into()
    }

    type Scheme = fn([u8; 32]) -> AuthPrivateKey;

    /// Every scheme a separate key can be of.
    const SCHEMES: [Scheme; 2] = [AuthPrivateKey::Ed25519, AuthPrivateKey::MlDsa44];

    fn options(pq_key_exchange: bool, auth_keys: bool, key: Option<Scheme>) -> TlsOptions {
        let mut seed = [0; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        TlsOptions {
            pq_key_exchange,
            auth_keys,
            auth_private_key: key.map(|scheme| scheme(seed)),
        }
    }

    /// Both parts on, without a key of our own.
    fn both_on() -> TlsOptions {
        options(true, true, None)
    }

    /// Both parts on, with a key of `scheme`.
    fn with_key(scheme: Scheme) -> TlsOptions {
        options(true, true, Some(scheme))
    }

    /// One end of a handshake.
    struct Node {
        private_key: [u8; 32],
        /// `None` is a peer that only has the `create_rustls_*` functions.
        tls: Option<TlsOptions>,
    }

    impl Node {
        fn new(tls: Option<TlsOptions>) -> Self {
            let mut private_key = [0; 32];
            rand::thread_rng().fill_bytes(&mut private_key);
            Self { private_key, tls }
        }

        fn private_key(&self) -> Ed25519PrivateKey {
            Ed25519PrivateKey::from_bytes(&self.private_key).unwrap()
        }

        fn public_key(&self) -> Ed25519PublicKey {
            public_key(&self.private_key)
        }

        fn pq_key_exchange(&self) -> bool {
            self.tls.as_ref().is_some_and(|tls| tls.pq_key_exchange)
        }

        fn auth_keys(&self) -> bool {
            self.tls.as_ref().is_some_and(|tls| tls.auth_keys)
        }

        /// Our separate key, if we have a cert for it.
        fn auth_private_key(&self) -> Option<&AuthPrivateKey> {
            let tls = self.tls.as_ref().filter(|tls| tls.auth_keys)?;
            tls.auth_private_key.as_ref()
        }

        /// The key of the cert we show to a peer that lists its scheme, if we have that cert.
        fn auth_public_key(&self) -> Option<AuthPublicKey> {
            Some(self.auth_private_key()?.public_key())
        }

        /// Every verifier lists Ed25519. The other schemes come with `auth_keys`.
        fn lists(&self, scheme: SignatureScheme) -> bool {
            scheme == SignatureScheme::ED25519 || self.auth_keys()
        }

        fn auth_cert(&self) -> CertificateDer<'static> {
            let auth_private_key = self.tls.as_ref().unwrap().auth_private_key.as_ref();
            let auth_private_key = auth_private_key.unwrap();
            auth::generate_auth_cert(
                &self.private_key,
                auth_private_key,
                SUI_VALIDATOR_SERVER_NAME,
            )
            .0
        }

        fn client(&self, server: &Node) -> Arc<ClientConfig> {
            let (target, key) = (server.public_key(), Some(self.private_key()));
            Arc::new(match &self.tls {
                Some(tls) => tls.client_config(target, None, name(), key),
                None => create_rustls_client_config(target, name(), key),
            })
        }

        /// A server that only takes `client`.
        fn server(&self, client: &Node) -> Arc<ServerConfig> {
            let key = self.private_key();
            let allower = AllowPublicKeys::new(BTreeSet::from([client.public_key()]));
            Arc::new(match &self.tls {
                Some(tls) => tls.server_config_with_client_verifier(key, name(), allower),
                None => create_rustls_server_config_with_client_verifier(key, name(), allower),
            })
        }
    }

    /// What the two ends of a finished handshake saw.
    #[derive(Debug)]
    struct Handshake {
        group: NamedGroup,
        kind: HandshakeKind,
        server_cert: CertificateDer<'static>,
        /// `None` if the server asked for no cert.
        client_cert: Option<CertificateDer<'static>>,
    }

    /// Runs a handshake in memory.
    fn handshake(
        client: &Arc<ClientConfig>,
        server: &Arc<ServerConfig>,
    ) -> Result<Handshake, rustls::Error> {
        let server_name = ServerName::try_from(SUI_VALIDATOR_SERVER_NAME).unwrap();
        let mut client = rustls::ClientConnection::new(client.clone(), server_name)?;
        let mut server = rustls::ServerConnection::new(server.clone())?;

        // Goes on until the client has the tickets, so a later handshake can resume.
        let mut flight = Vec::new();
        while client.wants_write() || server.wants_write() {
            flight.clear();
            while client.wants_write() {
                client.write_tls(&mut flight).unwrap();
            }
            let mut pending = flight.as_slice();
            while !pending.is_empty() {
                server.read_tls(&mut pending).unwrap();
                server.process_new_packets()?;
            }

            flight.clear();
            while server.wants_write() {
                server.write_tls(&mut flight).unwrap();
            }
            let mut pending = flight.as_slice();
            while !pending.is_empty() {
                client.read_tls(&mut pending).unwrap();
                client.process_new_packets()?;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());

        let group = client.negotiated_key_exchange_group().unwrap().name();
        assert_eq!(
            group,
            server.negotiated_key_exchange_group().unwrap().name()
        );
        Ok(Handshake {
            group,
            kind: client.handshake_kind().unwrap(),
            server_cert: client.peer_certificates().unwrap()[0].clone(),
            client_cert: server.peer_certificates().map(|certs| certs[0].clone()),
        })
    }

    /// The key of a cert if it is for a separate one, or `None` for the cert of an Ed25519
    /// network key.
    fn auth_key(cert: &CertificateDer) -> Option<AuthPublicKey> {
        let cert = X509Certificate::from_der(cert).unwrap().1;
        auth::separate_key_identity(&cert)
            .unwrap()
            .map(|(_, key)| key)
    }

    fn not_for_the_ed25519_key() -> rustls::Error {
        rustls::Error::General("invalid certificate: not for the Ed25519 key".into())
    }

    #[test]
    fn flag_off_builds_the_create_rustls_configs() {
        let ring_groups = [
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1,
        ];
        let groups = |provider: &CryptoProvider| -> Vec<NamedGroup> {
            provider.kx_groups.iter().map(|g| g.name()).collect()
        };
        let key_only = options(false, false, Some(AuthPrivateKey::Ed25519));
        let peer = Node::new(Some(both_on()));

        for tls in [TlsOptions::default(), key_only] {
            let node = Node::new(Some(tls));
            let tls = node.tls.as_ref().unwrap();
            let no_client_auth = tls.server_config(node.private_key(), name());
            for provider in [
                no_client_auth.crypto_provider(),
                node.client(&peer).crypto_provider(),
                node.server(&peer).crypto_provider(),
            ] {
                // aws-lc-rs has the same group names, so those don't tell the providers apart.
                assert_eq!(format!("{:?}", provider.key_provider), "Ring");
                assert_eq!(groups(provider), ring_groups);
            }
        }
    }

    /// A side with `None` builds its configs with the `create_rustls_*` functions. The others
    /// have each part on or off, without a key and with one of each scheme.
    #[test]
    fn mixed_pairs_negotiate_what_both_sides_have() {
        let mut kinds = vec![None];
        for pq_key_exchange in [false, true] {
            for auth_keys in [false, true] {
                kinds.push(Some((pq_key_exchange, auth_keys, None)));
                for scheme in SCHEMES {
                    kinds.push(Some((pq_key_exchange, auth_keys, Some(scheme))));
                }
            }
        }
        let node =
            |kind: Option<(bool, bool, Option<Scheme>)>| {
                Node::new(kind.map(|(pq_key_exchange, auth_keys, key)| {
                    options(pq_key_exchange, auth_keys, key)
                }))
            };

        for &client_kind in &kinds {
            for &server_kind in &kinds {
                let (client, server) = (node(client_kind), node(server_kind));
                let pair = format!("{:?} -> {:?}", client.tls, server.tls);
                let seen = handshake(&client.client(&server), &server.server(&client));

                // A side with a separate key shows that cert if the other side lists the scheme.
                let shown = |node: &Node, peer: &Node| {
                    let scheme = node.auth_private_key()?.scheme();
                    node.auth_public_key().filter(|_| peer.lists(scheme))
                };
                let (server_key, client_key) = (shown(&server, &client), shown(&client, &server));

                // Every side lists Ed25519, and one without `auth_keys` does not take the cert
                // of a separate key.
                if (server_key.is_some() && !client.auth_keys())
                    || (client_key.is_some() && !server.auth_keys())
                {
                    assert_eq!(seen.unwrap_err(), not_for_the_ed25519_key(), "{pair}");
                    continue;
                }
                let seen = seen.unwrap();
                let client_cert = seen.client_cert.unwrap();

                let group = if client.pq_key_exchange() && server.pq_key_exchange() {
                    NamedGroup::X25519MLKEM768
                } else {
                    NamedGroup::X25519
                };
                assert_eq!(seen.group, group, "{pair}");
                // No retry: a client with the hybrid group sends an X25519 share next to it.
                assert_eq!(seen.kind, HandshakeKind::Full, "{pair}");

                assert_eq!(auth_key(&seen.server_cert), server_key, "{pair}");
                assert_eq!(auth_key(&client_cert), client_key, "{pair}");

                // Whichever cert was shown, it reads as its owner's Ed25519 key.
                assert_eq!(
                    public_key_from_certificate(&seen.server_cert).unwrap(),
                    server.public_key(),
                    "{pair}"
                );
                assert_eq!(
                    public_key_from_certificate(&client_cert).unwrap(),
                    client.public_key(),
                    "{pair}"
                );
            }
        }
    }

    /// A server with no client auth, as validator gRPC has.
    #[test]
    fn server_without_client_auth_shows_the_cert_of_its_separate_key() {
        for scheme in SCHEMES {
            let server = Node::new(Some(with_key(scheme)));
            let tls = server.tls.as_ref().unwrap();
            let server_config = Arc::new(tls.server_config(server.private_key(), name()));

            let asks = both_on().client_config(server.public_key(), None, name(), None);
            let seen = handshake(&Arc::new(asks), &server_config).unwrap();
            assert_eq!(auth_key(&seen.server_cert), server.auth_public_key());
            assert!(seen.client_cert.is_none());
        }
    }

    /// A client that does not list ML-DSA-44 gets the Ed25519 cert from that server.
    #[test]
    fn ml_dsa_44_cert_is_only_shown_when_asked() {
        let server = Node::new(Some(with_key(AuthPrivateKey::MlDsa44)));
        let tls = server.tls.as_ref().unwrap();
        let server_config = Arc::new(tls.server_config(server.private_key(), name()));

        let key_exchange_only = options(true, false, None);
        for does_not_ask in [
            create_rustls_client_config(server.public_key(), name(), None),
            key_exchange_only.client_config(server.public_key(), None, name(), None),
        ] {
            let seen = handshake(&Arc::new(does_not_ask), &server_config).unwrap();
            assert_eq!(auth_key(&seen.server_cert), None);
            assert!(seen.client_cert.is_none());
        }
    }

    /// A cert self-signed by `key`, with each of `extensions` under the identity extension OID.
    fn cert_with_identity_extensions(
        key: &impl rcgen::SigningKey,
        extensions: Vec<Vec<u8>>,
    ) -> CertificateDer<'static> {
        let mut params = rcgen::CertificateParams::new(vec![name()]).unwrap();
        params.custom_extensions.extend(
            extensions.into_iter().map(|content| {
                rcgen::CustomExtension::from_oid_content(auth::IDENTITY_OID, content)
            }),
        );
        params.self_signed(key).unwrap().der().to_owned()
    }

    fn cert_cannot_claim_another_identity<K: rcgen::SigningKey>(keypair: fn(&[u8; 32]) -> K) {
        let (victim, attacker) = ([1; 32], [2; 32]);
        let (victim_key, attacker_key) = (keypair(&[3; 32]), keypair(&[4; 32]));
        let extension = auth::identity_extension;
        let identity = |extensions| {
            public_key_from_certificate(&cert_with_identity_extensions(&attacker_key, extensions))
        };

        let honest = extension(&attacker, &attacker_key.subject_public_key_info());
        // The victim's own extension, which signs for the victim's key, not this one.
        let replayed = extension(&victim, &victim_key.subject_public_key_info());
        // The attacker's signature with the victim's Ed25519 key swapped in.
        let mut forged = honest.clone();
        forged[2..34].copy_from_slice(&replayed[2..34]);
        // A signature over the bare key, which would not say what scheme the key is for.
        let schemeless = extension(&attacker, attacker_key.der_bytes());
        // The honest one with its last byte cut, and with one byte more.
        let short = honest[..97].to_vec();
        let long = [honest.as_slice(), &[0]].concat();

        assert_eq!(
            identity(vec![honest.clone()]).unwrap(),
            public_key(&attacker)
        );
        let bad_signature = "bad ed25519 signature over the certificate's key";
        for (extensions, why) in [
            (vec![replayed], bad_signature),
            (vec![forged], bad_signature),
            (vec![schemeless], bad_signature),
            (
                vec![honest.clone(), honest],
                "more than one identity extension",
            ),
            (vec![short], "malformed identity extension"),
            (vec![long], "malformed identity extension"),
        ] {
            assert_eq!(
                identity(extensions).unwrap_err(),
                rustls::Error::General(format!("invalid identity: {why}"))
            );
        }
    }

    /// The cert of a separate key only gets an Ed25519 key through that key's signature over
    /// its own key.
    #[test]
    fn separate_key_cert_cannot_claim_another_identity() {
        cert_cannot_claim_another_identity(auth::ed25519_keypair);
        cert_cannot_claim_another_identity(auth::PqKeyPair::ml_dsa_44);
    }

    /// Without the extension a cert stands for its own key, which has to be an Ed25519 one.
    #[test]
    fn cert_without_the_extension_is_for_its_own_key() {
        let ed25519 = auth::ed25519_keypair(&[3; 32]);
        let cert = cert_with_identity_extensions(&ed25519, vec![]);
        assert_eq!(
            public_key_from_certificate(&cert).unwrap(),
            public_key(&[3; 32])
        );

        let p256 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = cert_with_identity_extensions(&p256, vec![]);
        let Err(rustls::Error::General(why)) = public_key_from_certificate(&cert) else {
            panic!("a P-256 cert got an Ed25519 key");
        };
        assert!(why.starts_with("invalid ed25519 public key: "), "{why}");
    }

    /// The network key can only sign for a key of a scheme we know.
    #[test]
    fn separate_key_of_an_unknown_scheme_is_refused() {
        let p256 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let extension = auth::identity_extension(&[1; 32], &p256.subject_public_key_info());
        let cert = cert_with_identity_extensions(&p256, vec![extension]);

        assert_eq!(
            public_key_from_certificate(&cert).unwrap_err(),
            rustls::Error::General("invalid identity: unsupported key scheme".into())
        );
    }

    /// A client verifier and a server verifier, both of which expect `node`.
    fn verifiers(node: &Node) -> (ClientCertVerifier<AllowPublicKeys>, ServerCertVerifier) {
        let allower = AllowPublicKeys::new(BTreeSet::from([node.public_key()]));
        (
            ClientCertVerifier::new(allower, name()),
            ServerCertVerifier::new(node.public_key(), name()),
        )
    }

    fn verify(
        client_verifier: &ClientCertVerifier<AllowPublicKeys>,
        server_verifier: &ServerCertVerifier,
        cert: &CertificateDer,
    ) -> [Result<(), rustls::Error>; 2] {
        let now = UnixTime::now();
        let server_name = ServerName::try_from("example.com").unwrap();
        [
            client_verifier
                .verify_client_cert(cert, &[], now)
                .map(|_| ()),
            server_verifier
                .verify_server_cert(cert, &[], &server_name, &[], now)
                .map(|_| ()),
        ]
    }

    /// `new` alone is what the `create_rustls_*` functions and sui-proxy build their verifiers
    /// with.
    #[test]
    fn verifier_without_auth_keys_refuses_a_separate_key_cert() {
        for scheme in SCHEMES {
            let node = Node::new(Some(with_key(scheme)));
            let (client_verifier, server_verifier) = verifiers(&node);
            let cert = node.auth_cert();

            assert_eq!(
                verify(&client_verifier, &server_verifier, &cert),
                [
                    Err(not_for_the_ed25519_key()),
                    Err(not_for_the_ed25519_key())
                ]
            );

            let client_verifier = client_verifier.auth_keys(true);
            let server_verifier = server_verifier.auth_keys(true, None);
            assert_eq!(
                verify(&client_verifier, &server_verifier, &cert),
                [Ok(()), Ok(())]
            );
        }
    }

    /// The cert of a separate key stands for the Ed25519 key in it, and that key still has to
    /// be the expected one.
    #[test]
    fn separate_key_cert_of_another_node_is_refused() {
        for scheme in SCHEMES {
            let node = Node::new(Some(with_key(scheme)));
            let (client_verifier, server_verifier) = verifiers(&Node::new(None));
            let client_verifier = client_verifier.auth_keys(true);
            let server_verifier = server_verifier.auth_keys(true, None);

            let key = node.public_key();
            let refused = |why| {
                Err(rustls::Error::General(format!(
                    "invalid certificate: {key:?} {why}"
                )))
            };
            assert_eq!(
                verify(&client_verifier, &server_verifier, &node.auth_cert()),
                [
                    refused("is not in the validator set"),
                    refused("is not the expected server public key"),
                ]
            );
        }
    }

    /// The cert is its own trust anchor, and its own signature is still checked.
    #[test]
    fn separate_key_cert_with_a_broken_self_signature_is_refused() {
        for scheme in SCHEMES {
            let node = Node::new(Some(with_key(scheme)));
            let (client_verifier, server_verifier) = verifiers(&node);
            let mut cert = node.auth_cert().to_vec();
            *cert.last_mut().unwrap() ^= 1;

            let client_verifier = client_verifier.auth_keys(true);
            let server_verifier = server_verifier.auth_keys(true, None);
            let bad_signature =
                rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature);
            assert_eq!(
                verify(&client_verifier, &server_verifier, &cert.into()),
                [Err(bad_signature.clone()), Err(bad_signature)]
            );
        }
    }

    /// A cert for `key` that carries the node's signature over that key.
    fn endorsed_cert(node: &Node, key: &impl rcgen::SigningKey, critical: bool) -> Vec<u8> {
        let endorsement =
            auth::identity_extension(&node.private_key, &key.subject_public_key_info());
        let mut extension =
            rcgen::CustomExtension::from_oid_content(auth::IDENTITY_OID, endorsement);
        extension.set_criticality(critical);
        let mut params = rcgen::CertificateParams::new(vec![name()]).unwrap();
        params.custom_extensions.push(extension);
        params.self_signed(key).unwrap().der().to_vec()
    }

    /// What verifiers that expect `node` and take separate keys say to `cert`.
    fn check(node: &Node, cert: Vec<u8>) -> [Result<(), rustls::Error>; 2] {
        let (client_verifier, server_verifier) = verifiers(node);
        let client_verifier = client_verifier.auth_keys(true);
        let server_verifier = server_verifier.auth_keys(true, None);
        verify(&client_verifier, &server_verifier, &cert.into())
    }

    fn cert_with_an_odd_encoding_is_refused(key: &impl rcgen::SigningKey) {
        let node = Node::new(None);
        let refused = |why: &str| {
            let error = rustls::Error::General(format!("invalid peer certificate: {why}"));
            [Err(error.clone()), Err(error)]
        };

        let cert = endorsed_cert(&node, key, false);
        assert_eq!(check(&node, cert.clone()), [Ok(()), Ok(())]);

        let trailing_byte = [cert.as_slice(), &[0]].concat();
        assert_eq!(
            check(&node, trailing_byte),
            refused("TrailingData(Certificate)")
        );

        let critical = endorsed_cert(&node, key, true);
        assert_eq!(
            check(&node, critical),
            refused("UnsupportedCriticalExtension")
        );
    }

    /// The node's Ed25519 key signs for whatever key is in the cert, so the identity check
    /// passes for each of these. webpki is what refuses them.
    #[test]
    fn separate_key_cert_with_an_odd_encoding_is_refused() {
        cert_with_an_odd_encoding_is_refused(&auth::ed25519_keypair(&[5; 32]));
        cert_with_an_odd_encoding_is_refused(&auth::PqKeyPair::ml_dsa_44(&[5; 32]));
    }

    /// An ML-DSA key that leaves the last byte of its public key out of the cert.
    struct ShortKey(auth::PqKeyPair);

    impl rcgen::PublicKeyData for ShortKey {
        fn der_bytes(&self) -> &[u8] {
            let public_key = self.0.der_bytes();
            &public_key[..public_key.len() - 1]
        }

        fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
            self.0.algorithm()
        }
    }

    impl rcgen::SigningKey for ShortKey {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
            self.0.sign(message)
        }
    }

    /// The identity check passes here too, and webpki refuses the key.
    #[test]
    fn ml_dsa_44_cert_with_a_short_key_is_refused() {
        let node = Node::new(None);
        let short_key = ShortKey(auth::PqKeyPair::ml_dsa_44(&[5; 32]));
        let cert = endorsed_cert(&node, &short_key, false);

        let bad_signature =
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature);
        assert_eq!(
            check(&node, cert),
            [Err(bad_signature.clone()), Err(bad_signature)]
        );
    }

    /// Allows every key, with one separate key on record for all of them.
    #[derive(Clone, Debug, Default)]
    struct Recorded(Arc<Mutex<Option<AuthPublicKey>>>);

    impl Recorded {
        fn set(&self, recorded: Option<AuthPublicKey>) {
            *self.0.lock().unwrap() = recorded;
        }
    }

    impl Allower for Recorded {
        fn allowed(&self, _: &Ed25519PublicKey) -> bool {
            true
        }

        fn auth_public_key(&self, _: &Ed25519PublicKey) -> Option<AuthPublicKey> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A client with `tls` and `recorded` on record for `server` connects to it. Gives the
    /// separate key of the cert the server showed.
    fn client_checks(
        tls: TlsOptions,
        server: &Node,
        recorded: Option<AuthPublicKey>,
    ) -> Result<Option<AuthPublicKey>, rustls::Error> {
        let client = Node::new(None);
        let key = Some(client.private_key());
        let client_config = tls.client_config(server.public_key(), recorded, name(), key);
        let seen = handshake(&Arc::new(client_config), &server.server(&client))?;
        Ok(auth_key(&seen.server_cert))
    }

    /// `client` connects to a server with `tls` and `recorded` on record for it. Gives the
    /// separate key of the cert the client showed.
    fn server_checks(
        tls: TlsOptions,
        client: &Node,
        recorded: Option<AuthPublicKey>,
    ) -> Result<Option<AuthPublicKey>, rustls::Error> {
        let server = Node::new(None);
        let allower = Recorded::default();
        allower.set(recorded);
        let server_config =
            tls.server_config_with_client_verifier(server.private_key(), name(), allower);
        let seen = handshake(&client.client(&server), &Arc::new(server_config))?;
        Ok(auth_key(&seen.client_cert.unwrap()))
    }

    fn not_the_recorded_key() -> rustls::Error {
        rustls::Error::General("invalid certificate: not the key recorded for this peer".into())
    }

    #[test]
    fn recorded_key_has_to_be_shown() {
        for scheme in SCHEMES {
            let keyed = Node::new(Some(with_key(scheme)));
            let without_key = Node::new(Some(both_on()));
            let old = Node::new(None);
            let key = keyed.auth_public_key();
            let other_key = with_key(scheme)
                .auth_private_key
                .map(|key| key.public_key());

            for checks in [client_checks as fn(_, &_, _) -> _, server_checks] {
                // Nothing recorded: either cert passes.
                assert_eq!(checks(both_on(), &keyed, None), Ok(key.clone()));
                assert_eq!(checks(both_on(), &without_key, None), Ok(None));

                // Recorded: only a cert for that key passes.
                assert_eq!(checks(both_on(), &keyed, key.clone()), Ok(key.clone()));
                for (peer, recorded) in [(&keyed, &other_key), (&without_key, &key), (&old, &key)] {
                    assert_eq!(
                        checks(both_on(), peer, recorded.clone()),
                        Err(not_the_recorded_key())
                    );
                }

                // Without `auth_keys` the cert of a separate key is not taken, so this peer
                // can't get in.
                for no_auth in [TlsOptions::default(), options(true, false, None)] {
                    assert!(checks(no_auth, &keyed, key.clone()).is_err());
                }
            }
        }
    }

    /// Pins what the `Allower::auth_public_key` doc says about resumed sessions.
    #[test]
    fn configs_with_a_part_on_do_not_resume() {
        // The kind of a second handshake from the same client config.
        let second = |client: &Node, server: &Node| {
            let (client_config, server_config) = (client.client(server), server.server(client));
            handshake(&client_config, &server_config).unwrap();
            handshake(&client_config, &server_config).unwrap().kind
        };
        let old = || Node::new(None);
        assert_eq!(second(&old(), &old()), HandshakeKind::Resumed);

        for (pq_key_exchange, auth_keys) in [(true, false), (false, true), (true, true)] {
            let new = || Node::new(Some(options(pq_key_exchange, auth_keys, None)));
            // An old server hands out tickets, and an old client would use them.
            assert_eq!(second(&new(), &old()), HandshakeKind::Full);
            assert_eq!(second(&old(), &new()), HandshakeKind::Full);
            assert_eq!(second(&new(), &new()), HandshakeKind::Full);
        }

        // So a record that changed is checked on the next handshake.
        let client = Node::new(Some(with_key(AuthPrivateKey::Ed25519)));
        let server = Node::new(Some(both_on()));
        let other_key = with_key(AuthPrivateKey::Ed25519)
            .auth_private_key
            .map(|key| key.public_key());

        let recorded = Recorded::default();
        recorded.set(client.auth_public_key());
        let server_config = Arc::new(both_on().server_config_with_client_verifier(
            server.private_key(),
            name(),
            recorded.clone(),
        ));
        let client_config = client.client(&server);
        handshake(&client_config, &server_config).unwrap();

        recorded.set(other_key);
        assert_eq!(
            handshake(&client_config, &server_config).unwrap_err(),
            not_the_recorded_key()
        );
    }

    /// hyper-rustls panics on a client config that has ALPN set.
    #[test]
    fn client_config_has_no_alpn_and_server_configs_have_h2() {
        let node = Node::new(Some(with_key(AuthPrivateKey::Ed25519)));
        let tls = node.tls.as_ref().unwrap();
        let h2 = [b"h2".to_vec()];

        for client_key in [None, Some(node.private_key())] {
            let client_config = tls.client_config(node.public_key(), None, name(), client_key);
            assert!(client_config.alpn_protocols.is_empty());
        }
        assert_eq!(
            tls.server_config(node.private_key(), name()).alpn_protocols,
            h2
        );
        let server_config =
            tls.server_config_with_client_verifier(node.private_key(), name(), AllowAll);
        assert_eq!(server_config.alpn_protocols, h2);
    }
}
