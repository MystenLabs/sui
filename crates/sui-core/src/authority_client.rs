// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::anyhow;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use mysten_network::config::Config;
use parking_lot::Mutex;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sui_network::client_identity::ClientIdentity;
use sui_network::{api::ValidatorClient, tonic};
use sui_protocol_config::ProtocolConfig;
use sui_types::base_types::AuthorityName;
use sui_types::committee::CommitteeWithNetworkMetadata;
use sui_types::crypto::NetworkPublicKey;
use sui_types::error::{SuiError, SuiResult};
use sui_types::messages_checkpoint::{
    CheckpointRequest, CheckpointRequestV2, CheckpointResponse, CheckpointResponseV2,
};
use sui_types::multiaddr::Multiaddr;
use sui_types::sui_system_state::SuiSystemState;
use tap::TapFallible;

use crate::authority_client::tonic::IntoRequest;
use sui_network::tonic::metadata::KeyAndValueRef;
use sui_network::tonic::service::interceptor::InterceptedService;
use sui_network::tonic::transport::Channel;
use sui_types::messages_grpc::{
    ObjectInfoRequest, ObjectInfoResponse, RawValidatorHealthRequest, RawWaitForEffectsRequest,
    SubmitTxRequest, SubmitTxResponse, SystemStateRequest, TransactionInfoRequest,
    TransactionInfoResponse, ValidatorHealthRequest, ValidatorHealthResponse,
    WaitForEffectsRequest, WaitForEffectsResponse,
};

#[async_trait]
pub trait AuthorityAPI {
    /// Submits a transaction to validators for sequencing and execution.
    async fn submit_transaction(
        &self,
        request: SubmitTxRequest,
        client_addr: Option<SocketAddr>,
    ) -> Result<SubmitTxResponse, SuiError>;

    /// Waits for effects of a transaction that has been submitted to the network
    /// through the `submit_transaction` API.
    async fn wait_for_effects(
        &self,
        request: WaitForEffectsRequest,
        client_addr: Option<SocketAddr>,
    ) -> Result<WaitForEffectsResponse, SuiError>;

    // TODO(fastpath): Add a soft bundle path for mfp which will return the list of consensus positions

    /// Handle Object information requests for this account.
    async fn handle_object_info_request(
        &self,
        request: ObjectInfoRequest,
    ) -> Result<ObjectInfoResponse, SuiError>;

    /// Handle Object information requests for this account.
    async fn handle_transaction_info_request(
        &self,
        request: TransactionInfoRequest,
    ) -> Result<TransactionInfoResponse, SuiError>;

    async fn handle_checkpoint(
        &self,
        request: CheckpointRequest,
    ) -> Result<CheckpointResponse, SuiError>;

    async fn handle_checkpoint_v2(
        &self,
        request: CheckpointRequestV2,
    ) -> Result<CheckpointResponseV2, SuiError>;

    // This API is exclusively used by the benchmark code.
    // Hence it's OK to return a fixed system state type.
    async fn handle_system_state_object(
        &self,
        request: SystemStateRequest,
    ) -> Result<SuiSystemState, SuiError>;

    /// Get validator health metrics (for latency measurement)
    async fn validator_health(
        &self,
        request: ValidatorHealthRequest,
    ) -> Result<ValidatorHealthResponse, SuiError>;

    /// Force the underlying transport to drop any cached connection and establish a fresh one on
    /// the next request. Used to recover from a connection that has silently gone dead (e.g. the
    /// peer validator restarted) and is no longer detected as broken by the transport layer.
    /// Implementations may rate-limit reconnections and ignore the request during the cooldown.
    /// Default is a no-op for client implementations without a reconnectable transport.
    fn reconnect(&self) {}
}

/// Builds a fresh lazy channel; used to re-establish a connection that has gone dead.
type ChannelBuilder = Arc<dyn Fn() -> SuiResult<Channel> + Send + Sync>;

const RECONNECT_COOLDOWN: Duration = Duration::from_secs(2);

/// Clients use this type to talk to validators. Its interceptor attaches the client identity to
/// every request.
pub type ValidatorGrpcClient = ValidatorClient<InterceptedService<Channel, ClientIdentity>>;

#[derive(Clone)]
pub struct NetworkAuthorityClient {
    /// This field holds the current (lazy) channel. It is swappable so a dead connection can be
    /// replaced in place.
    channel: Arc<ArcSwap<SuiResult<Channel>>>,
    /// When present, rebuilds a fresh channel on `reconnect()`. Absent for clients constructed
    /// directly from a `Channel` (e.g. tests), where reconnection is not possible.
    builder: Option<ChannelBuilder>,
    last_reconnect: Arc<Mutex<Option<Instant>>>,
    /// The client sends this identity with every request so validators can count requests per
    /// client type.
    identity: ClientIdentity,
}

impl NetworkAuthorityClient {
    pub async fn connect(
        address: &Multiaddr,
        tls_target: NetworkPublicKey,
    ) -> anyhow::Result<Self> {
        let tls_config = sui_tls::create_rustls_client_config(
            tls_target,
            sui_tls::SUI_VALIDATOR_SERVER_NAME.to_string(),
            None,
        );
        let channel = mysten_network::client::connect(address, tls_config)
            .await
            .map_err(|err| anyhow!(err.to_string()))?;
        Ok(Self::new(channel))
    }

    pub fn connect_lazy(address: &Multiaddr, tls_target: NetworkPublicKey) -> Self {
        let address = address.clone();
        Self::new_reconnectable(move || {
            let tls_config = sui_tls::create_rustls_client_config(
                tls_target.clone(),
                sui_tls::SUI_VALIDATOR_SERVER_NAME.to_string(),
                None,
            );
            mysten_network::client::connect_lazy(&address, tls_config)
                .map_err(|err| err.to_string().into())
        })
    }

    pub fn new(channel: Channel) -> Self {
        Self {
            channel: Arc::new(ArcSwap::from_pointee(Ok(channel))),
            builder: None,
            last_reconnect: Arc::new(Mutex::new(None)),
            identity: ClientIdentity::default(),
        }
    }

    /// Construct a client whose connection can be re-established via `reconnect()`. The builder is
    /// invoked once to create the initial lazy channel and again on each reconnect.
    pub(crate) fn new_reconnectable(
        builder: impl Fn() -> SuiResult<Channel> + Send + Sync + 'static,
    ) -> Self {
        let initial = builder();
        Self {
            channel: Arc::new(ArcSwap::from_pointee(initial)),
            builder: Some(Arc::new(builder)),
            last_reconnect: Arc::new(Mutex::new(None)),
            identity: ClientIdentity::default(),
        }
    }

    pub fn with_client_identity(mut self, identity: ClientIdentity) -> Self {
        self.identity = identity;
        self
    }

    #[cfg(test)]
    pub(crate) fn client_identity_for_testing(&self) -> &ClientIdentity {
        &self.identity
    }

    pub(crate) fn client(&self) -> SuiResult<ValidatorGrpcClient> {
        let channel = (**self.channel.load()).clone()?;
        Ok(ValidatorClient::with_interceptor(
            channel,
            self.identity.clone(),
        ))
    }

    pub fn get_client_for_testing(&self) -> SuiResult<ValidatorGrpcClient> {
        self.client()
    }
}

#[async_trait]
impl AuthorityAPI for NetworkAuthorityClient {
    /// Submits a transaction to the Sui network for certification and execution.
    async fn submit_transaction(
        &self,
        request: SubmitTxRequest,
        client_addr: Option<SocketAddr>,
    ) -> Result<SubmitTxResponse, SuiError> {
        let mut request = request.into_raw()?.into_request();
        insert_metadata(&mut request, client_addr);

        self.client()?
            .submit_transaction(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::<SuiError>::into)?
            .try_into()
    }

    async fn wait_for_effects(
        &self,
        request: WaitForEffectsRequest,
        client_addr: Option<SocketAddr>,
    ) -> Result<WaitForEffectsResponse, SuiError> {
        let raw_request: RawWaitForEffectsRequest = request.try_into()?;
        let mut request = raw_request.into_request();
        insert_metadata(&mut request, client_addr);

        self.client()?
            .wait_for_effects(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::<SuiError>::into)?
            .try_into()
    }

    async fn handle_object_info_request(
        &self,
        request: ObjectInfoRequest,
    ) -> Result<ObjectInfoResponse, SuiError> {
        self.client()?
            .object_info(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::into)
    }

    /// Handle Object information requests for this account.
    async fn handle_transaction_info_request(
        &self,
        request: TransactionInfoRequest,
    ) -> Result<TransactionInfoResponse, SuiError> {
        self.client()?
            .transaction_info(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::into)
    }

    /// Handle Object information requests for this account.
    async fn handle_checkpoint(
        &self,
        request: CheckpointRequest,
    ) -> Result<CheckpointResponse, SuiError> {
        self.client()?
            .checkpoint(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::into)
    }

    /// Handle Object information requests for this account.
    async fn handle_checkpoint_v2(
        &self,
        request: CheckpointRequestV2,
    ) -> Result<CheckpointResponseV2, SuiError> {
        self.client()?
            .checkpoint_v2(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::into)
    }

    async fn handle_system_state_object(
        &self,
        request: SystemStateRequest,
    ) -> Result<SuiSystemState, SuiError> {
        self.client()?
            .get_system_state_object(request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::into)
    }

    async fn validator_health(
        &self,
        request: ValidatorHealthRequest,
    ) -> Result<ValidatorHealthResponse, SuiError> {
        let raw_request: RawValidatorHealthRequest = request.try_into()?;

        self.client()?
            .validator_health(raw_request)
            .await
            .map(tonic::Response::into_inner)
            .map_err(Into::<SuiError>::into)?
            .try_into()
    }

    fn reconnect(&self) {
        let Some(builder) = &self.builder else {
            return;
        };
        let mut last_reconnect = self.last_reconnect.lock();
        if last_reconnect.is_some_and(|t| t.elapsed() < RECONNECT_COOLDOWN) {
            return;
        }
        let fresh = builder();
        self.channel.store(Arc::new(fresh));
        *last_reconnect = Some(Instant::now());
    }
}

/// The TLS options this protocol config asks for, at both ends of validator gRPC. No
/// post-quantum key: clients show no cert, and they have no record of the server's key.
pub fn tls_options(protocol_config: &ProtocolConfig) -> sui_tls::TlsOptions {
    sui_tls::TlsOptions {
        auth_keys: protocol_config.tls_pq_auth(),
        auth_keys_only: false,
        auth_private_key: None,
    }
}

pub fn make_network_authority_clients_with_network_config(
    committee: &CommitteeWithNetworkMetadata,
    network_config: &Config,
) -> BTreeMap<AuthorityName, NetworkAuthorityClient> {
    make_network_authority_clients_with_tls(committee, network_config, Default::default())
}

pub fn make_network_authority_clients_with_tls(
    committee: &CommitteeWithNetworkMetadata,
    network_config: &Config,
    tls: sui_tls::TlsOptions,
) -> BTreeMap<AuthorityName, NetworkAuthorityClient> {
    let mut authority_clients = BTreeMap::new();
    for (name, (_state, network_metadata)) in committee.validators() {
        let address = network_metadata
            .network_address
            .clone()
            .rewrite_udp_to_tcp()
            .rewrite_http_to_https();
        let maybe_network_key = network_metadata.network_public_key.clone();
        let network_config = network_config.clone();
        let tls = tls.clone();
        let name = *name;
        // Build a fresh lazy channel on demand so a dead connection (e.g. after the peer
        // validator restarts) can be re-established via NetworkAuthorityClient::reconnect().
        let builder = move || -> SuiResult<Channel> {
            let key = maybe_network_key
                .clone()
                .ok_or_else(|| SuiError::from("network public key is not available"))?;
            let tls_config = tls.client_config(
                key,
                None,
                sui_tls::SUI_VALIDATOR_SERVER_NAME.to_string(),
                None,
            );
            network_config
                .connect_lazy(&address, tls_config)
                .map_err(|e| e.to_string().into())
                .tap_err(|e| {
                    tracing::error!(
                        address = %address,
                        name = %name,
                        "unable to create authority client: {e}"
                    )
                })
        };
        let client = NetworkAuthorityClient::new_reconnectable(builder);
        authority_clients.insert(name, client);
    }
    authority_clients
}

/// Sets the identity that each client sends to validators.
pub(crate) fn with_client_identity(
    clients: BTreeMap<AuthorityName, NetworkAuthorityClient>,
    identity: &ClientIdentity,
) -> BTreeMap<AuthorityName, NetworkAuthorityClient> {
    clients
        .into_iter()
        .map(|(name, client)| (name, client.with_client_identity(identity.clone())))
        .collect()
}

pub fn make_authority_clients_with_timeout_config(
    committee: &CommitteeWithNetworkMetadata,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> BTreeMap<AuthorityName, NetworkAuthorityClient> {
    let mut network_config = mysten_network::config::Config::new();
    network_config.connect_timeout = Some(connect_timeout);
    network_config.request_timeout = Some(request_timeout);
    network_config.http2_keepalive_interval = Some(connect_timeout);
    network_config.http2_keepalive_timeout = Some(connect_timeout);
    make_network_authority_clients_with_network_config(committee, &network_config)
}

fn insert_metadata<T>(request: &mut tonic::Request<T>, client_addr: Option<SocketAddr>) {
    if let Some(client_addr) = client_addr {
        let mut metadata = tonic::metadata::MetadataMap::new();
        metadata.insert("x-forwarded-for", client_addr.to_string().parse().unwrap());
        metadata
            .iter()
            .for_each(|key_and_value| match key_and_value {
                KeyAndValueRef::Ascii(key, value) => {
                    request.metadata_mut().insert(key, value.clone());
                }
                KeyAndValueRef::Binary(key, value) => {
                    request.metadata_mut().insert_bin(key, value.clone());
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn test_reconnect_cooldown() {
        let build_count = Arc::new(AtomicUsize::new(0));
        let build_count_clone = build_count.clone();
        let client = NetworkAuthorityClient::new_reconnectable(move || {
            build_count_clone.fetch_add(1, Ordering::SeqCst);
            Ok(tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy())
        });
        assert_eq!(build_count.load(Ordering::SeqCst), 1);

        client.reconnect();
        assert_eq!(build_count.load(Ordering::SeqCst), 2);

        client.reconnect();
        assert_eq!(build_count.load(Ordering::SeqCst), 2);

        tokio::time::sleep(RECONNECT_COOLDOWN + Duration::from_millis(100)).await;
        client.reconnect();
        assert_eq!(build_count.load(Ordering::SeqCst), 3);
    }
}
