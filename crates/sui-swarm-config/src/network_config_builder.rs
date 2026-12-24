// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::time::Duration;
use std::{num::NonZeroUsize, path::Path, sync::Arc};

use mysten_common::ZipDebugEqIteratorExt;
use mysten_common::in_test_configuration;
use rand::rngs::OsRng;
use sui_config::ExecutionCacheConfig;
use sui_config::genesis::{TokenAllocation, TokenDistributionScheduleBuilder};
#[cfg(msim)]
use sui_config::node::ExecutionTimeObserverConfig;
use sui_config::node::ExpensiveSafetyCheckConfig;
use sui_config::node::FundsWithdrawSchedulerType;
use sui_config::node::{AuthorityOverloadConfig, ConsensusTransactionPoolConfig};
use sui_config::transaction_deny_config::PeerDenySyncConfig;
use sui_protocol_config::{Chain, ProtocolConfig};
use sui_types::base_types::{AuthorityName, SuiAddress};
use sui_types::committee::{Committee, ProtocolVersion};
use sui_types::crypto::{
    AccountKeyPair, AuthorityKeyPair, KeypairTraits, PublicKey, get_key_pair_from_rng,
};
use sui_types::digests::ChainIdentifier;
use sui_types::object::Object;
use sui_types::supported_protocol_versions::SupportedProtocolVersions;
use sui_types::traffic_control::{PolicyConfig, RemoteFirewallConfig};

use consensus_config::ObserverParameters;

use tracing::warn;

use crate::genesis_config::{AccountConfig, DEFAULT_GAS_AMOUNT, ValidatorGenesisConfigBuilder};
use crate::genesis_config::{GenesisConfig, ValidatorGenesisConfig, ValidatorPqKeys};
use crate::network_config::NetworkConfig;
use crate::node_config_builder::ValidatorConfigBuilder;

pub type ValidatorObserverConfigCallback =
    Arc<dyn Fn(usize) -> Option<ObserverParameters> + Send + Sync + 'static>;

pub struct KeyPairWrapper {
    pub account_key_pair: AccountKeyPair,
    pub protocol_key_pair: Option<AuthorityKeyPair>,
}

impl Clone for KeyPairWrapper {
    fn clone(&self) -> Self {
        Self {
            account_key_pair: self.account_key_pair.copy(),
            protocol_key_pair: self.protocol_key_pair.as_ref().map(|k| k.copy()),
        }
    }
}

pub enum CommitteeConfig {
    Size(NonZeroUsize),
    Validators(Vec<ValidatorGenesisConfig>),
    AccountKeys(Vec<AccountKeyPair>),
    /// Indicates that a committee should be deterministically generated, using the provided rng
    /// as a source of randomness as well as generating deterministic network port information.
    Deterministic((NonZeroUsize, Option<Vec<KeyPairWrapper>>)),
}

pub type SupportedProtocolVersionsCallback = Arc<
    dyn Fn(
            usize,                 /* validator idx */
            Option<AuthorityName>, /* None for fullnode */
        ) -> SupportedProtocolVersions
        + Send
        + Sync
        + 'static,
>;

#[derive(Clone)]
pub enum ProtocolVersionsConfig {
    // use SYSTEM_DEFAULT
    Default,
    // Use one range for all validators.
    Global(SupportedProtocolVersions),
    // A closure that returns the versions for each validator.
    // TODO: This doesn't apply to fullnodes.
    PerValidator(SupportedProtocolVersionsCallback),
}

pub type GlobalStateHashV2EnabledCallback = Arc<dyn Fn(usize) -> bool + Send + Sync + 'static>;

#[derive(Clone)]
pub enum GlobalStateHashV2EnabledConfig {
    Global(bool),
    PerValidator(GlobalStateHashV2EnabledCallback),
}

pub type FundsWithdrawSchedulerTypeCallback =
    Arc<dyn Fn(usize) -> FundsWithdrawSchedulerType + Send + Sync + 'static>;

#[derive(Clone)]
pub enum FundsWithdrawSchedulerTypeConfig {
    Global(FundsWithdrawSchedulerType),
    PerValidator(FundsWithdrawSchedulerTypeCallback),
}

/// Closure for per-validator `peer_deny_sync_config`. Receives this validator's
/// authority name and the slice of all genesis-committee authority names, so the
/// caller can compute an allowlist that references peers (e.g. "trust everyone but
/// myself") without having to predict the keys ahead of time.
pub type PeerDenySyncConfigCallback =
    Arc<dyn Fn(AuthorityName, &[AuthorityName]) -> PeerDenySyncConfig + Send + Sync + 'static>;

pub struct ConfigBuilder<R = OsRng> {
    rng: Option<R>,
    config_directory: PathBuf,
    supported_protocol_versions_config: Option<ProtocolVersionsConfig>,
    chain_override: Option<Chain>,
    committee: CommitteeConfig,
    genesis_config: Option<GenesisConfig>,
    reference_gas_price: Option<u64>,
    additional_objects: Vec<Object>,
    jwk_fetch_interval: Option<Duration>,
    num_unpruned_validators: Option<usize>,
    disable_validator_object_pruning: bool,
    authority_overload_config: Option<AuthorityOverloadConfig>,
    consensus_transaction_pool_config: Option<ConsensusTransactionPoolConfig>,
    execution_cache_config: Option<ExecutionCacheConfig>,
    expensive_safety_check_config: Option<ExpensiveSafetyCheckConfig>,
    data_ingestion_dir: Option<PathBuf>,
    policy_config: Option<PolicyConfig>,
    firewall_config: Option<RemoteFirewallConfig>,
    global_state_hash_v2_enabled_config: Option<GlobalStateHashV2EnabledConfig>,
    funds_withdraw_scheduler_type_config: Option<FundsWithdrawSchedulerTypeConfig>,
    state_sync_config: Option<sui_config::p2p::StateSyncConfig>,
    peer_deny_sync_config: Option<PeerDenySyncConfigCallback>,
    #[cfg(msim)]
    execution_time_observer_config: Option<ExecutionTimeObserverConfig>,
    validator_observer_config: Option<ValidatorObserverConfigCallback>,
}

impl ConfigBuilder {
    pub fn new<P: AsRef<Path>>(config_directory: P) -> Self {
        // In test configuration, alternate scheduler types between validators
        // so that half use Eager and half use Naive. This allows testing both
        // scheduler implementations and catching any discrepancies via quorum comparison.
        let funds_withdraw_scheduler_type_config = if in_test_configuration() {
            Some(FundsWithdrawSchedulerTypeConfig::PerValidator(Arc::new(
                |idx| {
                    if idx % 2 == 0 {
                        FundsWithdrawSchedulerType::Eager
                    } else {
                        FundsWithdrawSchedulerType::Naive
                    }
                },
            )))
        } else {
            None
        };

        Self {
            rng: Some(OsRng),
            config_directory: config_directory.as_ref().into(),
            supported_protocol_versions_config: None,
            chain_override: None,
            // FIXME: A network with only 1 validator does not have liveness.
            // We need to change this. There are some tests that depend on it though.
            committee: CommitteeConfig::Size(NonZeroUsize::new(1).unwrap()),
            genesis_config: None,
            reference_gas_price: None,
            additional_objects: vec![],
            jwk_fetch_interval: None,
            num_unpruned_validators: None,
            disable_validator_object_pruning: false,
            authority_overload_config: None,
            consensus_transaction_pool_config: None,
            execution_cache_config: None,
            expensive_safety_check_config: None,
            data_ingestion_dir: None,
            policy_config: None,
            firewall_config: None,
            global_state_hash_v2_enabled_config: None,
            funds_withdraw_scheduler_type_config,
            state_sync_config: None,
            peer_deny_sync_config: None,
            #[cfg(msim)]
            execution_time_observer_config: None,
            validator_observer_config: None,
        }
    }

    pub fn new_with_temp_dir() -> Self {
        Self::new(mysten_common::tempdir().unwrap().keep())
    }
}

impl<R> ConfigBuilder<R> {
    pub fn committee(mut self, committee: CommitteeConfig) -> Self {
        self.committee = committee;
        self
    }

    pub fn committee_size(mut self, committee_size: NonZeroUsize) -> Self {
        self.committee = CommitteeConfig::Size(committee_size);
        self
    }

    pub fn deterministic_committee_size(mut self, committee_size: NonZeroUsize) -> Self {
        self.committee = CommitteeConfig::Deterministic((committee_size, None));
        self
    }

    pub fn deterministic_committee_validators(mut self, keys: Vec<KeyPairWrapper>) -> Self {
        self.committee = CommitteeConfig::Deterministic((
            NonZeroUsize::new(keys.len()).expect("Validator keys should be non empty"),
            Some(keys),
        ));
        self
    }

    pub fn with_validator_account_keys(mut self, keys: Vec<AccountKeyPair>) -> Self {
        self.committee = CommitteeConfig::AccountKeys(keys);
        self
    }

    pub fn with_validators(mut self, validators: Vec<ValidatorGenesisConfig>) -> Self {
        self.committee = CommitteeConfig::Validators(validators);
        self
    }

    pub fn with_genesis_config(mut self, genesis_config: GenesisConfig) -> Self {
        assert!(self.genesis_config.is_none(), "Genesis config already set");
        self.genesis_config = Some(genesis_config);
        self
    }

    pub fn with_chain_override(mut self, chain: Chain) -> Self {
        assert!(self.chain_override.is_none(), "Chain override already set");
        self.chain_override = Some(chain);
        self
    }

    pub fn with_num_unpruned_validators(mut self, n: usize) -> Self {
        self.num_unpruned_validators = Some(n);
        self
    }

    pub fn with_disable_validator_object_pruning(mut self) -> Self {
        self.disable_validator_object_pruning = true;
        self
    }

    pub fn with_jwk_fetch_interval(mut self, i: Duration) -> Self {
        self.jwk_fetch_interval = Some(i);
        self
    }

    pub fn with_data_ingestion_dir(mut self, path: PathBuf) -> Self {
        self.data_ingestion_dir = Some(path);
        self
    }

    pub fn with_reference_gas_price(mut self, reference_gas_price: u64) -> Self {
        self.reference_gas_price = Some(reference_gas_price);
        self
    }

    pub fn with_accounts(mut self, accounts: Vec<AccountConfig>) -> Self {
        self.get_or_init_genesis_config().accounts = accounts;
        self
    }

    pub fn with_chain_start_timestamp_ms(mut self, chain_start_timestamp_ms: u64) -> Self {
        self.get_or_init_genesis_config()
            .parameters
            .chain_start_timestamp_ms = chain_start_timestamp_ms;
        self
    }

    pub fn with_objects<I: IntoIterator<Item = Object>>(mut self, objects: I) -> Self {
        self.additional_objects.extend(objects);
        self
    }

    /// Gives each validator post-quantum keys that it registers at genesis. See
    /// `GenesisConfig::validator_pq_keys`.
    pub fn with_validator_pq_keys(mut self) -> Self {
        self.get_or_init_genesis_config().validator_pq_keys = true;
        self
    }

    pub fn with_epoch_duration(mut self, epoch_duration_ms: u64) -> Self {
        self.get_or_init_genesis_config()
            .parameters
            .epoch_duration_ms = epoch_duration_ms;
        self
    }

    pub fn with_protocol_version(mut self, protocol_version: ProtocolVersion) -> Self {
        self.get_or_init_genesis_config()
            .parameters
            .protocol_version = protocol_version;
        self
    }

    pub fn with_supported_protocol_versions(mut self, c: SupportedProtocolVersions) -> Self {
        self.supported_protocol_versions_config = Some(ProtocolVersionsConfig::Global(c));
        self
    }

    pub fn with_supported_protocol_version_callback(
        mut self,
        func: SupportedProtocolVersionsCallback,
    ) -> Self {
        self.supported_protocol_versions_config = Some(ProtocolVersionsConfig::PerValidator(func));
        self
    }

    pub fn with_supported_protocol_versions_config(mut self, c: ProtocolVersionsConfig) -> Self {
        self.supported_protocol_versions_config = Some(c);
        self
    }

    pub fn with_global_state_hash_v2_enabled(mut self, enabled: bool) -> Self {
        self.global_state_hash_v2_enabled_config =
            Some(GlobalStateHashV2EnabledConfig::Global(enabled));
        self
    }

    pub fn with_global_state_hash_v2_enabled_callback(
        mut self,
        func: GlobalStateHashV2EnabledCallback,
    ) -> Self {
        self.global_state_hash_v2_enabled_config =
            Some(GlobalStateHashV2EnabledConfig::PerValidator(func));
        self
    }

    pub fn with_global_state_hash_v2_enabled_config(
        mut self,
        c: GlobalStateHashV2EnabledConfig,
    ) -> Self {
        self.global_state_hash_v2_enabled_config = Some(c);
        self
    }

    pub fn with_funds_withdraw_scheduler_type(
        mut self,
        scheduler_type: FundsWithdrawSchedulerType,
    ) -> Self {
        self.funds_withdraw_scheduler_type_config =
            Some(FundsWithdrawSchedulerTypeConfig::Global(scheduler_type));
        self
    }

    pub fn with_funds_withdraw_scheduler_type_callback(
        mut self,
        func: FundsWithdrawSchedulerTypeCallback,
    ) -> Self {
        self.funds_withdraw_scheduler_type_config =
            Some(FundsWithdrawSchedulerTypeConfig::PerValidator(func));
        self
    }

    pub fn with_funds_withdraw_scheduler_type_config(
        mut self,
        c: FundsWithdrawSchedulerTypeConfig,
    ) -> Self {
        self.funds_withdraw_scheduler_type_config = Some(c);
        self
    }

    #[cfg(msim)]
    pub fn with_execution_time_observer_config(mut self, c: ExecutionTimeObserverConfig) -> Self {
        self.execution_time_observer_config = Some(c);
        self
    }

    pub fn with_validator_observer_config(mut self, c: ValidatorObserverConfigCallback) -> Self {
        self.validator_observer_config = Some(c);
        self
    }

    pub fn with_authority_overload_config(mut self, c: AuthorityOverloadConfig) -> Self {
        self.authority_overload_config = Some(c);
        self
    }

    pub fn with_consensus_transaction_pool_config(
        mut self,
        config: ConsensusTransactionPoolConfig,
    ) -> Self {
        self.consensus_transaction_pool_config = Some(config);
        self
    }

    pub fn with_execution_cache_config(mut self, c: ExecutionCacheConfig) -> Self {
        self.execution_cache_config = Some(c);
        self
    }

    pub fn with_expensive_safety_check_config(mut self, c: ExpensiveSafetyCheckConfig) -> Self {
        self.expensive_safety_check_config = Some(c);
        self
    }

    pub fn with_policy_config(mut self, config: Option<PolicyConfig>) -> Self {
        self.policy_config = config;
        self
    }

    pub fn with_firewall_config(mut self, config: Option<RemoteFirewallConfig>) -> Self {
        self.firewall_config = config;
        self
    }

    pub fn rng<N: rand::RngCore + rand::CryptoRng>(self, rng: N) -> ConfigBuilder<N> {
        ConfigBuilder {
            rng: Some(rng),
            config_directory: self.config_directory,
            supported_protocol_versions_config: self.supported_protocol_versions_config,
            committee: self.committee,
            genesis_config: self.genesis_config,
            chain_override: self.chain_override,
            reference_gas_price: self.reference_gas_price,
            additional_objects: self.additional_objects,
            num_unpruned_validators: self.num_unpruned_validators,
            disable_validator_object_pruning: self.disable_validator_object_pruning,
            jwk_fetch_interval: self.jwk_fetch_interval,
            authority_overload_config: self.authority_overload_config,
            consensus_transaction_pool_config: self.consensus_transaction_pool_config,
            execution_cache_config: self.execution_cache_config,
            expensive_safety_check_config: self.expensive_safety_check_config,
            data_ingestion_dir: self.data_ingestion_dir,
            policy_config: self.policy_config,
            firewall_config: self.firewall_config,
            global_state_hash_v2_enabled_config: self.global_state_hash_v2_enabled_config,
            funds_withdraw_scheduler_type_config: self.funds_withdraw_scheduler_type_config,
            state_sync_config: self.state_sync_config,
            peer_deny_sync_config: self.peer_deny_sync_config,
            #[cfg(msim)]
            execution_time_observer_config: self.execution_time_observer_config,
            validator_observer_config: self.validator_observer_config,
        }
    }

    pub fn with_state_sync_config(mut self, config: sui_config::p2p::StateSyncConfig) -> Self {
        self.state_sync_config = Some(config);
        self
    }

    /// Per-validator hook for `peer_deny_sync_config`. The closure is called once
    /// per validator after all genesis-committee authority names are known, so the
    /// caller can compute an allowlist that references peers (e.g. "trust everyone
    /// but myself").
    pub fn with_peer_deny_sync_config_per_validator(
        mut self,
        f: PeerDenySyncConfigCallback,
    ) -> Self {
        self.peer_deny_sync_config = Some(f);
        self
    }

    fn get_or_init_genesis_config(&mut self) -> &mut GenesisConfig {
        if self.genesis_config.is_none() {
            self.genesis_config = Some(GenesisConfig::for_local_testing());
        }
        self.genesis_config.as_mut().unwrap()
    }
}

impl<R: rand::RngCore + rand::CryptoRng> ConfigBuilder<R> {
    //TODO right now we always randomize ports, we may want to have a default port configuration
    pub fn build(self) -> NetworkConfig {
        let committee = self.committee;

        let mut rng = self.rng.unwrap();
        let mut validators = match committee {
            CommitteeConfig::Size(size) => {
                // We always get fixed protocol keys from this function (which is isolated from
                // external test randomness because it uses a fixed seed). Necessary because some
                // tests call `make_tx_certs_and_signed_effects`, which locally forges a cert using
                // this same committee.
                let (_, keys) = Committee::new_simple_test_committee_of_size(size.into());

                keys.into_iter()
                    .map(|authority_key| {
                        let mut builder = ValidatorGenesisConfigBuilder::new()
                            .with_protocol_key_pair(authority_key);
                        if let Some(rgp) = self.reference_gas_price {
                            builder = builder.with_gas_price(rgp);
                        }
                        builder.build(&mut rng)
                    })
                    .collect::<Vec<_>>()
            }

            CommitteeConfig::Validators(v) => v,

            CommitteeConfig::AccountKeys(keys) => {
                // See above re fixed protocol keys
                let (_, protocol_keys) = Committee::new_simple_test_committee_of_size(keys.len());
                keys.into_iter()
                    .zip_debug_eq(protocol_keys)
                    .map(|(account_key, protocol_key)| {
                        let mut builder = ValidatorGenesisConfigBuilder::new()
                            .with_protocol_key_pair(protocol_key)
                            .with_account_key_pair(account_key);
                        if let Some(rgp) = self.reference_gas_price {
                            builder = builder.with_gas_price(rgp);
                        }
                        builder.build(&mut rng)
                    })
                    .collect::<Vec<_>>()
            }
            CommitteeConfig::Deterministic((size, key_pair_wrappers)) => {
                // If no keys are provided, generate them.
                let keys = key_pair_wrappers.unwrap_or_else(|| {
                    (0..size.get())
                        .map(|_| KeyPairWrapper {
                            account_key_pair: get_key_pair_from_rng(&mut rng).1,
                            protocol_key_pair: None,
                        })
                        .collect()
                });

                let mut configs = vec![];
                for (i, key) in keys.into_iter().enumerate() {
                    let port_offset = 8000 + i * 10;
                    let mut builder = ValidatorGenesisConfigBuilder::new()
                        .with_ip("127.0.0.1".to_owned())
                        .with_account_key_pair(key.account_key_pair)
                        .with_deterministic_ports(port_offset as u16);
                    if let Some(protocol_key_pair) = key.protocol_key_pair {
                        builder = builder.with_protocol_key_pair(protocol_key_pair);
                    }
                    if let Some(rgp) = self.reference_gas_price {
                        builder = builder.with_gas_price(rgp);
                    }
                    configs.push(builder.build(&mut rng));
                }
                configs
            }
        };

        // A per-validator setting cannot vary across a single validator, so a caller that sets
        // one expects a larger committee.
        if validators.len() == 1 {
            const MSG: &str = "is per-validator but the committee has a single validator";
            assert!(
                !matches!(
                    self.supported_protocol_versions_config,
                    Some(ProtocolVersionsConfig::PerValidator(_))
                ),
                "supported protocol versions {MSG}"
            );
            assert!(
                !matches!(
                    self.global_state_hash_v2_enabled_config,
                    Some(GlobalStateHashV2EnabledConfig::PerValidator(_))
                ),
                "global state hash v2 {MSG}"
            );
            assert!(
                self.peer_deny_sync_config.is_none(),
                "peer deny sync config {MSG}"
            );
        }

        let genesis_config = self
            .genesis_config
            .unwrap_or_else(GenesisConfig::for_local_testing);

        if genesis_config.validator_pq_keys {
            // A protocol config override for testnet or mainnet turns off the flags that these
            // keys need. Genesis checks the keys against the protocol config of the chain that
            // `SUI_PROTOCOL_CONFIG_CHAIN_OVERRIDE` names, and the nodes read them for the chain of
            // their override, so both chains must accept them.
            let genesis_chain = ChainIdentifier::default().chain();
            let node_chain = self.chain_override.unwrap_or(genesis_chain);
            let protocol_version = genesis_config.parameters.protocol_version;
            let accepts_pq_keys = |chain| {
                ProtocolConfig::get_for_version_if_supported(protocol_version, chain).is_some_and(
                    |config| {
                        config.validator_pq_pubkeys() && config.consensus_pq_block_signatures()
                    },
                )
            };
            match [genesis_chain, node_chain]
                .into_iter()
                .find(|chain| !accepts_pq_keys(*chain))
            {
                None => {
                    for validator in &mut validators {
                        if validator.pq_keys.is_none() {
                            validator.pq_keys = Some(Box::new(ValidatorPqKeys::generate(
                                &validator.worker_key_pair,
                                &mut rng,
                            )));
                        }
                    }
                }
                Some(chain) => warn!(
                    "Genesis gives the validators no post-quantum keys: protocol version {} on \
                     {chain:?} does not accept them",
                    protocol_version.as_u64()
                ),
            }
        }

        let (account_keys, allocations) = genesis_config.generate_accounts(&mut rng).unwrap();

        let token_distribution_schedule = {
            let mut builder = TokenDistributionScheduleBuilder::new();
            for allocation in allocations {
                builder.add_allocation(allocation);
            }
            // Add allocations for each validator
            for validator in &validators {
                let account_key: PublicKey = validator.account_key_pair.public();
                let address = SuiAddress::from(&account_key);
                // Give each validator some gas so they can pay for their transactions.
                let gas_coin = TokenAllocation {
                    recipient_address: address,
                    amount_mist: DEFAULT_GAS_AMOUNT,
                    staked_with_validator: None,
                };
                let stake = TokenAllocation {
                    recipient_address: address,
                    amount_mist: validator.stake,
                    staked_with_validator: Some(address),
                };
                builder.add_allocation(gas_coin);
                builder.add_allocation(stake);
            }
            builder.build()
        };

        let genesis = {
            let mut builder = sui_genesis_builder::Builder::new()
                .with_parameters(genesis_config.parameters)
                .add_objects(self.additional_objects);

            for (i, validator) in validators.iter().enumerate() {
                let name = validator
                    .name
                    .clone()
                    .unwrap_or(format!("validator-{i}").to_string());
                builder = builder.add_genesis_validator(validator.to_validator_info(name));
            }

            builder = builder.with_token_distribution_schedule(token_distribution_schedule);

            for validator in &validators {
                builder = builder.add_validator_signature(&validator.key_pair);
            }

            builder.build()
        };

        let all_authority_names: Vec<AuthorityName> = validators
            .iter()
            .map(|v| v.key_pair.public().into())
            .collect();
        let validator_configs = validators
            .into_iter()
            .enumerate()
            .map(|(idx, validator)| {
                let mut builder = ValidatorConfigBuilder::new()
                    .with_config_directory(self.config_directory.clone())
                    .with_policy_config(self.policy_config.clone())
                    .with_firewall_config(self.firewall_config.clone());

                if let Some(chain) = self.chain_override {
                    builder = builder.with_chain_override(chain);
                }

                if let Some(jwk_fetch_interval) = self.jwk_fetch_interval {
                    builder = builder.with_jwk_fetch_interval(jwk_fetch_interval);
                }

                if let Some(authority_overload_config) = &self.authority_overload_config {
                    builder =
                        builder.with_authority_overload_config(authority_overload_config.clone());
                }

                if let Some(config) = &self.consensus_transaction_pool_config {
                    builder = builder.with_consensus_transaction_pool_config(config.clone());
                }

                if let Some(execution_cache_config) = &self.execution_cache_config {
                    builder = builder.with_execution_cache_config(execution_cache_config.clone());
                }

                if let Some(config) = &self.expensive_safety_check_config {
                    builder = builder.with_expensive_safety_check_config(config.clone());
                }

                if let Some(path) = &self.data_ingestion_dir {
                    builder = builder.with_data_ingestion_dir(path.clone());
                }

                if let Some(state_sync_config) = &self.state_sync_config {
                    builder = builder.with_state_sync_config(state_sync_config.clone());
                }

                #[cfg(msim)]
                if let Some(execution_time_observer_config) = &self.execution_time_observer_config {
                    builder = builder.with_execution_time_observer_config(
                        execution_time_observer_config.clone(),
                    );
                }

                if let Some(spvc) = &self.supported_protocol_versions_config {
                    let supported_versions = match spvc {
                        ProtocolVersionsConfig::Default => {
                            SupportedProtocolVersions::SYSTEM_DEFAULT
                        }
                        ProtocolVersionsConfig::Global(v) => *v,
                        ProtocolVersionsConfig::PerValidator(func) => {
                            func(idx, Some(validator.key_pair.public().into()))
                        }
                    };
                    builder = builder.with_supported_protocol_versions(supported_versions);
                }
                if let Some(acc_v2_config) = &self.global_state_hash_v2_enabled_config {
                    let global_state_hash_v2_enabled: bool = match acc_v2_config {
                        GlobalStateHashV2EnabledConfig::Global(enabled) => *enabled,
                        GlobalStateHashV2EnabledConfig::PerValidator(func) => func(idx),
                    };
                    builder =
                        builder.with_global_state_hash_v2_enabled(global_state_hash_v2_enabled);
                }
                if let Some(scheduler_type_config) = &self.funds_withdraw_scheduler_type_config {
                    let scheduler_type = match scheduler_type_config {
                        FundsWithdrawSchedulerTypeConfig::Global(t) => *t,
                        FundsWithdrawSchedulerTypeConfig::PerValidator(func) => func(idx),
                    };
                    builder = builder.with_funds_withdraw_scheduler_type(scheduler_type);
                }
                if let Some(observer_config_fn) = &self.validator_observer_config
                    && let Some(observer_config) = observer_config_fn(idx)
                {
                    builder = builder.with_observer_config(observer_config);
                }
                if let Some(num_unpruned_validators) = self.num_unpruned_validators
                    && idx < num_unpruned_validators
                {
                    builder = builder.with_unpruned_checkpoints();
                }
                if self.disable_validator_object_pruning {
                    builder = builder.with_disable_object_pruning();
                }
                if let Some(peer_deny_sync_cb) = &self.peer_deny_sync_config {
                    let this_authority: AuthorityName = validator.key_pair.public().into();
                    builder = builder.with_peer_deny_sync_config(peer_deny_sync_cb(
                        this_authority,
                        &all_authority_names,
                    ));
                }
                builder.build(validator, genesis.clone())
            })
            .collect();
        NetworkConfig {
            validator_configs,
            genesis,
            account_keys,
        }
    }
}

#[cfg(test)]
mod tests {
    use sui_config::node::Genesis;

    #[test]
    fn serialize_genesis_config_in_place() {
        let dir = tempfile::TempDir::new().unwrap();
        let network_config = crate::network_config_builder::ConfigBuilder::new(&dir).build();
        let genesis = network_config.genesis;

        let g = Genesis::new(genesis);

        let mut s = serde_yaml::to_string(&g).unwrap();
        let loaded_genesis: Genesis = serde_yaml::from_str(&s).unwrap();
        loaded_genesis
            .genesis()
            .unwrap()
            .checkpoint_contents()
            .digest(); // cache digest before comparing.
        assert_eq!(g, loaded_genesis);

        // If both in-place and file location are provided, prefer the in-place variant
        s.push_str("\ngenesis-file-location: path/to/file");
        let loaded_genesis: Genesis = serde_yaml::from_str(&s).unwrap();
        loaded_genesis
            .genesis()
            .unwrap()
            .checkpoint_contents()
            .digest(); // cache digest before comparing.
        assert_eq!(g, loaded_genesis);
    }

    #[test]
    fn load_genesis_config_from_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let genesis_config = Genesis::new_from_file(file.path());

        let dir = tempfile::TempDir::new().unwrap();
        let network_config = crate::network_config_builder::ConfigBuilder::new(&dir).build();
        let genesis = network_config.genesis;
        genesis.save(file.path()).unwrap();

        let loaded_genesis = genesis_config.genesis().unwrap();
        loaded_genesis.checkpoint_contents().digest(); // cache digest before comparing.
        assert_eq!(&genesis, loaded_genesis);
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;
    use sui_config::genesis::Genesis;
    use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
    use sui_types::epoch_data::EpochData;
    use sui_types::execution_params::ExecutionOrEarlyError;
    use sui_types::in_memory_storage::InMemoryStorage;
    use sui_types::metrics::ExecutionMetrics;
    use sui_types::sui_system_state::SuiSystemStateTrait;
    use sui_types::transaction::CheckedInputObjects;

    #[test]
    fn roundtrip() {
        let dir = tempfile::TempDir::new().unwrap();
        let network_config = crate::network_config_builder::ConfigBuilder::new(&dir).build();
        let genesis = network_config.genesis;

        let s = serde_yaml::to_string(&genesis).unwrap();
        let from_s: Genesis = serde_yaml::from_str(&s).unwrap();
        // cache the digest so that the comparison succeeds.
        from_s.checkpoint_contents().digest();
        assert_eq!(genesis, from_s);
    }

    // Each validator gets the keys in its node config and registers them at genesis, unless the
    // protocol config of the chain of the nodes does not accept them.
    // `SUI_PROTOCOL_CONFIG_CHAIN_OVERRIDE`, which a CI simtest step sets to mainnet, turns the
    // keys off for the first network.
    #[test]
    #[cfg_attr(msim, ignore)]
    fn validator_pq_keys() {
        use crate::network_config_builder::ConfigBuilder;
        use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;

        let network_config = ConfigBuilder::new_with_temp_dir()
            .with_validator_pq_keys()
            .build();
        let genesis = &network_config.genesis;
        let committee = genesis
            .sui_system_object()
            .into_epoch_start_state_with_pq_pubkeys(&genesis.objects())
            .unwrap()
            .get_consensus_committee_with_pq_block_keys();
        for config in &network_config.validator_configs {
            assert!(config.pq_network_key().is_some());
            let worker_key = config
                .consensus_protocol_key_pair()
                .pq_key()
                .unwrap()
                .public();
            let (_, authority) = committee
                .authorities()
                .find(|(_, a)| a.authority_name.to_bytes() == config.protocol_public_key().as_ref())
                .unwrap();
            assert_eq!(authority.pq_protocol_key, Some(worker_key));
        }

        let network_config = ConfigBuilder::new_with_temp_dir()
            .with_validator_pq_keys()
            .with_chain_override(Chain::Testnet)
            .build();
        for config in &network_config.validator_configs {
            assert!(config.pq_network_key().is_none());
            assert!(config.consensus_protocol_key_pair().pq_key().is_none());
        }
    }

    #[test]
    fn genesis_transaction() {
        let builder = crate::network_config_builder::ConfigBuilder::new_with_temp_dir();
        let network_config = builder.build();
        let genesis = network_config.genesis;
        let protocol_version = ProtocolVersion::new(genesis.sui_system_object().protocol_version());
        let protocol_config = ProtocolConfig::get_for_version(protocol_version, Chain::Unknown);

        let genesis_transaction = genesis.transaction().clone();

        let genesis_digest = *genesis_transaction.digest();

        let silent = true;
        let executor = sui_execution::executor(&protocol_config, silent)
            .expect("Creating an executor should not fail here");

        // Use a throwaway metrics registry for genesis transaction execution.
        let registry = prometheus::Registry::new();
        let metrics = Arc::new(ExecutionMetrics::new(&registry));
        let expensive_checks = false;
        let epoch = EpochData::new_test();
        let transaction_data = &genesis_transaction.data().intent_message().value;
        let (kind, signer, mut gas_data) = transaction_data.execution_parts();
        gas_data.payment = vec![];
        let input_objects = CheckedInputObjects::new_for_genesis(vec![]);

        let (_inner_temp_store, _, effects, _timings, _execution_error) = executor
            .execute_transaction_to_effects(
                &InMemoryStorage::new(Vec::new()),
                &protocol_config,
                metrics,
                expensive_checks,
                ExecutionOrEarlyError::ok(None),
                &epoch.epoch_id(),
                epoch.epoch_start_timestamp(),
                input_objects,
                sui_types::base_types::SystemObjectVersions::empty(),
                // The genesis transaction cannot withdraw object funds, so there are never
                // unsettled withdrawals for it to account for.
                &sui_types::accumulator_root::EmptyUnsettledObjectFunds,
                gas_data,
                0, // reference gas price: unused, the genesis transaction is unmetered
                kind,
                None, // compat_args
                signer,
                genesis_digest,
                &mut None,
            );

        assert_eq!(&effects, genesis.effects());
    }
}
