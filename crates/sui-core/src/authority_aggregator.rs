// Copyright (c) 2021, Facebook, Inc. and its affiliates
// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::authority_client::{
    AuthorityAPI, NetworkAuthorityClient, make_authority_clients_with_timeout_config,
    make_network_authority_clients_with_network_config, make_network_authority_clients_with_tls,
    tls_options, with_client_identity,
};
use crate::safe_client::{SafeClient, SafeClientMetrics, SafeClientMetricsBase};
#[cfg(test)]
use crate::test_authority_clients::MockAuthorityApi;
use sui_authority_aggregation::ReduceOutput;
use sui_authority_aggregation::quorum_map_then_reduce_with_timeout;
use sui_config::genesis::Genesis;
use sui_network::client_identity::{ClientIdentity, ClientType};
use sui_network::{
    DEFAULT_CONNECT_TIMEOUT_SEC, DEFAULT_REQUEST_TIMEOUT_SEC, default_mysten_network_config,
};
use sui_protocol_config::{Chain, ProtocolConfig};
use sui_swarm_config::network_config::NetworkConfig;
use sui_types::crypto::AuthorityPublicKeyBytes;
use sui_types::error::UserInputError;
use sui_types::node_role::NodeRole;
use sui_types::object::Object;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;
use sui_types::sui_system_state::{SuiSystemState, SuiSystemStateTrait};
use sui_types::{
    base_types::*,
    committee::Committee,
    error::{SuiError, SuiResult},
};
use tracing::debug;

use crate::epoch::committee_store::CommitteeStore;
use prometheus::Registry;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use sui_types::committee::{CommitteeWithNetworkMetadata, StakeUnit};
use sui_types::messages_grpc::{LayoutGenerationOption, ObjectInfoRequest};
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;

pub const DEFAULT_RETRIES: usize = 4;

#[derive(Clone)]
pub struct TimeoutConfig {
    pub pre_quorum_timeout: Duration,
    pub post_quorum_timeout: Duration,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            pre_quorum_timeout: Duration::from_secs(60),
            post_quorum_timeout: Duration::from_secs(7),
        }
    }
}

#[derive(Clone)]
pub struct AuthorityAggregator<A: Clone> {
    /// Our Sui committee.
    pub committee: Arc<Committee>,
    /// For more human readable metrics reporting.
    /// It's OK for this map to be empty or missing validators, it then defaults
    /// to use concise validator public keys.
    pub validator_display_names: Arc<HashMap<AuthorityName, String>>,
    /// Reference gas price for the current epoch.
    pub reference_gas_price: u64,
    /// How to talk to this committee.
    pub authority_clients: Arc<BTreeMap<AuthorityName, Arc<SafeClient<A>>>>,
    /// Metric base for the purpose of creating new safe clients during reconfiguration.
    pub safe_client_metrics_base: SafeClientMetricsBase,
    pub timeouts: TimeoutConfig,
    /// Store here for clone during re-config.
    pub committee_store: Arc<CommitteeStore>,
    /// This source determines the identity that network clients send, including clients created
    /// during re-config.
    pub client_identity: ClientIdentitySource,
    /// Chain whose protocol config `recreate_with_new_epoch_start_state` reads the TLS options
    /// of the new clients from. With None they get `TlsOptions::default()`.
    pub tls_chain: Option<Chain>,
}

/// A source determines the identity that an aggregator's network clients send to validators.
#[derive(Clone, Debug)]
pub enum ClientIdentitySource {
    /// This source sends the same identity in every epoch.
    Fixed(ClientIdentity),
    /// `sui-node` uses this source. It sends `validator` in epochs where `name` is a committee
    /// member and `fullnode` in all other epochs, so the label follows the node's role across
    /// re-config.
    Node {
        name: AuthorityName,
        version: &'static str,
    },
}

impl ClientIdentitySource {
    pub(crate) fn identity_for(&self, committee: &Committee) -> ClientIdentity {
        match self {
            Self::Fixed(identity) => identity.clone(),
            Self::Node { name, version } => {
                // The sync mode does not affect whether the node is a validator.
                let client_type = if NodeRole::from_committee(committee, name, None).is_validator()
                {
                    ClientType::Validator
                } else {
                    ClientType::Fullnode
                };
                ClientIdentity::new(client_type, Some(version))
            }
        }
    }
}

impl Default for ClientIdentitySource {
    fn default() -> Self {
        Self::Fixed(ClientIdentity::default())
    }
}

impl<A: Clone> AuthorityAggregator<A> {
    pub fn new(
        committee: Committee,
        validator_display_names: Arc<HashMap<AuthorityName, String>>,
        reference_gas_price: u64,
        committee_store: Arc<CommitteeStore>,
        authority_clients: BTreeMap<AuthorityName, A>,
        safe_client_metrics_base: SafeClientMetricsBase,
        timeouts: TimeoutConfig,
    ) -> Self {
        Self {
            committee: Arc::new(committee),
            validator_display_names,
            reference_gas_price,
            authority_clients: create_safe_clients(
                authority_clients,
                &committee_store,
                &safe_client_metrics_base,
            ),
            safe_client_metrics_base,
            timeouts,
            committee_store,
            client_identity: ClientIdentitySource::default(),
            tls_chain: None,
        }
    }

    pub fn get_client(&self, name: &AuthorityName) -> Option<&Arc<SafeClient<A>>> {
        self.authority_clients.get(name)
    }

    pub fn clone_client_test_only(&self, name: &AuthorityName) -> Arc<SafeClient<A>>
    where
        A: Clone,
    {
        self.authority_clients[name].clone()
    }

    pub fn clone_committee_store(&self) -> Arc<CommitteeStore> {
        self.committee_store.clone()
    }

    pub fn clone_inner_committee_test_only(&self) -> Committee {
        (*self.committee).clone()
    }

    pub fn clone_inner_clients_test_only(&self) -> BTreeMap<AuthorityName, SafeClient<A>> {
        (*self.authority_clients)
            .clone()
            .into_iter()
            .map(|(k, v)| (k, (*v).clone()))
            .collect()
    }

    pub fn get_display_name(&self, name: &AuthorityName) -> String {
        self.validator_display_names
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.concise().to_string())
    }
}

fn create_safe_clients<A: Clone>(
    authority_clients: BTreeMap<AuthorityName, A>,
    committee_store: &Arc<CommitteeStore>,
    safe_client_metrics_base: &SafeClientMetricsBase,
) -> Arc<BTreeMap<AuthorityName, Arc<SafeClient<A>>>> {
    Arc::new(
        authority_clients
            .into_iter()
            .map(|(name, api)| {
                (
                    name,
                    Arc::new(SafeClient::new(
                        api,
                        committee_store.clone(),
                        name,
                        SafeClientMetrics::new(safe_client_metrics_base, name),
                    )),
                )
            })
            .collect(),
    )
}

impl AuthorityAggregator<NetworkAuthorityClient> {
    /// Create a new network authority aggregator by reading the committee and network addresses
    /// information from the given epoch start system state.
    pub fn new_from_epoch_start_state(
        epoch_start_state: &EpochStartSystemState,
        committee_store: &Arc<CommitteeStore>,
        safe_client_metrics_base: SafeClientMetricsBase,
        client_identity: ClientIdentitySource,
        tls_chain: Option<Chain>,
    ) -> Self {
        let committee = epoch_start_state.get_sui_committee_with_network_metadata();
        let validator_display_names = epoch_start_state.get_authority_names_to_hostnames();
        // `get_for_version` would panic here on a version this binary doesn't support.
        let tls = tls_chain
            .and_then(|chain| {
                ProtocolConfig::get_for_version_if_supported(
                    epoch_start_state.protocol_version(),
                    chain,
                )
            })
            .map(|protocol_config| tls_options(&protocol_config))
            .unwrap_or_default();
        let net_config = default_mysten_network_config();
        let authority_clients = with_client_identity(
            make_network_authority_clients_with_tls(&committee, &net_config, tls),
            &client_identity.identity_for(committee.committee()),
        );
        Self {
            client_identity,
            tls_chain,
            ..Self::new(
                committee.committee().clone(),
                Arc::new(validator_display_names),
                epoch_start_state.reference_gas_price(),
                committee_store.clone(),
                authority_clients,
                safe_client_metrics_base,
                Default::default(),
            )
        }
    }

    /// Create a new AuthorityAggregator using information from the given epoch start system state.
    /// This is typically used during reconfiguration to create a new AuthorityAggregator with the
    /// new committee and network addresses.
    pub fn recreate_with_new_epoch_start_state(
        &self,
        epoch_start_state: &EpochStartSystemState,
    ) -> Self {
        Self::new_from_epoch_start_state(
            epoch_start_state,
            &self.committee_store,
            self.safe_client_metrics_base.clone(),
            self.client_identity.clone(),
            self.tls_chain,
        )
    }

    pub fn new_from_committee(
        committee: CommitteeWithNetworkMetadata,
        validator_display_names: Arc<HashMap<AuthorityName, String>>,
        reference_gas_price: u64,
        committee_store: &Arc<CommitteeStore>,
        safe_client_metrics_base: SafeClientMetricsBase,
        client_identity: ClientIdentitySource,
    ) -> Self {
        let net_config = default_mysten_network_config();
        let authority_clients = with_client_identity(
            make_network_authority_clients_with_network_config(&committee, &net_config),
            &client_identity.identity_for(committee.committee()),
        );
        let mut aggregator = Self::new(
            committee.committee().clone(),
            validator_display_names,
            reference_gas_price,
            committee_store.clone(),
            authority_clients,
            safe_client_metrics_base,
            Default::default(),
        );
        aggregator.client_identity = client_identity;
        aggregator
    }
}

impl<A> AuthorityAggregator<A>
where
    A: AuthorityAPI + Send + Sync + 'static + Clone,
{
    /// Query the object with highest version number from the authorities.
    /// We stop after receiving responses from 2f+1 validators.
    /// This function is untrusted because we simply assume each response is valid and there are no
    /// byzantine validators.
    /// Because of this, this function should only be used for testing or benchmarking.
    pub async fn get_latest_object_version_for_testing(
        &self,
        object_id: ObjectID,
    ) -> SuiResult<Object> {
        #[derive(Debug, Default)]
        struct State {
            latest_object_version: Option<Object>,
            total_weight: StakeUnit,
        }
        let initial_state = State::default();
        let result = quorum_map_then_reduce_with_timeout(
                self.committee.clone(),
                self.authority_clients.clone(),
                initial_state,
                |_name, client| {
                    Box::pin(async move {
                        let request =
                            ObjectInfoRequest::latest_object_info_request(object_id, /* generate_layout */ LayoutGenerationOption::None);
                        let mut retry_count = 0;
                        loop {
                            match client.handle_object_info_request(request.clone()).await {
                                Ok(object_info) => return Ok(object_info),
                                Err(err) => {
                                    retry_count += 1;
                                    if retry_count > 3 {
                                        return Err(err);
                                    }
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                            }
                        }
                    })
                },
                |mut state, name, weight, result| {
                    Box::pin(async move {
                        state.total_weight += weight;
                        match result {
                            Ok(object_info) => {
                                debug!("Received object info response from validator {:?} with version: {:?}", name.concise(), object_info.object.version());
                                if state.latest_object_version.as_ref().is_none_or(|latest| {
                                    object_info.object.version() > latest.version()
                                }) {
                                    state.latest_object_version = Some(object_info.object);
                                }
                            }
                            Err(err) => {
                                debug!("Received error from validator {:?}: {:?}", name.concise(), err);
                            }
                        };
                        if state.total_weight >= self.committee.quorum_threshold() {
                            if let Some(object) = state.latest_object_version {
                                return ReduceOutput::Success(object);
                            } else {
                                return ReduceOutput::Failed(state);
                            }
                        }
                        ReduceOutput::Continue(state)
                    })
                },
                // A long timeout before we hear back from a quorum
                self.timeouts.pre_quorum_timeout,
            )
            .await.map_err(|_state| SuiError::from(UserInputError::ObjectNotFound {
                object_id,
                version: None,
            }))?;
        Ok(result.0)
    }

    /// Get the latest system state object from the authorities.
    /// This function assumes all validators are honest.
    /// It should only be used for testing or benchmarking.
    pub async fn get_latest_system_state_object_for_testing(
        &self,
    ) -> anyhow::Result<SuiSystemState> {
        #[derive(Debug, Default)]
        struct State {
            latest_system_state: Option<SuiSystemState>,
            total_weight: StakeUnit,
        }
        let initial_state = State::default();
        let result = quorum_map_then_reduce_with_timeout(
            self.committee.clone(),
            self.authority_clients.clone(),
            initial_state,
            |_name, client| Box::pin(async move { client.handle_system_state_object().await }),
            |mut state, name, weight, result| {
                Box::pin(async move {
                    state.total_weight += weight;
                    match result {
                        Ok(system_state) => {
                            debug!(
                                "Received system state object from validator {:?} with epoch: {:?}",
                                name.concise(),
                                system_state.epoch()
                            );
                            if state
                                .latest_system_state
                                .as_ref()
                                .is_none_or(|latest| system_state.epoch() > latest.epoch())
                            {
                                state.latest_system_state = Some(system_state);
                            }
                        }
                        Err(err) => {
                            debug!(
                                "Received error from validator {:?}: {:?}",
                                name.concise(),
                                err
                            );
                        }
                    };
                    if state.total_weight >= self.committee.quorum_threshold() {
                        if let Some(system_state) = state.latest_system_state {
                            return ReduceOutput::Success(system_state);
                        } else {
                            return ReduceOutput::Failed(state);
                        }
                    }
                    ReduceOutput::Continue(state)
                })
            },
            // A long timeout before we hear back from a quorum
            self.timeouts.pre_quorum_timeout,
        )
        .await
        .map_err(|_| anyhow::anyhow!("Failed to get latest system state from the authorities"))?;
        Ok(result.0)
    }
}

#[derive(Default)]
pub struct AuthorityAggregatorBuilder<'a> {
    network_config: Option<&'a NetworkConfig>,
    genesis: Option<&'a Genesis>,
    committee: Option<Committee>,
    reference_gas_price: Option<u64>,
    committee_store: Option<Arc<CommitteeStore>>,
    registry: Option<&'a Registry>,
    safe_client_metrics_base: Option<SafeClientMetricsBase>,
    timeouts_config: Option<TimeoutConfig>,
}

impl<'a> AuthorityAggregatorBuilder<'a> {
    pub fn from_network_config(config: &'a NetworkConfig) -> Self {
        Self {
            network_config: Some(config),
            ..Default::default()
        }
    }

    pub fn from_genesis(genesis: &'a Genesis) -> Self {
        Self {
            genesis: Some(genesis),
            ..Default::default()
        }
    }

    pub fn from_committee(committee: Committee) -> Self {
        Self {
            committee: Some(committee),
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub fn from_committee_size(committee_size: usize) -> Self {
        let (committee, _keypairs) = Committee::new_simple_test_committee_of_size(committee_size);
        Self::from_committee(committee)
    }

    pub fn with_committee_store(mut self, committee_store: Arc<CommitteeStore>) -> Self {
        self.committee_store = Some(committee_store);
        self
    }

    pub fn with_registry(mut self, registry: &'a Registry) -> Self {
        self.registry = Some(registry);
        self
    }

    pub fn with_timeouts_config(mut self, timeouts_config: TimeoutConfig) -> Self {
        self.timeouts_config = Some(timeouts_config);
        self
    }

    pub fn with_safe_client_metrics_base(
        mut self,
        safe_client_metrics_base: SafeClientMetricsBase,
    ) -> Self {
        self.safe_client_metrics_base = Some(safe_client_metrics_base);
        self
    }

    fn get_network_committee(&self) -> CommitteeWithNetworkMetadata {
        self.get_genesis()
            .unwrap_or_else(|| panic!("need either NetworkConfig or Genesis."))
            .committee_with_network()
    }

    fn get_committee_authority_names_to_hostnames(&self) -> HashMap<AuthorityName, String> {
        if let Some(genesis) = self.get_genesis() {
            let state = genesis
                .sui_system_object()
                .into_genesis_version_for_tooling();
            state
                .validators
                .active_validators
                .iter()
                .map(|v| {
                    let metadata = v.verified_metadata();
                    let name = metadata.sui_pubkey_bytes();

                    (name, metadata.name.clone())
                })
                .collect()
        } else {
            HashMap::new()
        }
    }

    fn get_reference_gas_price(&self) -> u64 {
        self.reference_gas_price.unwrap_or_else(|| {
            self.get_genesis()
                .map(|g| g.reference_gas_price())
                .unwrap_or(1000)
        })
    }

    fn get_genesis(&self) -> Option<&Genesis> {
        if let Some(network_config) = self.network_config {
            Some(&network_config.genesis)
        } else if let Some(genesis) = self.genesis {
            Some(genesis)
        } else {
            None
        }
    }

    fn get_committee(&self) -> Committee {
        self.committee
            .clone()
            .unwrap_or_else(|| self.get_network_committee().committee().clone())
    }

    pub fn build_network_clients(
        self,
    ) -> (
        AuthorityAggregator<NetworkAuthorityClient>,
        BTreeMap<AuthorityPublicKeyBytes, NetworkAuthorityClient>,
    ) {
        let genesis_committee = self.get_genesis().unwrap().committee();
        let network_committee = self.get_network_committee();
        let auth_clients = make_authority_clients_with_timeout_config(
            &network_committee,
            DEFAULT_CONNECT_TIMEOUT_SEC,
            DEFAULT_REQUEST_TIMEOUT_SEC,
        );
        let auth_agg = self.build_custom_clients(&genesis_committee, auth_clients.clone());
        (auth_agg, auth_clients)
    }

    pub fn build_custom_clients<C: Clone>(
        self,
        genesis_committee: &Committee,
        authority_clients: BTreeMap<AuthorityName, C>,
    ) -> AuthorityAggregator<C> {
        let committee = self.get_committee();
        let validator_display_names = self.get_committee_authority_names_to_hostnames();
        let reference_gas_price = self.get_reference_gas_price();
        let registry = Registry::new();
        let registry = self.registry.unwrap_or(&registry);
        let safe_client_metrics_base = self
            .safe_client_metrics_base
            .unwrap_or_else(|| SafeClientMetricsBase::new(registry));

        let committee_store = self
            .committee_store
            .unwrap_or_else(|| Arc::new(CommitteeStore::new_for_testing(genesis_committee)));

        let timeouts_config = self.timeouts_config.unwrap_or_default();

        AuthorityAggregator::new(
            committee,
            Arc::new(validator_display_names),
            reference_gas_price,
            committee_store,
            authority_clients,
            safe_client_metrics_base,
            timeouts_config,
        )
    }

    #[cfg(test)]
    pub fn build_mock_authority_aggregator(self) -> AuthorityAggregator<MockAuthorityApi> {
        let committee = self.get_committee();
        let clients = committee
            .names()
            .map(|name| {
                (
                    *name,
                    MockAuthorityApi::new(
                        Duration::from_millis(100),
                        Arc::new(std::sync::Mutex::new(30)),
                    ),
                )
            })
            .collect();
        self.build_custom_clients(&committee, clients)
    }
}

#[cfg(test)]
mod client_identity_tests {
    use super::*;
    use fastcrypto::traits::KeyPair;
    use sui_network::client_identity::{CLIENT_SDK_TYPE_HEADER, CLIENT_SDK_VERSION_HEADER};
    use sui_network::tonic::metadata::MetadataMap;
    use sui_types::crypto::{AuthorityKeyPair, get_key_pair};

    fn headers(identity: &ClientIdentity) -> (String, Option<String>) {
        let mut metadata = MetadataMap::new();
        identity.insert_into(&mut metadata);
        let value = |key| metadata.get(key).map(|v| v.to_str().unwrap().to_string());
        (
            value(CLIENT_SDK_TYPE_HEADER).unwrap(),
            value(CLIENT_SDK_VERSION_HEADER),
        )
    }

    #[test]
    fn node_identity_follows_committee_membership() {
        let (committee, key_pairs) = Committee::new_simple_test_committee();
        let identity_of = |name: AuthorityName| {
            let source = ClientIdentitySource::Node {
                name,
                version: "1.86.0",
            };
            headers(&source.identity_for(&committee))
        };
        let (_, non_member_key) = get_key_pair::<AuthorityKeyPair>();

        assert_eq!(
            identity_of(key_pairs[0].public().into()),
            ("validator".to_string(), Some("1.86".to_string()))
        );
        assert_eq!(
            identity_of(non_member_key.public().into()),
            ("fullnode".to_string(), Some("1.86".to_string()))
        );
    }

    #[test]
    fn default_identity_is_fixed_sui_core() {
        let (committee, _) = Committee::new_simple_test_committee();
        assert_eq!(
            headers(&ClientIdentitySource::default().identity_for(&committee)),
            ("sui-core".to_string(), None)
        );
    }

    #[tokio::test]
    async fn recreate_keeps_node_identity_source() {
        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir().build();
        let epoch_start_state = network_config
            .genesis
            .sui_system_object()
            .into_epoch_start_state();
        let committee = epoch_start_state.get_sui_committee();
        let member = *committee.names().next().unwrap();
        let aggregator = AuthorityAggregator::new_from_epoch_start_state(
            &epoch_start_state,
            &Arc::new(CommitteeStore::new_for_testing(&committee)),
            SafeClientMetricsBase::new(&Registry::new()),
            ClientIdentitySource::Node {
                name: member,
                version: "1.86.0",
            },
            None,
        );

        let recreated = aggregator.recreate_with_new_epoch_start_state(
            &epoch_start_state.new_at_next_epoch_for_testing(),
        );

        assert!(!recreated.authority_clients.is_empty());
        for client in recreated.authority_clients.values() {
            assert_eq!(
                headers(client.authority_client().client_identity_for_testing()),
                ("validator".to_string(), Some("1.86".to_string()))
            );
        }
    }
}
