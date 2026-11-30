// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

mod acceptor;
mod certgen;
mod verifier;

use std::sync::Arc;

pub use acceptor::{TlsAcceptor, TlsConnectionInfo};
pub use certgen::SelfSignedCertificate;
use rustls::ClientConfig;
use rustls::crypto::CryptoProvider;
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

/// Post-quantum settings of a TLS config. With the default, each method returns what its
/// `create_rustls_*` function returns.
#[derive(Clone, Debug, Default)]
pub struct TlsOptions {
    /// Offer X25519MLKEM768 ahead of the classical groups.
    pub pq_key_exchange: bool,
}

impl TlsOptions {
    pub fn server_config(
        &self,
        private_key: Ed25519PrivateKey,
        server_name: String,
    ) -> ServerConfig {
        if !self.pq_key_exchange {
            return create_rustls_server_config(private_key, server_name);
        }

        let self_signed_cert = SelfSignedCertificate::new(private_key, server_name.as_str());
        let tls_cert = self_signed_cert.rustls_certificate();
        let tls_private_key = self_signed_cert.rustls_private_key();
        let mut tls_config = rustls::ServerConfig::builder_with_provider(Self::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e))
            .with_no_client_auth()
            .with_single_cert(vec![tls_cert], tls_private_key)
            .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e));
        tls_config.alpn_protocols = vec![b"h2".to_vec()];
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
        if !self.pq_key_exchange {
            return create_rustls_server_config_with_client_verifier(
                private_key,
                server_name,
                allower,
            );
        }

        let verifier = ClientCertVerifier::new(allower, server_name.clone());
        let self_signed_cert = SelfSignedCertificate::new(private_key, server_name.as_str());
        let tls_cert = self_signed_cert.rustls_certificate();
        let tls_private_key = self_signed_cert.rustls_private_key();
        let mut tls_config = rustls::ServerConfig::builder_with_provider(Self::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e))
            .with_client_cert_verifier(Arc::new(verifier))
            .with_single_cert(vec![tls_cert], tls_private_key)
            .unwrap_or_else(|e| panic!("Failed to create TLS server config: {:?}", e));
        tls_config.alpn_protocols = vec![b"h2".to_vec()];
        tls_config
    }

    pub fn client_config(
        &self,
        target_public_key: Ed25519PublicKey,
        server_name: String,
        client_key: Option<Ed25519PrivateKey>, // optional self-signed cert for client verification
    ) -> ClientConfig {
        if !self.pq_key_exchange {
            return create_rustls_client_config(target_public_key, server_name, client_key);
        }

        let verifier = ServerCertVerifier::new(target_public_key, server_name.clone());
        let tls_config = rustls::ClientConfig::builder_with_provider(Self::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap_or_else(|e| panic!("Failed to create TLS client config: {e:?}"))
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier));
        if let Some(private_key) = client_key {
            let self_signed_cert = SelfSignedCertificate::new(private_key, server_name.as_str());
            let tls_cert = self_signed_cert.rustls_certificate();
            let tls_private_key = self_signed_cert.rustls_private_key();
            tls_config
                .with_client_auth_cert(vec![tls_cert], tls_private_key)
                .unwrap_or_else(|e| panic!("Failed to create TLS client config: {e:?}"))
        } else {
            tls_config.with_no_client_auth()
        }
    }

    /// ring has no X25519MLKEM768, so this is aws-lc-rs. Its default groups change with rustls'
    /// `prefer-post-quantum` feature, so set ours.
    fn provider() -> Arc<CryptoProvider> {
        use rustls::crypto::aws_lc_rs::{default_provider, kx_group};

        let mut provider = default_provider();
        provider.kx_groups = vec![
            kx_group::X25519MLKEM768,
            kx_group::X25519,
            kx_group::SECP256R1,
            kx_group::SECP384R1,
        ];
        Arc::new(provider)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use fastcrypto::ed25519::Ed25519KeyPair;
    use fastcrypto::traits::KeyPair;
    use fastcrypto::traits::ToFromBytes;
    use rand::RngCore;
    use rustls::HandshakeKind;
    use rustls::NamedGroup;
    use rustls::client::danger::ServerCertVerifier as _;
    use rustls::pki_types::ServerName;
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

    fn name() -> String {
        SUI_VALIDATOR_SERVER_NAME.to_string()
    }

    fn public_key(private_key: &[u8; 32]) -> Ed25519PublicKey {
        (&Ed25519PrivateKey::from_bytes(private_key).unwrap()).into()
    }

    fn hybrid() -> TlsOptions {
        TlsOptions {
            pq_key_exchange: true,
        }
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

        fn client(&self, server: &Node) -> Arc<ClientConfig> {
            let (target, key) = (server.public_key(), Some(self.private_key()));
            Arc::new(match &self.tls {
                Some(tls) => tls.client_config(target, name(), key),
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

    /// What a finished handshake negotiated.
    struct Handshake {
        group: NamedGroup,
        kind: HandshakeKind,
    }

    /// Runs a handshake in memory.
    fn handshake(
        client: &Arc<ClientConfig>,
        server: &Arc<ServerConfig>,
    ) -> Result<Handshake, rustls::Error> {
        let server_name = ServerName::try_from(SUI_VALIDATOR_SERVER_NAME).unwrap();
        let mut client = rustls::ClientConnection::new(client.clone(), server_name)?;
        let mut server = rustls::ServerConnection::new(server.clone())?;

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
        })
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
        let node = Node::new(Some(TlsOptions::default()));
        let peer = Node::new(Some(hybrid()));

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

    /// A side with `None` builds its configs with the `create_rustls_*` functions.
    #[test]
    fn mixed_pairs_negotiate_what_both_sides_have() {
        let kinds = [None, Some(false), Some(true)];
        let node = |kind: Option<bool>| {
            Node::new(kind.map(|pq_key_exchange| TlsOptions { pq_key_exchange }))
        };

        for client_kind in kinds {
            for server_kind in kinds {
                let (client, server) = (node(client_kind), node(server_kind));
                let pair = format!("{:?} -> {:?}", client.tls, server.tls);
                let seen = handshake(&client.client(&server), &server.server(&client)).unwrap();

                let group = if client.pq_key_exchange() && server.pq_key_exchange() {
                    NamedGroup::X25519MLKEM768
                } else {
                    NamedGroup::X25519
                };
                assert_eq!(seen.group, group, "{pair}");
                // No retry: a client with the hybrid group sends an X25519 share next to it.
                assert_eq!(seen.kind, HandshakeKind::Full, "{pair}");
            }
        }
    }

    /// hyper-rustls panics on a client config that has ALPN set.
    #[test]
    fn client_config_has_no_alpn_and_server_configs_have_h2() {
        let node = Node::new(Some(hybrid()));
        let tls = node.tls.as_ref().unwrap();
        let h2 = [b"h2".to_vec()];

        for client_key in [None, Some(node.private_key())] {
            let client_config = tls.client_config(node.public_key(), name(), client_key);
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
