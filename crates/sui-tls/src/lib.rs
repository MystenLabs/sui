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
    public_key_from_certificate, public_key_from_certificate_with,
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
    let mut tls_config = rustls::ServerConfig::builder_with_provider(provider())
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

/// The provider of every config here. It offers X25519MLKEM768, and X25519 for a peer without
/// it. Every Sui binary sends an X25519 share, next to the hybrid one if it has that, so a peer
/// without the hybrid group connects with no retry. No other classical group is offered: from
/// 0.23.49 a rustls server would pick secp384r1 over X25519, at the cost of a retry. ring has no
/// X25519MLKEM768, hence aws-lc-rs. Its default groups change with rustls' `prefer-post-quantum`
/// feature, so we set ours.
fn provider() -> Arc<CryptoProvider> {
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};

    let mut provider = default_provider();
    provider.kx_groups = vec![kx_group::X25519MLKEM768, kx_group::X25519];
    Arc::new(provider)
}

/// Settings of a TLS config. Without `auth_keys`, each method returns what its `create_rustls_*`
/// function returns.
///
/// With it, a config never resumes a session: a resumed handshake skips the cert checks, so a
/// recorded key that changed would go unseen.
#[derive(Clone, Debug, Default)]
pub struct TlsOptions {
    /// Take the cert of a key that is not the peer's Ed25519 one. It names no Ed25519 key, so it
    /// stands for the peer that has that key on record.
    pub auth_keys: bool,
    /// Take only those: refuse every Ed25519 cert, so a peer without a key on record can't get
    /// in. For once Ed25519 can't be trusted. Not used unless `auth_keys`.
    pub auth_keys_only: bool,
    /// Our key of that kind. Its cert goes to peers that list the scheme, and they refuse it
    /// unless they have it on record for us. Not used unless `auth_keys`.
    pub auth_private_key: Option<AuthPrivateKey>,
}

impl TlsOptions {
    pub fn server_config(
        &self,
        private_key: Ed25519PrivateKey,
        server_name: String,
    ) -> ServerConfig {
        if !self.auth_keys {
            return create_rustls_server_config(private_key, server_name);
        }

        let provider = provider();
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
        if !self.auth_keys {
            return create_rustls_server_config_with_client_verifier(
                private_key,
                server_name,
                allower,
            );
        }

        let verifier = ClientCertVerifier::new(allower, server_name.clone())
            .auth_keys(self.auth_keys)
            .auth_keys_only(self.auth_keys_only);
        let provider = provider();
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
    /// any. A target with one has to show it, and a target without one can't use a separate
    /// key. Not used unless `auth_keys`, so a caller can pass its records either way.
    pub fn client_config(
        &self,
        target_public_key: Ed25519PublicKey,
        target_auth_public_key: Option<AuthPublicKey>,
        server_name: String,
        client_key: Option<Ed25519PrivateKey>, // optional self-signed cert for client verification
    ) -> ClientConfig {
        if !self.auth_keys {
            return create_rustls_client_config(target_public_key, server_name, client_key);
        }

        let verifier = ServerCertVerifier::new(target_public_key, server_name.clone())
            .auth_keys(self.auth_keys, target_auth_public_key)
            .auth_keys_only(self.auth_keys_only);
        let provider = provider();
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

    fn certified_keys(
        &self,
        private_key: Ed25519PrivateKey,
        server_name: &str,
        provider: &CryptoProvider,
    ) -> Arc<CertifiedKeys> {
        let auth = match &self.auth_private_key {
            Some(auth_private_key) if self.auth_keys => {
                let certified_key = auth::generate_auth_cert(auth_private_key, server_name);
                Some((auth_private_key.scheme(), Arc::new(certified_key)))
            }
            _ => None,
        };
        let self_signed_cert = SelfSignedCertificate::new(private_key, server_name);
        let key = provider
            .key_provider
            .load_private_key(self_signed_cert.rustls_private_key())
            .unwrap_or_else(|e| panic!("Failed to load TLS private key: {e:?}"));
        Arc::new(CertifiedKeys {
            ed25519: Arc::new(CertifiedKey::new(
                vec![self_signed_cert.rustls_certificate()],
                key,
            )),
            auth,
        })
    }
}

/// Our certs for one config: the one of our Ed25519 key, and the one of our separate key if we
/// show it.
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
    use rustls::pki_types::SignatureVerificationAlgorithm as _;
    use rustls::pki_types::UnixTime;
    use rustls::server::danger::ClientCertVerifier as _;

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
        let AuthPublicKey::MlDsa44(public_key) = AuthPrivateKey::MlDsa44([7; 32]).public_key();
        assert_eq!(public_key.len(), 1312);
        assert_eq!(
            sha256_hex(&public_key),
            "86c769d3b468de487eb9a09f242f7fa0b997a07ef4ded49627e7bf9539f28b62"
        );
    }

    /// anemo derives the key with aws-lc-rs. Both must get the same one from a seed.
    #[test]
    fn auth_public_key_matches_aws_lc_rs() {
        use aws_lc_rs::signature::{KeyPair, ML_DSA_44_SIGNING, PqdsaKeyPair};

        for seed in [[0; 32], [7; 32], [0xff; 32]] {
            let AuthPublicKey::MlDsa44(public_key) = AuthPrivateKey::MlDsa44(seed).public_key();
            let keypair = PqdsaKeyPair::from_seed(&ML_DSA_44_SIGNING, &seed).unwrap();
            assert_eq!(public_key, keypair.public_key().as_ref());
        }
    }

    fn name() -> String {
        SUI_VALIDATOR_SERVER_NAME.to_string()
    }

    fn public_key(private_key: &[u8; 32]) -> Ed25519PublicKey {
        (&Ed25519PrivateKey::from_bytes(private_key).unwrap()).into()
    }

    fn options(auth_keys: bool, key: bool) -> TlsOptions {
        let mut seed = [0; 32];
        rand::thread_rng().fill_bytes(&mut seed);
        TlsOptions {
            auth_keys,
            auth_keys_only: false,
            auth_private_key: key.then_some(AuthPrivateKey::MlDsa44(seed)),
        }
    }

    /// `auth_keys` on, without a key of our own.
    fn auth_on() -> TlsOptions {
        options(true, false)
    }

    /// `auth_keys` on, with a key.
    fn with_key() -> TlsOptions {
        options(true, true)
    }

    /// One end of a handshake.
    struct Node {
        private_key: [u8; 32],
        /// On a binary from before X25519MLKEM768, whose configs are on ring.
        old: bool,
        /// `None` is a peer that only has the `create_rustls_*` functions. Not used if `old`.
        tls: Option<TlsOptions>,
    }

    impl Node {
        fn new(tls: Option<TlsOptions>) -> Self {
            let mut private_key = [0; 32];
            rand::thread_rng().fill_bytes(&mut private_key);
            Self {
                private_key,
                old: false,
                tls,
            }
        }

        fn old() -> Self {
            Self {
                old: true,
                ..Self::new(None)
            }
        }

        fn private_key(&self) -> Ed25519PrivateKey {
            Ed25519PrivateKey::from_bytes(&self.private_key).unwrap()
        }

        fn public_key(&self) -> Ed25519PublicKey {
            public_key(&self.private_key)
        }

        fn auth_keys(&self) -> bool {
            self.tls.as_ref().is_some_and(|tls| tls.auth_keys)
        }

        /// Our separate key, if we have a cert for it.
        fn auth_private_key(&self) -> Option<&AuthPrivateKey> {
            let tls = self.tls.as_ref().filter(|tls| tls.auth_keys)?;
            tls.auth_private_key.as_ref()
        }

        /// The key of the cert we show to a peer that lists ML-DSA-44, if we have that cert.
        fn auth_public_key(&self) -> Option<AuthPublicKey> {
            Some(self.auth_private_key()?.public_key())
        }

        /// What we have on record for `peer`: the key of the cert it shows us, if we take those.
        fn record_of(&self, peer: &Node) -> Option<AuthPublicKey> {
            peer.auth_public_key().filter(|_| self.auth_keys())
        }

        /// Allows `peer`, with what we have on record for it.
        fn allower(&self, peer: &Node) -> AllowPublicKeys {
            let records = self.record_of(peer).map(|key| (peer.public_key(), key));
            AllowPublicKeys::new(BTreeSet::from([peer.public_key()]))
                .with_auth_public_keys(records.into_iter().collect())
        }

        fn auth_cert(&self) -> CertificateDer<'static> {
            let auth_private_key = self.tls.as_ref().unwrap().auth_private_key.as_ref();
            let key =
                auth::generate_auth_cert(auth_private_key.unwrap(), SUI_VALIDATOR_SERVER_NAME);
            key.cert[0].clone()
        }

        fn client(&self, server: &Node) -> Arc<ClientConfig> {
            let (target, key) = (server.public_key(), self.private_key());
            Arc::new(match &self.tls {
                _ if self.old => ring_client_config(target, key),
                Some(tls) => tls.client_config(target, self.record_of(server), name(), Some(key)),
                None => create_rustls_client_config(target, name(), Some(key)),
            })
        }

        /// A server that only takes `client`.
        fn server(&self, client: &Node) -> Arc<ServerConfig> {
            let (key, allower) = (self.private_key(), self.allower(client));
            Arc::new(match &self.tls {
                _ if self.old => ring_server_config(key, allower),
                Some(tls) => tls.server_config_with_client_verifier(key, name(), allower),
                None => create_rustls_server_config_with_client_verifier(key, name(), allower),
            })
        }
    }

    /// The client config of a binary from before X25519MLKEM768.
    fn ring_client_config(target: Ed25519PublicKey, key: Ed25519PrivateKey) -> ClientConfig {
        let verifier = ServerCertVerifier::new(target, name());
        let cert = SelfSignedCertificate::new(key, SUI_VALIDATOR_SERVER_NAME);
        rustls::ClientConfig::builder_with_provider(ring())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(vec![cert.rustls_certificate()], cert.rustls_private_key())
            .unwrap()
    }

    /// The server config of a binary from before X25519MLKEM768.
    fn ring_server_config(key: Ed25519PrivateKey, allower: AllowPublicKeys) -> ServerConfig {
        let verifier = ClientCertVerifier::new(allower, name());
        let cert = SelfSignedCertificate::new(key, SUI_VALIDATOR_SERVER_NAME);
        rustls::ServerConfig::builder_with_provider(ring())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(Arc::new(verifier))
            .with_single_cert(vec![cert.rustls_certificate()], cert.rustls_private_key())
            .unwrap()
    }

    /// Old binaries were built on rustls 0.23.46 or older, whose ring default has this order.
    /// From 0.23.48 it puts secp384r1 first.
    fn ring() -> Arc<CryptoProvider> {
        use rustls::crypto::ring::kx_group;

        let mut provider = rustls::crypto::ring::default_provider();
        provider.kx_groups = vec![kx_group::X25519, kx_group::SECP256R1, kx_group::SECP384R1];
        Arc::new(provider)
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
        match verifier::cert_key(cert, true).unwrap() {
            verifier::CertKey::Ed25519(_) => None,
            verifier::CertKey::Auth(key) => Some(key),
        }
    }

    fn not_for_the_ed25519_key() -> rustls::Error {
        rustls::Error::General("invalid certificate: not for the Ed25519 key".into())
    }

    #[test]
    fn every_config_offers_x25519mlkem768_first() {
        let groups = [NamedGroup::X25519MLKEM768, NamedGroup::X25519];
        let node = Node::new(None);
        let server_config = create_rustls_server_config(node.private_key(), name());
        let client_config = create_rustls_client_config(node.public_key(), name(), None);
        let keyed = Node::new(Some(with_key()));

        for provider in [
            server_config.crypto_provider(),
            client_config.crypto_provider(),
            node.server(&node).crypto_provider(),
            node.client(&node).crypto_provider(),
            keyed.server(&keyed).crypto_provider(),
            keyed.client(&keyed).crypto_provider(),
        ] {
            let names: Vec<_> = provider.kx_groups.iter().map(|g| g.name()).collect();
            assert_eq!(names, groups);
        }
    }

    /// One side of each kind is old, and a side with `None` builds its configs with the
    /// `create_rustls_*` functions. The others have `auth_keys` on or off, with and without a
    /// key.
    #[test]
    fn mixed_pairs_negotiate_what_both_sides_have() {
        let mut kinds = vec![None];
        for auth_keys in [false, true] {
            for key in [false, true] {
                kinds.push(Some(options(auth_keys, key)));
            }
        }
        let nodes = || {
            let new = kinds.iter().map(|tls| Node::new(tls.clone()));
            new.chain([Node::old()])
        };

        for client in nodes() {
            for server in nodes() {
                let kind = |node: &Node| {
                    if node.old {
                        "old".into()
                    } else {
                        format!("{:?}", node.tls)
                    }
                };
                let pair = format!("{} -> {}", kind(&client), kind(&server));
                let seen = handshake(&client.client(&server), &server.server(&client));
                let seen = seen.unwrap_or_else(|e| panic!("{pair}: {e}"));
                let client_cert = seen.client_cert.unwrap();

                let group = if client.old || server.old {
                    NamedGroup::X25519
                } else {
                    NamedGroup::X25519MLKEM768
                };
                assert_eq!(seen.group, group, "{pair}");
                // No retry: a client with the hybrid group sends an X25519 share next to it.
                assert_eq!(seen.kind, HandshakeKind::Full, "{pair}");

                // A side with a separate key shows its cert to a side that lists ML-DSA-44,
                // which is one with `auth_keys`.
                let shown =
                    |node: &Node, peer: &Node| node.auth_public_key().filter(|_| peer.auth_keys());
                assert_eq!(
                    auth_key(&seen.server_cert),
                    shown(&server, &client),
                    "{pair}"
                );
                assert_eq!(auth_key(&client_cert), shown(&client, &server), "{pair}");

                // Whichever cert was shown, it stands for its owner.
                assert_eq!(
                    public_key_from_certificate_with(&seen.server_cert, &client.allower(&server)),
                    Ok(server.public_key()),
                    "{pair}"
                );
                assert_eq!(
                    public_key_from_certificate_with(&client_cert, &server.allower(&client)),
                    Ok(client.public_key()),
                    "{pair}"
                );
            }
        }
    }

    /// A server with no client auth, as validator gRPC has.
    #[test]
    fn server_without_client_auth_shows_the_cert_of_its_separate_key() {
        let server = Node::new(Some(with_key()));
        let tls = server.tls.as_ref().unwrap();
        let server_config = Arc::new(tls.server_config(server.private_key(), name()));

        let asks =
            auth_on().client_config(server.public_key(), server.auth_public_key(), name(), None);
        let seen = handshake(&Arc::new(asks), &server_config).unwrap();
        assert_eq!(auth_key(&seen.server_cert), server.auth_public_key());
        assert!(seen.client_cert.is_none());
    }

    /// A client that does not list ML-DSA-44 gets the Ed25519 cert from that server.
    #[test]
    fn ml_dsa_44_cert_is_only_shown_when_asked() {
        let server = Node::new(Some(with_key()));
        let tls = server.tls.as_ref().unwrap();
        let server_config = Arc::new(tls.server_config(server.private_key(), name()));

        for does_not_ask in [
            create_rustls_client_config(server.public_key(), name(), None),
            ring_client_config(server.public_key(), Node::old().private_key()),
        ] {
            let seen = handshake(&Arc::new(does_not_ask), &server_config).unwrap();
            assert_eq!(auth_key(&seen.server_cert), None);
            assert!(seen.client_cert.is_none());
        }
    }

    fn cert_with(key: &impl rcgen::SigningKey) -> CertificateDer<'static> {
        let params = rcgen::CertificateParams::new(vec![name()]).unwrap();
        params.self_signed(key).unwrap().der().to_owned()
    }

    /// A client verifier and a server verifier, both of which expect `public_key` and have
    /// `recorded` on record for it. Both take separate keys.
    fn verifiers(
        public_key: Ed25519PublicKey,
        recorded: Option<AuthPublicKey>,
    ) -> (ClientCertVerifier<AllowPublicKeys>, ServerCertVerifier) {
        let records = recorded.iter().map(|key| (public_key.clone(), key.clone()));
        let allower = AllowPublicKeys::new(BTreeSet::from([public_key.clone()]))
            .with_auth_public_keys(records.collect());
        (
            ClientCertVerifier::new(allower, name()).auth_keys(true),
            ServerCertVerifier::new(public_key, name()).auth_keys(true, recorded),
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

    /// The cert of a separate key names no one. It stands for the one peer that has its key on
    /// record.
    #[test]
    fn separate_key_cert_stands_for_the_peer_that_has_it_on_record() {
        let key = AuthPrivateKey::MlDsa44([4; 32]).public_key();
        let cert = cert_with(&auth::PqKeyPair::ml_dsa_44(&[4; 32]));
        let (peer, other) = (public_key(&[1; 32]), public_key(&[2; 32]));

        let (client_verifier, server_verifier) = verifiers(peer.clone(), Some(key.clone()));
        assert_eq!(
            verify(&client_verifier, &server_verifier, &cert),
            [Ok(()), Ok(())]
        );
        let (client_verifier, server_verifier) = verifiers(peer.clone(), None);
        assert_eq!(
            verify(&client_verifier, &server_verifier, &cert),
            [Err(not_the_recorded_key()), Err(not_the_recorded_key())]
        );

        // Allows `peers`, all with the key on record.
        let records = |peers: &[&Ed25519PublicKey]| {
            let peers = peers.iter().map(|&peer| peer.clone());
            AllowPublicKeys::new(peers.clone().collect())
                .with_auth_public_keys(peers.map(|peer| (peer, key.clone())).collect())
        };
        for (peers, stands_for) in [
            (vec![&peer], Ok(peer.clone())),
            (vec![], Err(not_the_recorded_key())),
            (vec![&peer, &other], Err(not_the_recorded_key())),
        ] {
            let allower = records(&peers);
            assert_eq!(
                public_key_from_certificate_with(&cert, &allower),
                stands_for
            );
            let client_verifier = ClientCertVerifier::new(allower, name()).auth_keys(true);
            let verified = client_verifier.verify_client_cert(&cert, &[], UnixTime::now());
            assert_eq!(verified.map(|_| ()), stands_for.map(|_| ()));
        }
        assert_eq!(
            public_key_from_certificate(&cert),
            Err(not_the_recorded_key())
        );
    }

    /// The error for a cert of a key that is neither Ed25519 nor a separate key we take.
    fn assert_unsupported(result: Result<(), rustls::Error>) {
        let Err(rustls::Error::General(why)) = &result else {
            panic!("{result:?}");
        };
        assert!(why.starts_with("invalid ed25519 public key: "), "{why}");
    }

    #[test]
    fn cert_of_another_scheme_is_refused() {
        let p256 = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = cert_with(&p256);
        let (client_verifier, server_verifier) = verifiers(public_key(&[1; 32]), None);
        for result in verify(&client_verifier, &server_verifier, &cert) {
            assert_unsupported(result);
        }
        assert_unsupported(public_key_from_certificate(&cert).map(|_| ()));
    }

    /// `new` alone is what the `create_rustls_*` functions and sui-proxy build their verifiers
    /// with.
    #[test]
    fn verifier_without_auth_keys_refuses_a_separate_key_cert() {
        let node = Node::new(Some(with_key()));
        let cert = node.auth_cert();
        let allower = AllowPublicKeys::new(BTreeSet::from([node.public_key()]));
        let client_verifier = ClientCertVerifier::new(allower, name());
        let server_verifier = ServerCertVerifier::new(node.public_key(), name());

        assert_eq!(
            verify(&client_verifier, &server_verifier, &cert),
            [
                Err(not_for_the_ed25519_key()),
                Err(not_for_the_ed25519_key())
            ]
        );

        let (client_verifier, server_verifier) =
            verifiers(node.public_key(), node.auth_public_key());
        assert_eq!(
            verify(&client_verifier, &server_verifier, &cert),
            [Ok(()), Ok(())]
        );
    }

    /// The cert is its own trust anchor, and its own signature is still checked.
    #[test]
    fn separate_key_cert_with_a_broken_self_signature_is_refused() {
        let node = Node::new(Some(with_key()));
        let (client_verifier, server_verifier) =
            verifiers(node.public_key(), node.auth_public_key());
        let mut cert = node.auth_cert().to_vec();
        *cert.last_mut().unwrap() ^= 1;

        let bad_signature =
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature);
        assert_eq!(
            verify(&client_verifier, &server_verifier, &cert.into()),
            [Err(bad_signature.clone()), Err(bad_signature)]
        );
    }

    /// x509-parser, which reads the key, takes a cert with trailing bytes. webpki is what
    /// refuses it.
    #[test]
    fn separate_key_cert_with_trailing_bytes_is_refused() {
        let node = Node::new(Some(with_key()));
        let (client_verifier, server_verifier) =
            verifiers(node.public_key(), node.auth_public_key());
        let cert = [node.auth_cert().as_ref(), &[0]].concat();

        let error =
            rustls::Error::General("invalid peer certificate: TrailingData(Certificate)".into());
        assert_eq!(
            verify(&client_verifier, &server_verifier, &cert.into()),
            [Err(error.clone()), Err(error)]
        );
    }

    /// The peer does ML-DSA-44 with aws-lc-rs, like anemo and older versions of this crate. It
    /// uses rustls's own signer and verifiers, and trusts our cert as its root.
    #[test]
    fn ml_dsa_44_handshakes_with_aws_lc_rs() {
        let node = Node::new(Some(with_key()));
        let tls = node.tls.as_ref().unwrap();

        let peer = public_key(&[1; 32]);
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ML_DSA_44).unwrap();
        let cert = cert_with(&key);
        let recorded = AuthPublicKey::MlDsa44(key.public_key_raw().to_vec());
        let key = || rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into());

        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(node.auth_cert()).unwrap();
        let roots = Arc::new(roots);

        let client_config = tls.client_config(
            peer.clone(),
            Some(recorded.clone()),
            name(),
            Some(node.private_key()),
        );
        let client_verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            roots.clone(),
            provider.clone(),
        )
        .build()
        .unwrap();
        let server_config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(vec![cert.clone()], key())
            .unwrap();
        let seen = handshake(&Arc::new(client_config), &Arc::new(server_config)).unwrap();
        assert_eq!(auth_key(&seen.server_cert), Some(recorded.clone()));
        assert_eq!(auth_key(&seen.client_cert.unwrap()), node.auth_public_key());

        let client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_client_auth_cert(vec![cert], key())
            .unwrap();
        let allower = AllowPublicKeys::new([peer.clone()].into())
            .with_auth_public_keys([(peer, recorded.clone())].into());
        let server_config =
            tls.server_config_with_client_verifier(node.private_key(), name(), allower);
        let seen = handshake(&Arc::new(client_config), &Arc::new(server_config)).unwrap();
        assert_eq!(auth_key(&seen.server_cert), node.auth_public_key());
        assert_eq!(auth_key(&seen.client_cert.unwrap()), Some(recorded));
    }

    /// A cert is public, so whoever shows it also has to sign the handshake with its key.
    #[test]
    fn separate_key_cert_shown_without_its_key_is_refused() {
        let owner = Node::new(Some(with_key()));
        let other = Node::new(Some(auth_on()));
        let stolen = Arc::new(rustls::sign::SingleCertAndKey::from(CertifiedKey::new(
            vec![owner.auth_cert()],
            Arc::new(auth::PqKeyPair::ml_dsa_44(&[9; 32])),
        )));
        let bad_signature =
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature);

        let mut client_config = ClientConfig::clone(&owner.client(&other));
        client_config.client_auth_cert_resolver = stolen.clone();
        assert_eq!(
            handshake(&Arc::new(client_config), &other.server(&owner)).unwrap_err(),
            bad_signature
        );

        let mut server_config = ServerConfig::clone(&owner.server(&other));
        server_config.cert_resolver = stolen;
        assert_eq!(
            handshake(&other.client(&owner), &Arc::new(server_config)).unwrap_err(),
            bad_signature
        );
    }

    /// All three inputs come from the peer.
    #[test]
    fn ml_dsa_44_verifier_takes_only_a_valid_signature() {
        let key = auth::PqKeyPair::ml_dsa_44(&[6; 32]);
        let public_key = key.der_bytes();
        let signature = rcgen::SigningKey::sign(&key, b"message").unwrap();
        let verify = |public_key: &[u8], message: &[u8], signature: &[u8]| {
            verifier::MlDsa44Verifier
                .verify_signature(public_key, message, signature)
                .is_ok()
        };
        assert!(verify(public_key, b"message", &signature));

        let other = auth::PqKeyPair::ml_dsa_44(&[5; 32]);
        assert!(!verify(other.der_bytes(), b"message", &signature));
        assert!(!verify(public_key, b"massage", &signature));
        for i in [0, signature.len() / 2, signature.len() - 1] {
            let mut signature = signature.clone();
            signature[i] ^= 1;
            assert!(!verify(public_key, b"message", &signature), "byte {i}");
        }
        for len in [0, 1, signature.len() - 1] {
            assert!(!verify(public_key, b"message", &signature[..len]));
        }
        assert!(!verify(
            public_key,
            b"message",
            &[&signature[..], &[0]].concat()
        ));
        for len in [0, 1, public_key.len() - 1] {
            assert!(!verify(&public_key[..len], b"message", &signature));
        }
        assert!(!verify(
            &[public_key, &[0]].concat(),
            b"message",
            &signature
        ));
    }

    /// An ML-DSA key whose cert carries the given bytes in place of its raw public key.
    struct OddKey(auth::PqKeyPair, Vec<u8>);

    impl rcgen::PublicKeyData for OddKey {
        fn der_bytes(&self) -> &[u8] {
            &self.1
        }

        fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
            self.0.algorithm()
        }
    }

    impl rcgen::SigningKey for OddKey {
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
            self.0.sign(message)
        }
    }

    /// Certs are matched to records by the key's bytes, so only the raw key is taken.
    #[test]
    fn ml_dsa_44_cert_without_the_raw_key_is_refused() {
        let node = Node::new(None);
        let key = || auth::PqKeyPair::ml_dsa_44(&[5; 32]);
        let raw = key().der_bytes().to_vec();
        let recorded = AuthPrivateKey::MlDsa44([5; 32]).public_key();
        let (client_verifier, server_verifier) = verifiers(node.public_key(), Some(recorded));

        for public_key in [
            raw[..raw.len() - 1].to_vec(),
            key().subject_public_key_info(),
            [key().subject_public_key_info(), vec![0]].concat(),
        ] {
            let cert = cert_with(&OddKey(key(), public_key));
            for result in verify(&client_verifier, &server_verifier, &cert) {
                assert_unsupported(result);
            }
        }
    }

    /// Allows every key, with a separate key on record for at most one of them.
    #[derive(Clone, Debug, Default)]
    struct Recorded(Arc<Mutex<Option<(Ed25519PublicKey, AuthPublicKey)>>>);

    impl Recorded {
        fn set(&self, peer: &Node, recorded: Option<AuthPublicKey>) {
            *self.0.lock().unwrap() = recorded.map(|key| (peer.public_key(), key));
        }

        fn get(&self) -> Option<(Ed25519PublicKey, AuthPublicKey)> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Allower for Recorded {
        fn allowed(&self, _: &Ed25519PublicKey) -> bool {
            true
        }

        fn auth_public_key(&self, key: &Ed25519PublicKey) -> Option<AuthPublicKey> {
            let (peer, recorded) = self.get()?;
            (peer == *key).then_some(recorded)
        }

        fn public_key_for(&self, key: &AuthPublicKey) -> Option<Ed25519PublicKey> {
            let (peer, recorded) = self.get()?;
            (recorded == *key).then_some(peer)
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
        allower.set(client, recorded);
        let server_config =
            tls.server_config_with_client_verifier(server.private_key(), name(), allower);
        let seen = handshake(&client.client(&server), &Arc::new(server_config))?;
        Ok(auth_key(&seen.client_cert.unwrap()))
    }

    fn not_the_recorded_key() -> rustls::Error {
        rustls::Error::General("invalid certificate: not the key recorded for this peer".into())
    }

    fn ed25519_refused() -> rustls::Error {
        rustls::Error::General(
            "invalid certificate: only the cert of a key on record is taken".into(),
        )
    }

    #[test]
    fn recorded_key_has_to_be_shown() {
        let keyed = Node::new(Some(with_key()));
        let without_key = Node::new(Some(auth_on()));
        let old = Node::old();
        let key = keyed.auth_public_key();
        let other_key = with_key().auth_private_key.map(|key| key.public_key());

        for checks in [client_checks as fn(_, &_, _) -> _, server_checks] {
            // Nothing recorded: only the cert of the Ed25519 key passes. A separate key stands
            // for no one then.
            assert_eq!(checks(auth_on(), &keyed, None), Err(not_the_recorded_key()));
            assert_eq!(checks(auth_on(), &without_key, None), Ok(None));

            // Recorded: only a cert for that key passes.
            assert_eq!(checks(auth_on(), &keyed, key.clone()), Ok(key.clone()));
            for (peer, recorded) in [(&keyed, &other_key), (&without_key, &key), (&old, &key)] {
                assert_eq!(
                    checks(auth_on(), peer, recorded.clone()),
                    Err(not_the_recorded_key())
                );
            }

            // Without `auth_keys` a record is not used, so the cert of the Ed25519 key passes.
            for no_auth in [TlsOptions::default(), options(false, true)] {
                assert_eq!(checks(no_auth, &without_key, key.clone()), Ok(None));
            }
        }
    }

    #[test]
    fn auth_keys_only_refuses_every_ed25519_cert() {
        let keyed = Node::new(Some(with_key()));
        let without_key = Node::new(Some(auth_on()));
        let old = Node::old();
        let key = keyed.auth_public_key();
        let only = |auth_keys| TlsOptions {
            auth_keys_only: true,
            ..options(auth_keys, false)
        };

        for checks in [client_checks as fn(_, &_, _) -> _, server_checks] {
            assert_eq!(checks(only(true), &keyed, key.clone()), Ok(key.clone()));
            assert_eq!(
                checks(only(true), &keyed, None),
                Err(not_the_recorded_key())
            );
            // With a record or without one, the cert of an Ed25519 key no longer gets a peer in.
            for peer in [&without_key, &old] {
                for recorded in [None, key.clone()] {
                    assert_eq!(checks(only(true), peer, recorded), Err(ed25519_refused()));
                }
            }

            assert_eq!(checks(only(false), &without_key, None), Ok(None));
        }
    }

    /// Pins what the `Allower::auth_public_key` doc says about resumed sessions.
    #[test]
    fn configs_with_auth_keys_do_not_resume() {
        // The kind of a second handshake from the same client config.
        let second = |client: &Node, server: &Node| {
            let (client_config, server_config) = (client.client(server), server.server(client));
            handshake(&client_config, &server_config).unwrap();
            handshake(&client_config, &server_config).unwrap().kind
        };
        let auth = || Node::new(Some(auth_on()));
        // An old binary or a `create_rustls_*` config hands out tickets, and its client would use
        // them.
        for other in [Node::old as fn() -> Node, || Node::new(None)] {
            assert_eq!(second(&other(), &other()), HandshakeKind::Resumed);
            assert_eq!(second(&auth(), &other()), HandshakeKind::Full);
            assert_eq!(second(&other(), &auth()), HandshakeKind::Full);
        }
        assert_eq!(second(&auth(), &auth()), HandshakeKind::Full);

        // So a record that changed is checked on the next handshake.
        let client = Node::new(Some(with_key()));
        let server = Node::new(Some(auth_on()));
        let other_key = with_key().auth_private_key.map(|key| key.public_key());

        let recorded = Recorded::default();
        recorded.set(&client, client.auth_public_key());
        let server_config = Arc::new(auth_on().server_config_with_client_verifier(
            server.private_key(),
            name(),
            recorded.clone(),
        ));
        let client_config = client.client(&server);
        handshake(&client_config, &server_config).unwrap();

        recorded.set(&client, other_key);
        assert_eq!(
            handshake(&client_config, &server_config).unwrap_err(),
            not_the_recorded_key()
        );
    }

    /// hyper-rustls panics on a client config that has ALPN set.
    #[test]
    fn client_config_has_no_alpn_and_server_configs_have_h2() {
        let node = Node::new(Some(with_key()));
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
