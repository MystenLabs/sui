// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use anemo::AuthPrivateKey;
use anemo::AuthPublicKey;
use anemo::Authentication;
use anemo::KnownPeers;
use anemo::Network;
use anemo::NetworkRef;
use anemo::PeerId;
use anemo_tower::callback::CallbackLayer;
use anemo_tower::trace::DefaultMakeSpan;
use anemo_tower::trace::DefaultOnFailure;
use anemo_tower::trace::TraceLayer;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use arc_swap::ArcSwap;
use fastcrypto_zkp::bn254::zk_login::JwkId;
use fastcrypto_zkp::bn254::zk_login::OIDCProvider;
use futures::FutureExt;
use futures::future::BoxFuture;
use mysten_common::debug_fatal;
use mysten_common::in_test_configuration;
use prometheus::Registry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
#[cfg(msim)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};
use sui_core::admission_queue::{
    AdmissionQueueContext, AdmissionQueueManager, AdmissionQueueMetrics,
};
use sui_core::authority::ExecutionEnv;
use sui_core::authority::authority_store_tables::AuthorityPerpetualTablesOptions;
use sui_core::authority::backpressure::BackpressureManager;
use sui_core::authority::epoch_start_configuration::EpochFlag;
use sui_core::authority::execution_time_estimator::ExecutionTimeObserver;
use sui_core::consensus_adapter::ConsensusClient;
use sui_core::consensus_manager::UpdatableConsensusClient;
use sui_core::consensus_transaction_pool::TransactionPoolContext;
use sui_core::epoch::randomness::RandomnessManager;
use sui_core::execution_cache::build_execution_cache;
use sui_core::randomness_round_receiver::{RandomnessRoundReceiver, RandomnessRoundReceiverHandle};
use sui_network::endpoint_manager::{AddressSource, EndpointId};
use sui_network::validator::server::SUI_TLS_SERVER_NAME;
use sui_types::full_checkpoint_content::{Checkpoint, LocallyBuiltCheckpoint};
use sui_types::node_role::NodeRole;

use sui_core::global_state_hasher::GlobalStateHashMetrics;
use sui_core::storage::RestReadStore;
use sui_network::randomness;
use sui_rpc_api::ServerVersion;
use sui_rpc_api::subscription::SubscriptionService;
use sui_rpc_api::subscription::SubscriptionTip;
use sui_types::base_types::ConciseableName;
use sui_types::crypto::RandomnessRound;
use sui_types::digests::{
    ChainIdentifier, CheckpointDigest, TransactionDigest, TransactionEffectsDigest,
};
use sui_types::messages_consensus::AuthorityCapabilitiesV2;
use sui_types::sui_system_state::SuiSystemState;
use tap::tap::TapFallible;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tower::ServiceBuilder;
use tracing::{Instrument, error_span, info};
use tracing::{debug, error, warn};

// Logs at debug level in test configuration, info level otherwise.
// JWK logs cause significant volume in tests, but are insignificant in prod,
// so we keep them at info
macro_rules! jwk_log {
    ($($arg:tt)+) => {
        if in_test_configuration() {
            debug!($($arg)+);
        } else {
            info!($($arg)+);
        }
    };
}

use fastcrypto_zkp::bn254::zk_login::JWK;
pub use handle::SuiNodeHandle;
use mysten_metrics::{RegistryService, spawn_monitored_task};
use mysten_service::server_timing::server_timing_middleware;
use sui_config::node::{DBCheckpointConfig, RunWithRange};
use sui_config::node::{ForkCrashBehavior, ForkRecoveryConfig};
use sui_config::transaction_deny_config::TransactionDenyRules;
use sui_config::{ConsensusConfig, NodeConfig, RpcConfig};
use sui_core::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use sui_core::authority::authority_store_tables::AuthorityPerpetualTables;
use sui_core::authority::epoch_start_configuration::EpochStartConfigTrait;
use sui_core::authority::epoch_start_configuration::EpochStartConfiguration;
use sui_core::authority::epoch_start_configuration::new_epoch_start_system_state;
use sui_core::authority::submitted_transaction_cache::SubmittedTransactionCacheMetrics;
use sui_core::authority_aggregator::{AuthorityAggregator, ClientIdentitySource};
use sui_core::authority_server::{UserSubmissionPath, ValidatorService, ValidatorServiceMetrics};
use sui_core::checkpoints::checkpoint_executor::metrics::CheckpointExecutorMetrics;
use sui_core::checkpoints::checkpoint_executor::{CheckpointExecutor, StopReason};
use sui_core::checkpoints::{
    CheckpointMetrics, CheckpointOutput, CheckpointService, CheckpointStore,
    LocallyBuiltCheckpointPublisher, LocallyExecutedTransactionPublisher, LogCheckpointOutput,
    SendCheckpointToStateSync, SubmitCheckpointToConsensus,
};
use sui_core::consensus_adapter::{ConsensusAdapter, ConsensusAdapterMetrics};
use sui_core::consensus_manager::ConsensusManager;
use sui_core::consensus_throughput_calculator::ConsensusThroughputCalculator;
use sui_core::consensus_validator::{SuiTxValidator, SuiTxValidatorMetrics};
use sui_core::db_checkpoint_handler::DBCheckpointHandler;
use sui_core::epoch::committee_store::CommitteeStore;
use sui_core::epoch::consensus_store_pruner::ConsensusStorePruner;
use sui_core::epoch::epoch_metrics::EpochMetrics;
use sui_core::epoch::reconfiguration::ReconfigurationInitiator;
use sui_core::global_state_hasher::GlobalStateHasher;
use sui_core::module_cache_metrics::ResolverMetrics;
use sui_core::overload_monitor::overload_monitor;
use sui_core::rpc_store_embed::EmbeddedRpcStore;
use sui_core::signature_verifier::SignatureVerifierMetrics;
use sui_core::storage::RocksDbStore;
use sui_core::storage::RpcStoreReadStore;
use sui_core::transaction_deny_config_manager::{
    check_share_limits, omits_signature_schemes, shareable_rules,
};
use sui_core::transaction_orchestrator::TransactionOrchestrator;
use sui_core::{
    authority::{AuthorityState, AuthorityStore},
    authority_client::NetworkAuthorityClient,
};
use sui_macros::fail_point;
use sui_macros::{fail_point_arg, fail_point_async, replay_log};
use sui_network::api::ValidatorServer;
use sui_network::discovery;
use sui_network::endpoint_manager::EndpointManager;
use sui_network::state_sync;
use sui_network::validator::server::ServerBuilder;
use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
use sui_snapshot::uploader::StateSnapshotUploader;
use sui_types::base_types::{AuthorityName, EpochId};
use sui_types::committee::{Committee, CommitteeTrait};
use sui_types::crypto::KeypairTraits;
use sui_types::error::{SuiError, SuiResult};
use sui_types::messages_consensus::{ConsensusTransaction, check_total_jwk_size};
use sui_types::storage::RpcStateReader;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;
use sui_types::sui_system_state::validator_pq_pubkey::{
    ValidatorPqPubkeyRole, ValidatorPqPublicKey,
};
use sui_types::supported_protocol_versions::SupportedProtocolVersions;
use typed_store::DBMetrics;
use typed_store::rocks::default_db_options;

use crate::metrics::{GrpcMetrics, SuiNodeMetrics};

pub mod address_prober;
pub mod admin;
pub mod db_shell;
mod handle;
pub mod metrics;

pub struct ValidatorComponents {
    validator_server_handle: Option<ValidatorGrpcServer>,
    validator_overload_monitor_handle: Option<JoinHandle<()>>,
    consensus_manager: Arc<ConsensusManager>,
    consensus_store_pruner: ConsensusStorePruner,
    consensus_adapter: Arc<ConsensusAdapter>,
    checkpoint_metrics: Arc<CheckpointMetrics>,
    sui_tx_validator_metrics: Arc<SuiTxValidatorMetrics>,
    admission_queue: Option<AdmissionQueueContext>,
    transaction_pool_context: Option<Arc<TransactionPoolContext>>,
}

pub struct P2pComponents {
    p2p_network: Network,
    known_peers: HashMap<PeerId, String>,
    discovery_handle: discovery::Handle,
    state_sync_handle: state_sync::Handle,
    randomness_handle: randomness::Handle,
    endpoint_manager: EndpointManager,
}

#[cfg(msim)]
mod simulator {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use sui_types::error::SuiErrorKind;

    use super::*;
    pub(super) struct SimState {
        pub sim_node: sui_simulator::runtime::NodeHandle,
        pub sim_safe_mode_expected: AtomicBool,
        _leak_detector: sui_simulator::NodeLeakDetector,
    }

    impl Default for SimState {
        fn default() -> Self {
            Self {
                sim_node: sui_simulator::runtime::NodeHandle::current(),
                sim_safe_mode_expected: AtomicBool::new(false),
                _leak_detector: sui_simulator::NodeLeakDetector::new(),
            }
        }
    }

    type JwkInjector = dyn Fn(AuthorityName, &OIDCProvider) -> SuiResult<Vec<(JwkId, JWK)>>
        + Send
        + Sync
        + 'static;

    fn default_fetch_jwks(
        _authority: AuthorityName,
        _provider: &OIDCProvider,
    ) -> SuiResult<Vec<(JwkId, JWK)>> {
        use fastcrypto_zkp::bn254::zk_login::parse_jwks;
        // Just load a default Twitch jwk for testing.
        parse_jwks(
            sui_types::zk_login_util::DEFAULT_JWK_BYTES,
            &OIDCProvider::Twitch,
            true,
        )
        .map_err(|_| SuiErrorKind::JWKRetrievalError.into())
    }

    static JWK_INJECTOR: Mutex<Option<Arc<JwkInjector>>> = Mutex::new(None);

    pub(super) fn get_jwk_injector() -> Arc<JwkInjector> {
        JWK_INJECTOR
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| Arc::new(default_fetch_jwks))
    }

    pub fn set_jwk_injector(injector: Arc<JwkInjector>) {
        *JWK_INJECTOR.lock().unwrap() = Some(injector);
    }
}

#[cfg(msim)]
pub use simulator::set_jwk_injector;
#[cfg(msim)]
use simulator::*;
use sui_core::authority::authority_store_pruner::PrunerWatermarks;
use sui_core::{
    consensus_handler::ConsensusHandlerInitializer, safe_client::SafeClientMetricsBase,
};

const DEFAULT_GRPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
const VALIDATOR_GRPC_SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

/// How long after reconfiguration every reference to the previous epoch's store must be gone.
/// The longest legitimate holder is an RPC handler on a fullnode waiting up to the local
/// execution timeout (10s) for a transaction to be checkpointed. Simtests use a shorter period
/// so that the check is exercised even by tests with short epochs.
fn epoch_store_release_grace_period() -> Duration {
    if cfg!(msim) {
        Duration::from_secs(15)
    } else {
        Duration::from_secs(60)
    }
}

pub struct SuiNode {
    config: NodeConfig,
    validator_components: Mutex<Option<ValidatorComponents>>,

    /// The http servers responsible for serving RPC traffic.
    #[allow(unused)]
    http_servers: HttpServers,

    state: Arc<AuthorityState>,
    transaction_orchestrator: Option<Arc<TransactionOrchestrator<NetworkAuthorityClient>>>,
    registry_service: RegistryService,
    metrics: Arc<SuiNodeMetrics>,
    checkpoint_metrics: Arc<CheckpointMetrics>,

    p2p_network: NetworkRef,
    /// The peers of the p2p network and the keys they have to authenticate with.
    p2p_known_peers: KnownPeers,
    _discovery: discovery::Handle,
    _connection_monitor_handle: mysten_network::anemo_connection_monitor::ConnectionMonitorHandle,
    state_sync_handle: state_sync::Handle,
    randomness_handle: randomness::Handle,
    checkpoint_store: Arc<CheckpointStore>,
    global_state_hasher: Mutex<Option<Arc<GlobalStateHasher>>>,

    /// Broadcast channel to send the starting system state for the next epoch.
    end_of_epoch_channel: broadcast::Sender<SuiSystemState>,

    /// EndpointManager for updating peer network addresses.
    endpoint_manager: EndpointManager,

    /// Handle to the discovery-shared address prober (`None` when disabled).
    address_prober: Option<address_prober::Handle>,

    backpressure_manager: Arc<BackpressureManager>,

    _db_checkpoint_handle: Option<tokio::sync::broadcast::Sender<()>>,

    #[cfg(msim)]
    sim_state: SimState,

    _state_snapshot_uploader_handle: Option<broadcast::Sender<()>>,
    // Channel to allow signaling upstream to shutdown sui-node
    shutdown_channel_tx: broadcast::Sender<Option<RunWithRange>>,

    /// Handle shared with RandomnessManager and the consensus layer.
    randomness_receiver_handle: Arc<RandomnessRoundReceiverHandle>,

    /// Per-epoch consensus transaction pool handoff, shared between the RPC
    /// server and ConsensusManager (`Some` only in pull-based submission mode).
    transaction_pool_context: Option<Arc<TransactionPoolContext>>,

    consensus_adapter_metrics: OnceLock<ConsensusAdapterMetrics>,

    /// AuthorityAggregator of the network, created at start and beginning of each epoch.
    /// Use ArcSwap so that we could mutate it without taking mut reference.
    // TODO: Eventually we can make this auth aggregator a shared reference so that this
    // update will automatically propagate to other uses.
    auth_agg: Arc<ArcSwap<AuthorityAggregator<NetworkAuthorityClient>>>,

    subscription_service_checkpoint_sender: Option<tokio::sync::broadcast::Sender<Arc<Checkpoint>>>,

    /// Publishes the checkpoints this validator builds to its RPC server's
    /// subscriptions; present when `rpc.enable-validator-rpc` is set.
    /// Handed to the checkpoint service of every epoch.
    locally_built_checkpoint_publisher: Option<LocallyBuiltCheckpointPublisher>,

    /// The embedded `sui-rpc-store`, present when the node is a fullnode
    /// with indexing enabled. Held for the node's lifetime so its tip
    /// indexer keeps running (dropping it aborts the indexer). Exposed
    /// through [`SuiNode::embedded_rpc_store`] for introspection.
    embedded_rpc_store: Option<EmbeddedRpcStore>,
}

impl fmt::Debug for SuiNode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("SuiNode")
            .field("name", &self.state.name.concise())
            .finish()
    }
}

static MAX_JWK_KEYS_PER_FETCH: usize = 100;

impl SuiNode {
    pub async fn start(
        config: NodeConfig,
        registry_service: RegistryService,
    ) -> Result<Arc<SuiNode>> {
        Self::start_async(
            config,
            registry_service,
            ServerVersion::new("sui-node", "unknown"),
            None,
        )
        .await
    }

    fn start_jwk_updater(
        config: &NodeConfig,
        metrics: Arc<SuiNodeMetrics>,
        authority: AuthorityName,
        epoch_store: Arc<AuthorityPerEpochStore>,
        consensus_adapter: Arc<ConsensusAdapter>,
    ) {
        let epoch = epoch_store.epoch();

        let supported_providers = config
            .zklogin_oauth_providers
            .get(&epoch_store.get_chain_identifier().chain())
            .unwrap_or(&BTreeSet::new())
            .iter()
            .map(|s| OIDCProvider::from_str(s).expect("Invalid provider string"))
            .collect::<Vec<_>>();

        let fetch_interval = Duration::from_secs(config.jwk_fetch_interval_seconds);

        info!(
            ?fetch_interval,
            "Starting JWK updater tasks with supported providers: {:?}", supported_providers
        );

        fn validate_jwk(
            metrics: &Arc<SuiNodeMetrics>,
            provider: &OIDCProvider,
            id: &JwkId,
            jwk: &JWK,
        ) -> bool {
            let Ok(iss_provider) = OIDCProvider::from_iss(&id.iss) else {
                warn!(
                    "JWK iss {:?} (retrieved from {:?}) is not a valid provider",
                    id.iss, provider
                );
                metrics
                    .invalid_jwks
                    .with_label_values(&[&provider.to_string()])
                    .inc();
                return false;
            };

            if iss_provider != *provider {
                warn!(
                    "JWK iss {:?} (retrieved from {:?}) does not match provider {:?}",
                    id.iss, provider, iss_provider
                );
                metrics
                    .invalid_jwks
                    .with_label_values(&[&provider.to_string()])
                    .inc();
                return false;
            }

            if !check_total_jwk_size(id, jwk) {
                warn!("JWK {:?} (retrieved from {:?}) is too large", id, provider);
                metrics
                    .invalid_jwks
                    .with_label_values(&[&provider.to_string()])
                    .inc();
                return false;
            }

            true
        }

        // metrics is:
        //  pub struct SuiNodeMetrics {
        //      pub jwk_requests: IntCounterVec,
        //      pub jwk_request_errors: IntCounterVec,
        //      pub total_jwks: IntCounterVec,
        //      pub unique_jwks: IntCounterVec,
        //  }

        for p in supported_providers.into_iter() {
            let provider_str = p.to_string();
            let epoch_store = epoch_store.clone();
            let consensus_adapter = consensus_adapter.clone();
            let metrics = metrics.clone();
            spawn_monitored_task!(epoch_store.clone().within_alive_epoch(
                async move {
                    // note: restart-safe de-duplication happens after consensus, this is
                    // just best-effort to reduce unneeded submissions.
                    let mut seen = HashSet::new();
                    loop {
                        jwk_log!("fetching JWK for provider {:?}", p);
                        metrics.jwk_requests.with_label_values(&[&provider_str]).inc();
                        match Self::fetch_jwks(authority, &p).await {
                            Err(e) => {
                                metrics.jwk_request_errors.with_label_values(&[&provider_str]).inc();
                                warn!("Error when fetching JWK for provider {:?} {:?}", p, e);
                                // Retry in 30 seconds
                                tokio::time::sleep(Duration::from_secs(30)).await;
                                continue;
                            }
                            Ok(mut keys) => {
                                metrics.total_jwks
                                    .with_label_values(&[&provider_str])
                                    .inc_by(keys.len() as u64);

                                keys.retain(|(id, jwk)| {
                                    validate_jwk(&metrics, &p, id, jwk) &&
                                    !epoch_store.jwk_active_in_current_epoch(id, jwk) &&
                                    seen.insert((id.clone(), jwk.clone()))
                                });

                                metrics.unique_jwks
                                    .with_label_values(&[&provider_str])
                                    .inc_by(keys.len() as u64);

                                // prevent oauth providers from sending too many keys,
                                // inadvertently or otherwise
                                if keys.len() > MAX_JWK_KEYS_PER_FETCH {
                                    warn!("Provider {:?} sent too many JWKs, only the first {} will be used", p, MAX_JWK_KEYS_PER_FETCH);
                                    keys.truncate(MAX_JWK_KEYS_PER_FETCH);
                                }

                                for (id, jwk) in keys.into_iter() {
                                    jwk_log!("Submitting JWK to consensus: {:?}", id);

                                    let txn = ConsensusTransaction::new_jwk_fetched(authority, id, jwk);
                                    consensus_adapter.submit(txn, None, &epoch_store, None, None)
                                        .tap_err(|e| warn!("Error when submitting JWKs to consensus {:?}", e))
                                        .ok();
                                }
                            }
                        }
                        tokio::time::sleep(fetch_interval).await;
                    }
                }
                .instrument(error_span!("jwk_updater_task", epoch)),
            ));
        }
    }

    /// Returns a boxed future so that node startup is compiled in this crate rather than in every
    /// binary that starts a node.
    ///
    /// RPC servers and the tasks behind them run on `rpc_runtime` when it is given, and on the
    /// current runtime otherwise.
    pub fn start_async(
        config: NodeConfig,
        registry_service: RegistryService,
        server_version: ServerVersion,
        rpc_runtime: Option<tokio::runtime::Handle>,
    ) -> BoxFuture<'static, Result<Arc<SuiNode>>> {
        Self::start_async_impl(config, registry_service, server_version, rpc_runtime).boxed()
    }

    async fn start_async_impl(
        config: NodeConfig,
        registry_service: RegistryService,
        server_version: ServerVersion,
        rpc_runtime: Option<tokio::runtime::Handle>,
    ) -> Result<Arc<SuiNode>> {
        // Fail fast on config errors before starting any node components.
        if let Some(prober_config) = &config.address_prober {
            prober_config.validate()?;
        }
        config.consensus_transaction_pool.validate()?;
        // Reads the post-quantum network seeds, and the worker key of a validator, so a bad one
        // panics here and not when the node joins the committee. A full node does not use its
        // worker key.
        let _ = config.pq_network_keys();
        if config.intended_node_role().is_validator() {
            let _ = config.worker_key_pair.keypair();
        }

        let mut config = config.clone();
        if config.supported_protocol_versions.is_none() {
            info!(
                "populating config.supported_protocol_versions with default {:?}",
                SupportedProtocolVersions::SYSTEM_DEFAULT
            );
            config.supported_protocol_versions = Some(SupportedProtocolVersions::SYSTEM_DEFAULT);
        }

        let run_with_range = config.run_with_range;
        let prometheus_registry = registry_service.default_registry();
        let node_role = config.intended_node_role();

        info!(node =? config.protocol_public_key(),
            "Initializing sui-node listening on {} with role {:?}", config.network_address, node_role
        );

        // Initialize metrics to track db usage before creating any stores
        DBMetrics::init(registry_service.clone());

        // Build the Bulletproofs generators up front, so that the first range proof verification
        // does not pay for it.
        fastcrypto::bulletproofs::initialize_generators();

        // Initialize db sync-to-disk setting from config (falls back to env var if not set)
        typed_store::init_write_sync(config.enable_db_sync_to_disk);

        // Initialize Mysten metrics.
        mysten_metrics::init_metrics(&prometheus_registry);
        // Unsupported (because of the use of static variable) and unnecessary in simtests.
        #[cfg(not(msim))]
        mysten_metrics::thread_stall_monitor::start_thread_stall_monitor();

        let genesis = config.genesis()?.clone();

        let secret = Arc::pin(config.protocol_key_pair().copy());
        let genesis_committee = genesis.committee();
        let committee_store = Arc::new(CommitteeStore::new(
            config.db_path().join("epochs"),
            &genesis_committee,
            None,
        ));

        let pruner_watermarks = Arc::new(PrunerWatermarks::default());
        let checkpoint_store = CheckpointStore::new(
            &config.db_path().join("checkpoints"),
            pruner_watermarks.clone(),
        );
        let checkpoint_metrics = CheckpointMetrics::new(&registry_service.default_registry());

        #[allow(unused_mut)]
        let mut build_version = server_version.version.to_string();
        fail_point_arg!("override_binary_version", |version: std::sync::Arc<
            std::sync::Mutex<String>,
        >| {
            #[cfg(msim)]
            {
                build_version = version.lock().unwrap().clone();
            }
        });
        // Embedded in any fork marker this run records, so recovery can refuse to clear a fork
        // under the same binary version that produced it.
        checkpoint_store.set_binary_version(&build_version);

        if node_role.runs_consensus() {
            Self::check_and_recover_forks(
                &checkpoint_store,
                &checkpoint_metrics,
                config.fork_recovery.as_ref(),
                &build_version,
            )
            .await?;
        }

        // By default, only enable write stall on nodes that run consensus.
        let enable_write_stall = config
            .enable_db_write_stall
            .unwrap_or(node_role.runs_consensus());
        // The tidehunter objects compactor retains only the latest version per
        // ObjectID and is mutually exclusive with the object pruner, which
        // `AuthorityStorePruner::new` force-disables whenever it runs.
        let enable_objects_compactor = AuthorityPerpetualTablesOptions::objects_compactor_enabled(
            node_role.is_validator(),
            config.authority_store_pruning_config.num_epochs_to_retain,
        );
        let enable_rpc_indexing =
            node_role.is_fullnode() && config.rpc().is_some_and(|rpc| rpc.enable_indexing());
        // The compactor drops object versions without regard to the embedded rpc-store, whose
        // indexes expect every object version they reference to remain readable.
        anyhow::ensure!(
            !(enable_objects_compactor && enable_rpc_indexing),
            "authority-store-pruning-config.num-epochs-to-retain = 0 attaches the tidehunter \
             objects compactor, which drops non-latest object versions that rpc indexes \
             (rpc.enable-indexing = true) depend on. Set num-epochs-to-retain > 0 on a full node \
             that serves rpc indexes, or set rpc.enable-indexing = false."
        );
        let perpetual_tables_options = AuthorityPerpetualTablesOptions {
            enable_write_stall,
            enable_objects_compactor,
        };
        let perpetual_tables = Arc::new(AuthorityPerpetualTables::open(
            &config.db_store_path(),
            Some(perpetual_tables_options),
            Some(pruner_watermarks.epoch_id.clone()),
        ));
        let is_genesis = perpetual_tables
            .database_is_empty()
            .expect("Database read should not fail at init.");

        let backpressure_manager =
            BackpressureManager::new_from_checkpoint_store(&checkpoint_store, &prometheus_registry);

        let store = AuthorityStore::open(
            perpetual_tables.clone(),
            &genesis,
            &config,
            &prometheus_registry,
        )
        .await?;
        let cur_epoch = store.get_recovery_epoch_at_restart()?;
        let committee = committee_store
            .get_committee(&cur_epoch)?
            .expect("Committee of the current epoch must exist");
        let epoch_start_configuration = store
            .get_epoch_start_configuration()?
            .expect("EpochStartConfiguration of the current epoch must exist");
        let cache_metrics = Arc::new(ResolverMetrics::new(&prometheus_registry));
        let signature_verifier_metrics = SignatureVerifierMetrics::new(&prometheus_registry);

        let cache_traits = build_execution_cache(
            &config.execution_cache,
            &prometheus_registry,
            &store,
            backpressure_manager.clone(),
        );

        let chain = match config.chain_override_for_testing {
            Some(chain) => chain,
            None => ChainIdentifier::from(*genesis.checkpoint().digest()).chain(),
        };

        let auth_agg = {
            let safe_client_metrics_base = SafeClientMetricsBase::new(&prometheus_registry);
            Arc::new(ArcSwap::new(Arc::new(
                AuthorityAggregator::new_from_epoch_start_state(
                    epoch_start_configuration.epoch_start_state(),
                    &committee_store,
                    safe_client_metrics_base,
                    ClientIdentitySource::Node {
                        name: config.protocol_public_key(),
                        version: env!("CARGO_PKG_VERSION"),
                    },
                    Some(chain),
                ),
            )))
        };

        let chain_id = ChainIdentifier::from(*genesis.checkpoint().digest());

        let highest_executed_checkpoint = checkpoint_store
            .get_highest_executed_checkpoint_seq_number()
            .expect("checkpoint store read cannot fail")
            .unwrap_or(0);

        let previous_epoch_last_checkpoint = if cur_epoch == 0 {
            0
        } else {
            checkpoint_store
                .get_epoch_last_checkpoint_seq_number(cur_epoch - 1)
                .expect("checkpoint store read cannot fail")
                .unwrap_or(highest_executed_checkpoint)
        };

        let epoch_options = default_db_options().optimize_db_for_write_throughput(4, false);
        let epoch_store = AuthorityPerEpochStore::new(
            config.protocol_public_key(),
            committee.clone(),
            &config.db_store_path(),
            Some(epoch_options.options),
            EpochMetrics::new(&registry_service.default_registry()),
            epoch_start_configuration,
            cache_traits.backing_package_store.clone(),
            cache_traits.object_store.clone(),
            cache_metrics,
            signature_verifier_metrics,
            &config.expensive_safety_check_config,
            &config,
            (chain_id, chain),
            highest_executed_checkpoint,
            previous_epoch_last_checkpoint,
            Arc::new(SubmittedTransactionCacheMetrics::new(
                &registry_service.default_registry(),
            )),
            config.fullnode_sync_mode,
        )?;

        info!("created epoch store");

        replay_log!(
            "Beginning replay run. Epoch: {:?}, Protocol config: {:?}",
            epoch_store.epoch(),
            epoch_store.protocol_config()
        );

        // the database is empty at genesis time
        if is_genesis {
            info!("checking SUI conservation at genesis");
            // When we are opening the db table, the only time when it's safe to
            // check SUI conservation is at genesis. Otherwise we may be in the middle of
            // an epoch and the SUI conservation check will fail. This also initialize
            // the expected_network_sui_amount table.
            cache_traits
                .reconfig_api
                .expensive_check_sui_conservation(&epoch_store)
                .expect("SUI conservation check cannot fail at genesis");
        }

        let effective_buffer_stake = epoch_store.get_effective_buffer_stake_bps();
        let default_buffer_stake = epoch_store
            .protocol_config()
            .buffer_stake_for_protocol_upgrade_bps();
        if effective_buffer_stake != default_buffer_stake {
            warn!(
                ?effective_buffer_stake,
                ?default_buffer_stake,
                "buffer_stake_for_protocol_upgrade_bps is currently overridden"
            );
        }

        checkpoint_store.insert_genesis_checkpoint(
            genesis.checkpoint(),
            genesis.checkpoint_contents().clone(),
            &epoch_store,
        );

        info!("creating state sync store");
        let state_sync_store = RocksDbStore::new(
            cache_traits.clone(),
            committee_store.clone(),
            checkpoint_store.clone(),
        );

        if node_role.is_fullnode() {
            // Fullnodes upgraded from a version that still ran the legacy
            // index backends may have their now-dead on-disk directories
            // lying around; remove them so they stop wasting disk.
            remove_legacy_index_stores(&config.db_path());
        }

        let chain_identifier = epoch_store.get_chain_identifier();

        // The embedded `sui-rpc-store` is the node's index backend: when
        // indexing is enabled it builds the derived-index and ledger-history
        // column families (indexed independently of the authority store) and
        // serves the index read paths from the embedded store. Raw chain data
        // is still served from the perpetual store.
        let mut embedded_rpc_store = if enable_rpc_indexing {
            info!("creating embedded rpc-store");
            // The tip indexer pulls checkpoints from the node's local
            // checkpoint / perpetual stores via a dedicated read handle.
            let ingestion_source = RocksDbStore::new(
                cache_traits.clone(),
                committee_store.clone(),
                checkpoint_store.clone(),
            );
            let embedded_rpc_store = EmbeddedRpcStore::bootstrap(
                &config,
                &store,
                &checkpoint_store,
                ingestion_source,
                chain_identifier,
                &prometheus_registry,
            )
            .await?;
            Some(embedded_rpc_store)
        } else {
            None
        };

        info!("creating archive reader");
        // Create network
        let (randomness_tx, randomness_rx) = mpsc::channel(
            config
                .p2p_config
                .randomness
                .clone()
                .unwrap_or_default()
                .mailbox_capacity(),
        );
        let sui_node_metrics = Arc::new(SuiNodeMetrics::new(&registry_service.default_registry()));
        sui_node_metrics
            .binary_max_protocol_version
            .set(ProtocolVersion::MAX.as_u64() as i64);
        sui_node_metrics
            .configured_max_protocol_version
            .set(config.supported_protocol_versions.unwrap().max.as_u64() as i64);
        let p2p_auth_keys = p2p_auth_keys(
            epoch_store.epoch_start_state(),
            epoch_store.protocol_config(),
        );
        let P2pComponents {
            p2p_network,
            known_peers,
            discovery_handle,
            state_sync_handle,
            randomness_handle,
            endpoint_manager,
        } = Self::create_p2p_network(
            &config,
            state_sync_store.clone(),
            chain_identifier,
            randomness_tx,
            p2p_auth_keys.clone(),
            p2p_auth_private_key(&config, epoch_store.epoch_start_state(), now_ms()),
            &prometheus_registry,
        )?;
        // The network already has these keys. Setting them again reports the skipped ones.
        set_p2p_auth_keys(
            &config,
            p2p_network.known_peers(),
            p2p_auth_keys,
            unparsed_p2p_auth_keys(
                epoch_store.epoch_start_state(),
                epoch_store.protocol_config(),
            ),
            &sui_node_metrics,
        );
        check_own_pq_network_key(&config, epoch_store.epoch_start_state(), &sui_node_metrics);

        // Inject configured peer address overrides.
        for peer in &config.p2p_config.peer_address_overrides {
            endpoint_manager
                .update_endpoint(
                    EndpointId::P2p(peer.peer_id),
                    AddressSource::Config,
                    peer.addresses.clone(),
                )
                .expect("Updating peer address overrides should not fail");
        }

        // Send initial peer addresses to the p2p network.
        update_peer_addresses(
            &config,
            &endpoint_manager,
            epoch_store.epoch_start_state(),
            None,
        );

        info!("start snapshot upload");
        // Start uploading state snapshot to remote store
        let state_snapshot_handle = Self::start_state_snapshot(
            &config,
            &prometheus_registry,
            checkpoint_store.clone(),
            chain_identifier,
        )?;

        // Start uploading db checkpoints to remote store
        info!("start db checkpoint");
        let (db_checkpoint_config, db_checkpoint_handle) = Self::start_db_checkpoint(
            &config,
            &prometheus_registry,
            state_snapshot_handle.is_some(),
        )?;

        if !epoch_store
            .protocol_config()
            .simplified_unwrap_then_delete()
        {
            // We cannot prune tombstones if simplified_unwrap_then_delete is not enabled.
            config
                .authority_store_pruning_config
                .set_killswitch_tombstone_pruning(true);
        }

        let authority_name = config.protocol_public_key();

        info!("create authority state");
        let state = AuthorityState::new(
            authority_name,
            secret,
            config.supported_protocol_versions.unwrap(),
            store.clone(),
            cache_traits.clone(),
            epoch_store.clone(),
            committee_store.clone(),
            embedded_rpc_store.as_ref().map(|embedded| embedded.store()),
            checkpoint_store.clone(),
            &prometheus_registry,
            &db_checkpoint_config,
            config.clone(),
            chain_identifier,
            config.policy_config.clone(),
            config.firewall_config.clone(),
            pruner_watermarks,
        )
        .await;
        // ensure genesis txn was executed
        if epoch_store.epoch() == 0 {
            let txn = &genesis.transaction();
            let span = error_span!("genesis_txn", tx_digest = ?txn.digest());
            let transaction =
                sui_types::executable_transaction::VerifiedExecutableTransaction::new_unchecked(
                    sui_types::executable_transaction::ExecutableTransaction::new_from_data_and_sig(
                        genesis.transaction().data().clone(),
                        sui_types::executable_transaction::CertificateProof::Checkpoint(0, 0),
                    ),
                );
            let _enter = span.enter();
            state
                .try_execute_immediately(&transaction, ExecutionEnv::new(), &epoch_store)
                .unwrap();
        }

        // Start the loop that receives new randomness and generates transactions for it.
        // The returned is long-lived (node lifetime).
        let randomness_receiver_handle =
            RandomnessRoundReceiver::spawn(state.clone(), randomness_rx);

        let (end_of_epoch_channel, end_of_epoch_receiver) =
            broadcast::channel(config.end_of_epoch_broadcast_channel_capacity);

        let transaction_orchestrator = if node_role.is_fullnode() && run_with_range.is_none() {
            Some(Arc::new(TransactionOrchestrator::new_with_auth_aggregator(
                auth_agg.load_full(),
                state.clone(),
                end_of_epoch_receiver,
                &config.db_path(),
                &prometheus_registry,
                &config,
            )))
        } else {
            None
        };

        let (http_servers, subscription_service_checkpoint_sender, locally_built_checkpoint_sender) =
            build_http_servers(
                state.clone(),
                state_sync_store,
                &perpetual_tables,
                &transaction_orchestrator.clone(),
                &config,
                &prometheus_registry,
                server_version,
                node_role,
                embedded_rpc_store.as_ref(),
                rpc_runtime.as_ref(),
            )
            .await?;
        let locally_built_checkpoint_publisher = match locally_built_checkpoint_sender {
            Some(sender) => {
                let highest_executed_checkpoint =
                    checkpoint_store.get_highest_executed_checkpoint_seq_number()?;
                Some(on_rpc_runtime(rpc_runtime.as_ref(), || {
                    LocallyBuiltCheckpointPublisher::spawn(
                        state.clone(),
                        highest_executed_checkpoint,
                        sender,
                    )
                }))
            }
            None => None,
        };

        // Start the embedded rpc-store's tip indexer. It follows the tip
        // via the checkpoint executor's broadcast stream and backfills
        // any gap from the perpetual store. Spawned on a background task
        // (see `spawn_indexer`) so node startup does not block on the
        // first checkpoint, which the executor only produces after this
        // function returns.
        if let Some(embedded) = embedded_rpc_store.as_mut() {
            embedded.spawn_indexer(
                subscription_service_checkpoint_sender.clone(),
                prometheus_registry.clone(),
            );
        }

        let global_state_hasher = Arc::new(GlobalStateHasher::new(
            cache_traits.global_state_hash_store.clone(),
            GlobalStateHashMetrics::new(&prometheus_registry),
        ));

        let network_connection_metrics = mysten_network::quinn_metrics::QuinnConnectionMetrics::new(
            "sui",
            &registry_service.default_registry(),
        );

        let connection_monitor_handle =
            mysten_network::anemo_connection_monitor::AnemoConnectionMonitor::spawn(
                p2p_network.downgrade(),
                Arc::new(network_connection_metrics),
                known_peers,
            );

        let consensus_adapter_metrics = OnceLock::new();
        if !config
            .consensus_transaction_pool
            .priority_submission
            .allowed_senders
            .is_empty()
        {
            if config.consensus_config.is_none() {
                warn!(
                    "consensus-transaction-pool.priority-submission has allowed senders but this node has no consensus config; only a validator's transaction pool honors them"
                );
            } else if !config.consensus_transaction_pool.enabled {
                warn!(
                    "consensus-transaction-pool.priority-submission has allowed senders but the transaction pool is disabled; their transactions will be ordered by gas price"
                );
            }
        }
        let transaction_pool_context = config.consensus_transaction_pool.enabled.then(|| {
            Arc::new(TransactionPoolContext::new(
                Arc::new(AdmissionQueueMetrics::new(
                    &registry_service.default_registry(),
                )),
                consensus_adapter_metrics
                    .get_or_init(|| {
                        ConsensusAdapterMetrics::new(&registry_service.default_registry())
                    })
                    .clone(),
                state.get_cache_writer().clone(),
                config
                    .consensus_transaction_pool
                    .priority_submission
                    .clone(),
            ))
        });
        let node_role = epoch_store.node_role();
        if !node_role.is_validator()
            && let Some(context) = &transaction_pool_context
        {
            context.set_unavailable(epoch_store.epoch());
        }
        let validator_components = if node_role.runs_consensus() {
            let mut components = Self::construct_validator_components(
                config.clone(),
                state.clone(),
                committee,
                epoch_store.clone(),
                checkpoint_store.clone(),
                state_sync_handle.clone(),
                randomness_handle.clone(),
                Arc::downgrade(&global_state_hasher),
                backpressure_manager.clone(),
                &registry_service,
                transaction_pool_context.clone(),
                &consensus_adapter_metrics,
                sui_node_metrics.clone(),
                checkpoint_metrics.clone(),
                node_role,
                randomness_receiver_handle.clone(),
                locally_built_checkpoint_publisher.clone(),
            )
            .await?;

            if node_role.is_validator() {
                components
                    .consensus_adapter
                    .recover_end_of_publish(&epoch_store);

                // Start the gRPC server
                components.validator_server_handle = Some(
                    components
                        .validator_server_handle
                        .take()
                        .unwrap()
                        .start()
                        .await,
                );

                // Set the consensus address updater so that we can update the consensus peer addresses when requested.
                endpoint_manager
                    .set_consensus_address_updater(components.consensus_manager.clone());
            } else {
                info!("Starting node as Observer — connecting to configured peers");
            }

            Some(components)
        } else {
            None
        };

        let address_prober = if Self::address_prober_enabled(&config) {
            let handle = address_prober::Builder::new()
                .config(config.address_prober.clone().unwrap_or_default())
                .with_metrics(&prometheus_registry)
                .build()
                .start(
                    p2p_network.clone(),
                    discovery_handle.sender(),
                    consensus_config::NetworkKeyPair::new(config.network_key_pair().copy()),
                );
            // Seed the current epoch if we are starting as a validator.
            if node_role.is_validator()
                && let Some(components) = &validator_components
            {
                let committee = epoch_store
                    .epoch_start_state()
                    .get_consensus_committee_with_pq_network_keys(epoch_store.protocol_config());
                let tls = tls_options(&config, &committee, epoch_store.protocol_config());
                handle.update_epoch(
                    epoch_store.epoch(),
                    committee,
                    components.consensus_manager.clone(),
                    tls,
                );
            }
            Some(handle)
        } else {
            None
        };

        // setup shutdown channel
        let (shutdown_channel, _) = broadcast::channel::<Option<RunWithRange>>(1);

        let node = Self {
            config,
            validator_components: Mutex::new(validator_components),
            http_servers,
            state,
            transaction_orchestrator,
            registry_service,
            metrics: sui_node_metrics,
            checkpoint_metrics,

            p2p_network: p2p_network.downgrade(),
            p2p_known_peers: p2p_network.known_peers().clone(),
            _discovery: discovery_handle,
            _connection_monitor_handle: connection_monitor_handle,
            state_sync_handle,
            randomness_handle,
            checkpoint_store,
            global_state_hasher: Mutex::new(Some(global_state_hasher)),
            end_of_epoch_channel,
            endpoint_manager,
            backpressure_manager,
            address_prober,

            _db_checkpoint_handle: db_checkpoint_handle,

            #[cfg(msim)]
            sim_state: Default::default(),

            _state_snapshot_uploader_handle: state_snapshot_handle,
            shutdown_channel_tx: shutdown_channel,
            randomness_receiver_handle,
            transaction_pool_context,
            consensus_adapter_metrics,

            auth_agg,
            subscription_service_checkpoint_sender,
            locally_built_checkpoint_publisher,
            embedded_rpc_store,
        };

        info!("SuiNode started!");
        let node = Arc::new(node);
        let node_copy = node.clone();
        spawn_monitored_task!(async move {
            let result = Self::monitor_reconfiguration(node_copy, epoch_store).await;
            if let Err(error) = result {
                warn!("Reconfiguration finished with error {:?}", error);
            }
        });

        Ok(node)
    }

    pub fn subscribe_to_epoch_change(&self) -> broadcast::Receiver<SuiSystemState> {
        self.end_of_epoch_channel.subscribe()
    }

    pub fn subscribe_to_shutdown_channel(&self) -> broadcast::Receiver<Option<RunWithRange>> {
        self.shutdown_channel_tx.subscribe()
    }

    pub fn current_epoch_for_testing(&self) -> EpochId {
        self.state.current_epoch_for_testing()
    }

    pub fn db_checkpoint_path(&self) -> PathBuf {
        self.config.db_checkpoint_path()
    }

    // Init reconfig process by starting to reject user certs
    pub async fn close_epoch(&self, epoch_store: &Arc<AuthorityPerEpochStore>) -> SuiResult {
        info!("close_epoch (current epoch = {})", epoch_store.epoch());
        self.validator_components
            .lock()
            .await
            .as_ref()
            .ok_or_else(|| SuiError::from("Node is not a validator"))?
            .consensus_adapter
            .close_epoch(epoch_store);
        Ok(())
    }

    pub fn clear_override_protocol_upgrade_buffer_stake(&self, epoch: EpochId) -> SuiResult {
        self.state
            .clear_override_protocol_upgrade_buffer_stake(epoch)
    }

    pub fn set_override_protocol_upgrade_buffer_stake(
        &self,
        epoch: EpochId,
        buffer_stake_bps: u64,
    ) -> SuiResult {
        self.state
            .set_override_protocol_upgrade_buffer_stake(epoch, buffer_stake_bps)
    }

    // Testing-only API to start epoch close process.
    // For production code, please use the non-testing version.
    pub async fn close_epoch_for_testing(&self) -> SuiResult {
        let epoch_store = self.state.epoch_store_for_testing();
        self.close_epoch(&epoch_store).await
    }

    fn start_state_snapshot(
        config: &NodeConfig,
        prometheus_registry: &Registry,
        checkpoint_store: Arc<CheckpointStore>,
        chain_identifier: ChainIdentifier,
    ) -> Result<Option<tokio::sync::broadcast::Sender<()>>> {
        if let Some(remote_store_config) = &config.state_snapshot_write_config.object_store_config {
            let snapshot_uploader = StateSnapshotUploader::new(
                &config.db_checkpoint_path(),
                &config.snapshot_path(),
                remote_store_config.clone(),
                60,
                prometheus_registry,
                checkpoint_store,
                chain_identifier,
                config.state_snapshot_write_config.archive_interval_epochs,
            )?;
            Ok(Some(snapshot_uploader.start()))
        } else {
            Ok(None)
        }
    }

    fn start_db_checkpoint(
        config: &NodeConfig,
        prometheus_registry: &Registry,
        state_snapshot_enabled: bool,
    ) -> Result<(
        DBCheckpointConfig,
        Option<tokio::sync::broadcast::Sender<()>>,
    )> {
        let checkpoint_path = Some(
            config
                .db_checkpoint_config
                .checkpoint_path
                .clone()
                .unwrap_or_else(|| config.db_checkpoint_path()),
        );
        let db_checkpoint_config = if config.db_checkpoint_config.checkpoint_path.is_none() {
            DBCheckpointConfig {
                checkpoint_path,
                perform_db_checkpoints_at_epoch_end: if state_snapshot_enabled {
                    true
                } else {
                    config
                        .db_checkpoint_config
                        .perform_db_checkpoints_at_epoch_end
                },
                ..config.db_checkpoint_config.clone()
            }
        } else {
            config.db_checkpoint_config.clone()
        };

        match (
            db_checkpoint_config.object_store_config.as_ref(),
            state_snapshot_enabled,
        ) {
            // If db checkpoint config object store not specified but
            // state snapshot object store is specified, create handler
            // anyway for marking db checkpoints as completed so that they
            // can be uploaded as state snapshots.
            (None, false) => Ok((db_checkpoint_config, None)),
            (_, _) => {
                let handler = DBCheckpointHandler::new(
                    &db_checkpoint_config.checkpoint_path.clone().unwrap(),
                    db_checkpoint_config.object_store_config.as_ref(),
                    60,
                    db_checkpoint_config
                        .prune_and_compact_before_upload
                        .unwrap_or(true),
                    config.authority_store_pruning_config.clone(),
                    prometheus_registry,
                    state_snapshot_enabled,
                )?;
                Ok((
                    db_checkpoint_config,
                    Some(DBCheckpointHandler::start(handler)),
                ))
            }
        }
    }

    fn create_p2p_network(
        config: &NodeConfig,
        state_sync_store: RocksDbStore,
        chain_identifier: ChainIdentifier,
        randomness_tx: mpsc::Sender<(EpochId, RandomnessRound, Vec<u8>)>,
        auth_keys: Vec<(PeerId, AuthPublicKey)>,
        auth_private_key: Option<AuthPrivateKey>,
        prometheus_registry: &Registry,
    ) -> Result<P2pComponents> {
        let mut p2p_config = config.p2p_config.clone();
        {
            let disc = p2p_config.discovery.get_or_insert_with(Default::default);
            if disc.peer_addr_store_path.is_none() {
                disc.peer_addr_store_path =
                    Some(config.db_path().join("discovery_peer_cache.yaml"));
            }
        }
        let mut discovery_builder = discovery::Builder::new().config(p2p_config.clone());
        if let Some(consensus_config) = &config.consensus_config {
            let effective_addr = consensus_config
                .external_address
                .as_ref()
                .or(consensus_config.listen_address.as_ref());
            if let Some(addr) = effective_addr {
                discovery_builder = discovery_builder.consensus_external_address(addr.clone());
            }
        }
        let (discovery, discovery_server, endpoint_manager) = discovery_builder.build();
        let discovery_sender = discovery.sender();

        let mut state_sync_config = config.p2p_config.state_sync.clone().unwrap_or_default();
        state_sync_config.set_default_checkpoint_content_hedge_delay(config.intended_node_role());
        let (state_sync, state_sync_router) = state_sync::Builder::new()
            .config(state_sync_config)
            .store(state_sync_store)
            .archive_config(config.archive_reader_config())
            .discovery_sender(discovery_sender)
            .with_metrics(prometheus_registry)
            .build();

        let discovery_config = config.p2p_config.discovery.clone().unwrap_or_default();
        let known_peers: HashMap<PeerId, String> = discovery_config
            .allowlisted_peers
            .clone()
            .into_iter()
            .map(|ap| (ap.peer_id, "allowlisted_peer".to_string()))
            .chain(config.p2p_config.seed_peers.iter().filter_map(|peer| {
                peer.peer_id
                    .map(|peer_id| (peer_id, "seed_peer".to_string()))
            }))
            .collect();

        let (randomness, randomness_router) =
            randomness::Builder::new(config.protocol_public_key(), randomness_tx)
                .config(config.p2p_config.randomness.clone().unwrap_or_default())
                .with_metrics(prometheus_registry)
                .build();

        let p2p_network = {
            let routes = anemo::Router::new()
                .add_rpc_service(discovery_server)
                .merge(state_sync_router);
            let routes = routes.merge(randomness_router);

            let inbound_network_metrics =
                mysten_network::metrics::NetworkMetrics::new("sui", "inbound", prometheus_registry);
            let outbound_network_metrics = mysten_network::metrics::NetworkMetrics::new(
                "sui",
                "outbound",
                prometheus_registry,
            );

            let service = ServiceBuilder::new()
                .layer(
                    TraceLayer::new_for_server_errors()
                        .make_span_with(DefaultMakeSpan::new().level(tracing::Level::INFO))
                        .on_failure(DefaultOnFailure::new().level(tracing::Level::WARN)),
                )
                .layer(CallbackLayer::new(
                    mysten_network::metrics::MetricsMakeCallbackHandler::new(
                        Arc::new(inbound_network_metrics),
                        config.p2p_config.excessive_message_size(),
                    ),
                ))
                .service(routes);

            let outbound_layer = ServiceBuilder::new()
                .layer(
                    TraceLayer::new_for_client_and_server_errors()
                        .make_span_with(DefaultMakeSpan::new().level(tracing::Level::INFO))
                        .on_failure(DefaultOnFailure::new().level(tracing::Level::WARN)),
                )
                .layer(CallbackLayer::new(
                    mysten_network::metrics::MetricsMakeCallbackHandler::new(
                        Arc::new(outbound_network_metrics),
                        config.p2p_config.excessive_message_size(),
                    ),
                ))
                .into_inner();

            let mut anemo_config = config.p2p_config.anemo_config.clone().unwrap_or_default();
            // Inbound requests on this network are small (signatures, queries, summaries).
            // Cap request frames at 1 MiB.
            anemo_config.max_request_frame_size = Some(1 << 20);
            // Responses can be larger (checkpoint contents).
            // Cap response frames at 128 MiB.
            anemo_config.max_response_frame_size = Some(128 << 20);

            // Set a higher default value for socket send/receive buffers if not already
            // configured.
            let mut quic_config = anemo_config.quic.unwrap_or_default();
            if quic_config.socket_send_buffer_size.is_none() {
                quic_config.socket_send_buffer_size = Some(20 << 20);
            }
            if quic_config.socket_receive_buffer_size.is_none() {
                quic_config.socket_receive_buffer_size = Some(20 << 20);
            }
            quic_config.allow_failed_socket_buffer_size_setting = true;

            // Set high-performance defaults for quinn transport.
            // With 200MiB buffer size and ~500ms RTT, max throughput ~400MiB/s.
            if quic_config.max_concurrent_bidi_streams.is_none() {
                quic_config.max_concurrent_bidi_streams = Some(500);
            }
            if quic_config.max_concurrent_uni_streams.is_none() {
                quic_config.max_concurrent_uni_streams = Some(500);
            }
            if quic_config.stream_receive_window.is_none() {
                quic_config.stream_receive_window = Some(100 << 20);
            }
            if quic_config.receive_window.is_none() {
                quic_config.receive_window = Some(200 << 20);
            }
            if quic_config.send_window.is_none() {
                quic_config.send_window = Some(200 << 20);
            }
            if quic_config.crypto_buffer_size.is_none() {
                quic_config.crypto_buffer_size = Some(1 << 20);
            }
            if quic_config.max_idle_timeout_ms.is_none() {
                quic_config.max_idle_timeout_ms = Some(10_000);
            }
            if quic_config.keep_alive_interval_ms.is_none() {
                quic_config.keep_alive_interval_ms = Some(5_000);
            }
            anemo_config.quic = Some(quic_config);

            let server_name = format!("sui-{}", chain_identifier);
            let mut network = Network::bind(config.p2p_config.listen_address)
                .server_name(&server_name)
                .private_key(config.network_key_pair().copy().private().0.to_bytes())
                .auth_keys(auth_keys)
                .config(anemo_config)
                .outbound_request_layer(outbound_layer);
            // Peers without this key on record fall back to the Ed25519 key, so it is set whether
            // or not `p2p_pq_auth` is on.
            if let Some(auth_private_key) = auth_private_key {
                network = network.auth_private_key(auth_private_key);
            }
            let network = network.start(service)?;
            info!(
                server_name = server_name,
                "P2p network started on {}",
                network.local_addr()
            );

            network
        };

        let discovery_handle =
            discovery.start(p2p_network.clone(), config.network_key_pair().copy());
        let state_sync_handle = state_sync.start(p2p_network.clone());
        let randomness_handle = randomness.start(p2p_network.clone());

        Ok(P2pComponents {
            p2p_network,
            known_peers,
            discovery_handle,
            state_sync_handle,
            randomness_handle,
            endpoint_manager,
        })
    }

    async fn construct_validator_components(
        config: NodeConfig,
        state: Arc<AuthorityState>,
        committee: Arc<Committee>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        checkpoint_store: Arc<CheckpointStore>,
        state_sync_handle: state_sync::Handle,
        randomness_handle: randomness::Handle,
        global_state_hasher: Weak<GlobalStateHasher>,
        backpressure_manager: Arc<BackpressureManager>,
        registry_service: &RegistryService,
        transaction_pool_context: Option<Arc<TransactionPoolContext>>,
        consensus_adapter_metrics: &OnceLock<ConsensusAdapterMetrics>,
        sui_node_metrics: Arc<SuiNodeMetrics>,
        checkpoint_metrics: Arc<CheckpointMetrics>,
        node_role: NodeRole,
        randomness_receiver_handle: Arc<RandomnessRoundReceiverHandle>,
        locally_built_checkpoint_publisher: Option<LocallyBuiltCheckpointPublisher>,
    ) -> Result<ValidatorComponents> {
        let mut config_clone = config.clone();
        let consensus_config = config_clone
            .consensus_config
            .as_mut()
            .ok_or_else(|| anyhow!("Node is missing consensus config"))?;

        let client = Arc::new(UpdatableConsensusClient::new());
        let inflight_slot_freed_notify = Arc::new(tokio::sync::Notify::new());
        let consensus_adapter = Arc::new(Self::construct_consensus_adapter(
            &committee,
            consensus_config,
            state.name,
            consensus_adapter_metrics
                .get_or_init(|| ConsensusAdapterMetrics::new(&registry_service.default_registry()))
                .clone(),
            client.clone(),
            checkpoint_store.clone(),
            inflight_slot_freed_notify.clone(),
        ));

        let consensus_manager = Arc::new(ConsensusManager::new(
            &config,
            consensus_config,
            registry_service,
            client,
            transaction_pool_context.clone(),
            node_role,
        ));

        // This only gets started up once, not on every epoch. (Make call to remove every epoch.)
        let consensus_store_pruner = ConsensusStorePruner::new(
            consensus_manager.get_storage_base_path(),
            consensus_config.db_retention_epochs(),
            consensus_config.db_pruner_period(),
            &registry_service.default_registry(),
        );

        let sui_tx_validator_metrics =
            SuiTxValidatorMetrics::new(&registry_service.default_registry());

        let (validator_server_handle, admission_queue) = if node_role.is_validator() {
            let (handle, queue) = Self::start_grpc_validator_service(
                &config,
                state.clone(),
                consensus_adapter.clone(),
                epoch_store.clone(),
                &registry_service.default_registry(),
                inflight_slot_freed_notify,
                transaction_pool_context.clone(),
            )
            .await?;
            (Some(handle), queue)
        } else {
            (None, None)
        };

        // Starts an overload monitor that monitors the execution of the authority.
        // Don't start the overload monitor when max_load_shedding_percentage is 0.
        let validator_overload_monitor_handle = if node_role.is_validator()
            && config
                .authority_overload_config
                .max_load_shedding_percentage
                > 0
        {
            let authority_state = Arc::downgrade(&state);
            let overload_config = config.authority_overload_config.clone();
            fail_point!("starting_overload_monitor");
            Some(spawn_monitored_task!(overload_monitor(
                authority_state,
                overload_config,
            )))
        } else {
            None
        };

        Self::start_epoch_specific_validator_components(
            &config,
            state.clone(),
            consensus_adapter,
            checkpoint_store,
            epoch_store,
            state_sync_handle,
            randomness_handle,
            randomness_receiver_handle,
            consensus_manager,
            consensus_store_pruner,
            global_state_hasher,
            backpressure_manager,
            validator_server_handle,
            validator_overload_monitor_handle,
            checkpoint_metrics,
            sui_node_metrics,
            sui_tx_validator_metrics,
            admission_queue,
            transaction_pool_context,
            node_role,
            locally_built_checkpoint_publisher,
        )
        .await
    }

    fn address_prober_enabled(config: &NodeConfig) -> bool {
        let prober_enabled = config
            .address_prober
            .as_ref()
            .map(|c| c.enabled())
            .unwrap_or(true);
        let v3_enabled = config
            .p2p_config
            .discovery
            .as_ref()
            .is_some_and(|d| d.use_get_known_peers_v3());
        prober_enabled && v3_enabled
    }

    fn update_address_prober_epoch(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        consensus_manager: &Arc<ConsensusManager>,
    ) {
        if !epoch_store.is_validator() {
            return;
        }
        if let Some(handle) = &self.address_prober {
            let committee = epoch_store
                .epoch_start_state()
                .get_consensus_committee_with_pq_network_keys(epoch_store.protocol_config());
            let tls = tls_options(&self.config, &committee, epoch_store.protocol_config());
            handle.update_epoch(
                epoch_store.epoch(),
                committee,
                consensus_manager.clone(),
                tls,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_epoch_specific_validator_components(
        config: &NodeConfig,
        state: Arc<AuthorityState>,
        consensus_adapter: Arc<ConsensusAdapter>,
        checkpoint_store: Arc<CheckpointStore>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        state_sync_handle: state_sync::Handle,
        randomness_handle: randomness::Handle,
        randomness_receiver_handle: Arc<RandomnessRoundReceiverHandle>,
        consensus_manager: Arc<ConsensusManager>,
        consensus_store_pruner: ConsensusStorePruner,
        state_hasher: Weak<GlobalStateHasher>,
        backpressure_manager: Arc<BackpressureManager>,
        validator_server_handle: Option<ValidatorGrpcServer>,
        validator_overload_monitor_handle: Option<JoinHandle<()>>,
        checkpoint_metrics: Arc<CheckpointMetrics>,
        sui_node_metrics: Arc<SuiNodeMetrics>,
        sui_tx_validator_metrics: Arc<SuiTxValidatorMetrics>,
        admission_queue: Option<AdmissionQueueContext>,
        transaction_pool_context: Option<Arc<TransactionPoolContext>>,
        node_role: NodeRole,
        locally_built_checkpoint_publisher: Option<LocallyBuiltCheckpointPublisher>,
    ) -> Result<ValidatorComponents> {
        let checkpoint_service = Self::build_checkpoint_service(
            config,
            consensus_adapter.clone(),
            checkpoint_store.clone(),
            epoch_store.clone(),
            state.clone(),
            state_sync_handle,
            state_hasher,
            checkpoint_metrics.clone(),
            node_role,
            locally_built_checkpoint_publisher,
        );

        // The checkpoint executor waits for checkpoints built before a restart to be rebuilt,
        // and rebuilding them requires the consensus handler to reprocess commits. Backpressure
        // is suppressed from the start of each epoch until the rebuild completes.
        backpressure_manager.set_checkpoint_rebuild_pending(true);
        {
            let checkpoint_service = checkpoint_service.clone();
            let backpressure_manager = backpressure_manager.clone();
            let epoch_store = epoch_store.clone();
            spawn_monitored_task!(async move {
                epoch_store
                    .within_alive_epoch(async move {
                        checkpoint_service.wait_for_rebuilt_checkpoints().await;
                        backpressure_manager.set_checkpoint_rebuild_pending(false);
                    })
                    .await
                    .ok();
            });
        }

        // Clear the VSS public key from the previous epoch so any randomness round
        // signatures buffer in the channel until the new DKG completes.
        randomness_receiver_handle.clear_public_key();

        if node_role.runs_consensus() && epoch_store.randomness_state_enabled() {
            let authority_key_pair = if node_role.is_validator() {
                Some(config.protocol_key_pair())
            } else {
                None
            };
            let randomness_manager = RandomnessManager::try_new(
                Arc::downgrade(&epoch_store),
                Box::new(consensus_adapter.clone()),
                randomness_handle,
                authority_key_pair,
                randomness_receiver_handle.clone(),
            )
            .await;
            if let Some(randomness_manager) = randomness_manager {
                epoch_store
                    .set_randomness_manager(randomness_manager)
                    .await?;
            }
        }

        if node_role.is_validator() {
            ExecutionTimeObserver::spawn(
                epoch_store.clone(),
                Box::new(consensus_adapter.clone()),
                config
                    .execution_time_observer_config
                    .clone()
                    .unwrap_or_default(),
            );
        }

        let throughput_calculator = Arc::new(ConsensusThroughputCalculator::new(
            None,
            state.metrics.clone(),
        ));

        let consensus_handler_initializer = ConsensusHandlerInitializer::new(
            state.clone(),
            checkpoint_service.clone(),
            epoch_store.clone(),
            throughput_calculator,
            backpressure_manager,
            config.congestion_log.clone(),
        );

        info!("Starting consensus manager asynchronously");

        // Subscribe before starting consensus so that the replay waiter cannot miss the
        // one-shot consumer monitor broadcast if consensus starts immediately.
        let replay_waiter = consensus_manager.replay_waiter();

        // Spawn consensus startup asynchronously to avoid blocking other components
        tokio::spawn({
            let config = config.clone();
            let epoch_store = epoch_store.clone();
            let sui_tx_validator = SuiTxValidator::new(
                state.clone(),
                epoch_store.clone(),
                checkpoint_service.clone(),
                sui_tx_validator_metrics.clone(),
            );
            let consensus_manager = consensus_manager.clone();
            async move {
                consensus_manager
                    .start(
                        &config,
                        epoch_store,
                        consensus_handler_initializer,
                        sui_tx_validator,
                        Some(randomness_receiver_handle),
                    )
                    .await;
            }
        });
        info!("Spawning checkpoint service");
        let replay_waiter = if std::env::var("DISABLE_REPLAY_WAITER").is_ok() {
            None
        } else {
            Some(replay_waiter)
        };
        checkpoint_service
            .spawn(epoch_store.clone(), replay_waiter)
            .await;

        if node_role.is_validator() && epoch_store.authenticator_state_enabled() {
            Self::start_jwk_updater(
                config,
                sui_node_metrics,
                state.name,
                epoch_store.clone(),
                consensus_adapter.clone(),
            );
        }

        if let Some(ctx) = &admission_queue {
            ctx.rotate_for_epoch(epoch_store);
        }

        Ok(ValidatorComponents {
            validator_server_handle,
            validator_overload_monitor_handle,
            consensus_manager,
            consensus_store_pruner,
            consensus_adapter,
            checkpoint_metrics,
            sui_tx_validator_metrics,
            admission_queue,
            transaction_pool_context,
        })
    }

    fn build_checkpoint_service(
        config: &NodeConfig,
        consensus_adapter: Arc<ConsensusAdapter>,
        checkpoint_store: Arc<CheckpointStore>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        state: Arc<AuthorityState>,
        state_sync_handle: state_sync::Handle,
        state_hasher: Weak<GlobalStateHasher>,
        checkpoint_metrics: Arc<CheckpointMetrics>,
        node_role: NodeRole,
        locally_built_checkpoint_publisher: Option<LocallyBuiltCheckpointPublisher>,
    ) -> Arc<CheckpointService> {
        let checkpoint_output: Box<dyn CheckpointOutput> = if node_role.is_validator() {
            Box::new(SubmitCheckpointToConsensus::new(
                consensus_adapter,
                state.secret.clone(),
                config.protocol_public_key(),
                checkpoint_metrics.clone(),
            ))
        } else {
            Box::new(LogCheckpointOutput::new(checkpoint_metrics.clone()))
        };
        let checkpoint_output = match locally_built_checkpoint_publisher {
            Some(publisher) => publisher.wrap_output(checkpoint_output),
            None => checkpoint_output,
        };

        let certified_checkpoint_output = SendCheckpointToStateSync::new(state_sync_handle);

        CheckpointService::build(
            state.clone(),
            checkpoint_store,
            epoch_store,
            state.get_transaction_cache_reader().clone(),
            state_hasher,
            checkpoint_output,
            Box::new(certified_checkpoint_output),
            checkpoint_metrics,
        )
    }

    fn construct_consensus_adapter(
        committee: &Committee,
        consensus_config: &ConsensusConfig,
        authority: AuthorityName,
        ca_metrics: ConsensusAdapterMetrics,
        consensus_client: Arc<dyn ConsensusClient>,
        checkpoint_store: Arc<CheckpointStore>,
        inflight_slot_freed_notify: Arc<tokio::sync::Notify>,
    ) -> ConsensusAdapter {
        // The consensus adapter allows the authority to send user certificates through consensus.
        ConsensusAdapter::new(
            consensus_client,
            checkpoint_store,
            authority,
            consensus_config.max_pending_transactions(),
            consensus_config.max_pending_transactions() * 2 / committee.num_members(),
            ca_metrics,
            inflight_slot_freed_notify,
        )
    }

    async fn start_grpc_validator_service(
        config: &NodeConfig,
        state: Arc<AuthorityState>,
        consensus_adapter: Arc<ConsensusAdapter>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        prometheus_registry: &Registry,
        inflight_slot_freed_notify: Arc<tokio::sync::Notify>,
        transaction_pool_context: Option<Arc<TransactionPoolContext>>,
    ) -> Result<(ValidatorGrpcServer, Option<AdmissionQueueContext>)> {
        // Not re-read every epoch: the server is kept while the node stays a validator. Without
        // our post-quantum key: clients of this server have no record of it, so they would
        // refuse its cert.
        let tls = sui_core::authority_client::tls_options(epoch_store.protocol_config());
        let overload_config = &config.authority_overload_config;
        let admission_queue =
            if transaction_pool_context.is_none() && overload_config.admission_queue_enabled {
                let manager = Arc::new(AdmissionQueueManager::new(
                    consensus_adapter.clone(),
                    Arc::new(AdmissionQueueMetrics::new(prometheus_registry)),
                    overload_config.admission_queue_capacity_fraction,
                    overload_config.admission_queue_failover_timeout,
                    inflight_slot_freed_notify,
                ));
                Some(AdmissionQueueContext::spawn(manager, epoch_store))
            } else {
                None
            };
        let user_submission_path = if let Some(context) = transaction_pool_context {
            UserSubmissionPath::Pool(context)
        } else if let Some(context) = admission_queue.clone() {
            UserSubmissionPath::AdmissionQueue(context)
        } else {
            UserSubmissionPath::Direct
        };
        let validator_service = ValidatorService::new(
            state.clone(),
            consensus_adapter,
            Arc::new(ValidatorServiceMetrics::new(prometheus_registry)),
            config.policy_config.clone().map(|p| p.client_id_source),
            user_submission_path,
        );

        let mut server_conf = mysten_network::config::Config::new();
        server_conf.connect_timeout = Some(DEFAULT_GRPC_CONNECT_TIMEOUT);
        server_conf.http2_keepalive_interval = Some(DEFAULT_GRPC_CONNECT_TIMEOUT);
        server_conf.http2_keepalive_timeout = Some(DEFAULT_GRPC_CONNECT_TIMEOUT);
        server_conf.global_concurrency_limit = config.grpc_concurrency_limit;
        server_conf.load_shed = config.grpc_load_shed;
        let mut server_builder =
            ServerBuilder::from_config(&server_conf, GrpcMetrics::new(prometheus_registry));

        server_builder = server_builder.add_service(ValidatorServer::new(validator_service));

        let tls_config = tls.server_config(
            config.network_key_pair().copy().private(),
            SUI_TLS_SERVER_NAME.to_string(),
        );

        let network_address = config.network_address().clone();

        let server = ValidatorGrpcServer::new(async move {
            let server = server_builder
                .bind(&network_address, Some(tls_config))
                .await
                .unwrap_or_else(|err| panic!("Failed to bind to {network_address}: {err}"));
            info!("Listening to traffic on {}", server.local_addr());
            server.into_handle()
        });
        Ok((server, admission_queue))
    }

    pub fn state(&self) -> Arc<AuthorityState> {
        self.state.clone()
    }

    /// The embedded `sui-rpc-store` index backend, when the node is a
    /// fullnode with indexing enabled. Exposes the startup bootstrap
    /// decision and per-cohort watermarks for introspection (used by
    /// tests to observe restore/resume behavior across restarts without
    /// going through the RPC surface).
    pub fn embedded_rpc_store(&self) -> Option<&EmbeddedRpcStore> {
        self.embedded_rpc_store.as_ref()
    }

    #[cfg(any(test, msim))]
    pub fn connection_monitor_handle_for_testing(
        &self,
    ) -> &mysten_network::anemo_connection_monitor::ConnectionMonitorHandle {
        &self._connection_monitor_handle
    }

    #[cfg(feature = "testing")]
    pub fn p2p_known_peers_for_testing(&self) -> &KnownPeers {
        &self.p2p_known_peers
    }

    /// The epoch whose consensus has finished starting, and the value of
    /// `consensus_pq_network_key_mismatch` that its start set.
    #[cfg(any(test, msim))]
    pub async fn consensus_pq_network_key_mismatch_for_testing(&self) -> Option<(EpochId, i64)> {
        let consensus_manager = self
            .validator_components
            .lock()
            .await
            .as_ref()?
            .consensus_manager
            .clone();
        let epoch = consensus_manager.started_epoch().await?;
        let mismatch = self
            .registry_service
            .default_registry()
            .gather()
            .iter()
            .find(|family| family.name() == "consensus_pq_network_key_mismatch")
            .expect("consensus_pq_network_key_mismatch is registered")
            .get_metric()[0]
            .get_gauge()
            .value() as i64;
        Some((epoch, mismatch))
    }

    #[cfg(any(test, msim))]
    pub fn address_prober_metrics_for_testing(
        &self,
    ) -> std::sync::Arc<address_prober::AddressProberMetrics> {
        self.address_prober
            .as_ref()
            .expect("address prober should be running in tests")
            .metrics_for_testing()
    }

    #[cfg(feature = "testing")]
    pub fn prometheus_metrics_for_testing(&self) -> Vec<prometheus::proto::MetricFamily> {
        self.registry_service.default_registry().gather()
    }

    pub fn node_role(&self) -> NodeRole {
        self.state.load_epoch_store_one_call_per_task().node_role()
    }

    /// Returns the validator's `ConsensusAdapter` if this node currently has validator
    /// components running. The Arc is cloned out and the lock is released immediately
    /// so callers never hold the `validator_components` mutex across consensus
    /// submission.
    pub async fn consensus_adapter(&self) -> Option<Arc<ConsensusAdapter>> {
        self.validator_components
            .lock()
            .await
            .as_ref()
            .map(|c| c.consensus_adapter.clone())
    }

    // Only used for testing because of how epoch store is loaded.
    pub fn reference_gas_price_for_testing(&self) -> Result<u64, anyhow::Error> {
        self.state.reference_gas_price_for_testing()
    }

    pub fn clone_committee_store(&self) -> Arc<CommitteeStore> {
        self.state.committee_store().clone()
    }

    pub fn clone_checkpoint_store(&self) -> Arc<CheckpointStore> {
        self.checkpoint_store.clone()
    }

    pub fn clone_authority_store(&self) -> Arc<AuthorityStore> {
        self.state.authority_store()
    }

    pub fn clone_consensus_store(
        &self,
    ) -> Option<Arc<consensus_core::storage::rocksdb_store::RocksDBStore>> {
        self.validator_components
            .try_lock()
            .ok()?
            .as_ref()?
            .consensus_manager
            .consensus_store()
    }

    /// Clone an AuthorityAggregator currently used in this node, if the node is a fullnode.
    /// After reconfig, Transaction Driver builds a new AuthorityAggregator. The caller
    /// of this function will mostly likely want to call this again
    /// to get a fresh one.
    pub fn clone_authority_aggregator(
        &self,
    ) -> Option<Arc<AuthorityAggregator<NetworkAuthorityClient>>> {
        self.transaction_orchestrator
            .as_ref()
            .map(|to| to.clone_authority_aggregator())
    }

    pub fn transaction_orchestrator(
        &self,
    ) -> Option<Arc<TransactionOrchestrator<NetworkAuthorityClient>>> {
        self.transaction_orchestrator.clone()
    }

    /// This function awaits the completion of checkpoint execution of the current epoch,
    /// after which it initiates reconfiguration of the entire system.
    pub async fn monitor_reconfiguration(
        self: Arc<Self>,
        mut epoch_store: Arc<AuthorityPerEpochStore>,
    ) -> Result<()> {
        let checkpoint_executor_metrics =
            CheckpointExecutorMetrics::new(&self.registry_service.default_registry());

        // Holds the startup-specific deny-config broadcast setting; consumed by the
        // first iteration on which deny-config sharing is enabled in the protocol
        // config. Subsequent iterations fall back to the epoch-change setting.
        let mut broadcast_on_startup: Option<bool> =
            Some(self.config.peer_deny_sync_config.broadcast_on_startup);

        loop {
            let mut hasher_guard = self.global_state_hasher.lock().await;
            let hasher = hasher_guard.take().unwrap();
            info!(
                "Creating checkpoint executor for epoch {}",
                epoch_store.epoch()
            );
            let checkpoint_executor = CheckpointExecutor::new(
                epoch_store.clone(),
                self.checkpoint_store.clone(),
                self.state.clone(),
                hasher.clone(),
                self.backpressure_manager.clone(),
                self.config.checkpoint_executor_config.clone(),
                checkpoint_executor_metrics.clone(),
                self.subscription_service_checkpoint_sender.clone(),
                self.locally_built_checkpoint_publisher.clone(),
            );

            let run_with_range = self.config.run_with_range;

            let cur_epoch_store = self.state.load_epoch_store_one_call_per_task();

            // Update the current protocol version metric.
            self.metrics
                .current_protocol_version
                .set(cur_epoch_store.protocol_config().version.as_u64() as i64);

            // Advertise capabilities to committee, if we are a validator.
            // FullNodes that state sync via consensus will also have validator components, by they are not supposed to submit any capabilities.
            if let Some(components) = &*self.validator_components.lock().await
                && cur_epoch_store.is_validator()
            {
                // TODO: without this sleep, the consensus message is not delivered reliably.
                tokio::time::sleep(Duration::from_millis(1)).await;

                let config = cur_epoch_store.protocol_config();
                let mut supported_protocol_versions = self
                    .config
                    .supported_protocol_versions
                    .expect("Supported versions should be populated")
                    // no need to send digests of versions less than the current version
                    .truncate_below(config.version);

                while supported_protocol_versions.max > config.version {
                    let proposed_protocol_config = ProtocolConfig::get_for_version(
                        supported_protocol_versions.max,
                        cur_epoch_store.get_chain(),
                    );

                    if proposed_protocol_config.enable_accumulators()
                        && !epoch_store.accumulator_root_exists()
                    {
                        error!(
                            "cannot upgrade to protocol version {:?} because accumulator root does not exist",
                            supported_protocol_versions.max
                        );
                        supported_protocol_versions.max = supported_protocol_versions.max.prev();
                    } else {
                        break;
                    }
                }

                let binary_config = config.binary_config(None);
                let transaction = ConsensusTransaction::new_capability_notification_v2(
                    AuthorityCapabilitiesV2::new(
                        self.state.name,
                        cur_epoch_store.get_chain_identifier().chain(),
                        supported_protocol_versions,
                        self.state
                            .get_available_system_packages(&binary_config)
                            .await,
                    ),
                );
                info!(?transaction, "submitting capabilities to consensus");
                components.consensus_adapter.submit(
                    transaction,
                    None,
                    &cur_epoch_store,
                    None,
                    None,
                )?;

                // Reconcile our shared TransactionDenyConfig vote with the (possibly
                // restart-edited) local config.
                if cur_epoch_store
                    .protocol_config()
                    .share_transaction_deny_config_in_consensus()
                {
                    let sync_cfg = &self.config.peer_deny_sync_config;
                    let is_startup = broadcast_on_startup.is_some();
                    let should_broadcast = broadcast_on_startup
                        .take()
                        .unwrap_or(sync_cfg.broadcast_on_epoch_change);
                    let manager = self.state.transaction_deny_config_manager();
                    let publish = |rules: Option<TransactionDenyRules>| {
                        if let Err(e) = manager.submit_broadcast(
                            rules,
                            &components.consensus_adapter,
                            &cur_epoch_store,
                        ) {
                            warn!("Failed to broadcast transaction deny config: {e:?}");
                        }
                    };
                    let use_v2 = cur_epoch_store
                        .protocol_config()
                        .share_transaction_deny_config_v2();
                    let local_rules = manager.local().rules();
                    let shareable = shareable_rules(local_rules.clone(), use_v2);
                    let action = deny_config_broadcast_payload(
                        &shareable,
                        should_broadcast,
                        is_startup,
                        manager.may_have_outstanding_broadcast(),
                        use_v2,
                    );
                    // Warn only when the omission changes what is sent: a broadcast without
                    // the schemes, or a withdrawal because only schemes were configured.
                    if should_broadcast
                        && omits_signature_schemes(local_rules, use_v2)
                        && (shareable.is_empty()
                            || matches!(action, DenyConfigBroadcastAction::Broadcast(_)))
                    {
                        warn!(
                            "Omitting denied_signature_schemes from the shared deny config: \
                             not supported by current protocol version",
                        );
                    }
                    match action {
                        DenyConfigBroadcastAction::Skip => {}
                        DenyConfigBroadcastAction::Broadcast(rules) => publish(Some(rules)),
                        DenyConfigBroadcastAction::Withdraw => publish(None),
                    }
                }
            }

            let mut p2p_auth_key_choice = P2pAuthKeyChoice::default();
            self.show_p2p_auth_key(
                cur_epoch_store.epoch_start_state(),
                cur_epoch_store.committee(),
                &mut p2p_auth_key_choice,
            );
            let is_validator = self.config.intended_node_role().is_validator();
            let checks_p2p_auth_key = is_validator
                && !uses_peer_id_key_only(&self.config)
                && configured_p2p_auth_private_keys(&self.config).len() > 1;
            let mut p2p_auth_key_check = tokio::time::interval(P2P_AUTH_KEY_CHECK_INTERVAL);
            p2p_auth_key_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let checks_next_key =
                is_validator && cur_epoch_store.protocol_config().validator_pq_pubkeys();
            let mut next_key_check = tokio::time::interval(NEXT_PQ_NETWORK_KEY_CHECK_INTERVAL);
            next_key_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let stop_condition = {
                let run_epoch = checkpoint_executor.run_epoch(run_with_range);
                tokio::pin!(run_epoch);
                loop {
                    tokio::select! {
                        stop_condition = &mut run_epoch => break stop_condition,
                        _ = next_key_check.tick(), if checks_next_key => {
                            self.check_own_next_pq_network_key();
                        }
                        _ = p2p_auth_key_check.tick(), if checks_p2p_auth_key => {
                            self.show_p2p_auth_key(
                                cur_epoch_store.epoch_start_state(),
                                cur_epoch_store.committee(),
                                &mut p2p_auth_key_choice,
                            );
                        }
                    }
                }
            };

            if stop_condition == StopReason::RuntimeShutdown {
                return Ok(());
            }

            if stop_condition == StopReason::RunWithRangeCondition {
                SuiNode::shutdown(&self).await;
                self.shutdown_channel_tx
                    .send(run_with_range)
                    .expect("RunWithRangeCondition met but failed to send shutdown message");
                return Ok(());
            }

            // Safe to call because we are in the middle of reconfiguration.
            let latest_system_state = self
                .state
                .get_object_cache_reader()
                .get_sui_system_state_object_unsafe()
                .expect("Read Sui System State object cannot fail");

            #[cfg(msim)]
            if !self
                .sim_state
                .sim_safe_mode_expected
                .load(Ordering::Relaxed)
            {
                debug_assert!(!latest_system_state.safe_mode());
            }

            #[cfg(not(msim))]
            debug_assert!(!latest_system_state.safe_mode());

            if let Err(err) = self.end_of_epoch_channel.send(latest_system_state.clone())
                && self.state.is_fullnode(&cur_epoch_store)
            {
                warn!(
                    "Failed to send end of epoch notification to subscriber: {:?}",
                    err
                );
            }

            cur_epoch_store.record_is_safe_mode_metric(latest_system_state.safe_mode());
            // The system state and the keys are read from the same cache after the node
            // executed the last checkpoint of the epoch, and the current keys change only at an
            // epoch change. The keys therefore belong to the system state, and the epoch check
            // of this function cannot fail here.
            let mut new_epoch_start_state = new_epoch_start_system_state(
                latest_system_state,
                cur_epoch_store.get_chain(),
                self.state.get_object_store().as_ref(),
            )
            .expect("Failed to build the epoch start state with the post-quantum public keys");

            self.auth_agg.store(Arc::new(
                self.auth_agg
                    .load()
                    .recreate_with_new_epoch_start_state(&new_epoch_start_state),
            ));

            let next_epoch_committee = new_epoch_start_state.get_sui_committee();
            let next_epoch = next_epoch_committee.epoch();
            assert_eq!(cur_epoch_store.epoch() + 1, next_epoch);

            info!(
                next_epoch,
                "Finished executing all checkpoints in epoch. About to reconfigure the system."
            );

            fail_point_async!("reconfig_delay");

            cur_epoch_store.record_epoch_reconfig_start_time_metric();

            // Before the addresses, so that a new validator with a key on record is not dialed on
            // its Ed25519 key. A protocol version that this binary does not support stops the node
            // below, so the keys stay as they are.
            if let Some(protocol_config) = ProtocolConfig::get_for_version_if_supported(
                new_epoch_start_state.protocol_version(),
                cur_epoch_store.get_chain(),
            ) {
                // Also if this epoch change turns the flag off: nodes that have not reached the new
                // epoch still take only the previous key.
                if protocol_config.p2p_pq_auth() || cur_epoch_store.protocol_config().p2p_pq_auth()
                {
                    new_epoch_start_state = new_epoch_start_state
                        .with_previous_pq_network_keys(cur_epoch_store.epoch_start_state());
                }
                set_p2p_auth_keys(
                    &self.config,
                    &self.p2p_known_peers,
                    p2p_auth_keys(&new_epoch_start_state, &protocol_config),
                    unparsed_p2p_auth_keys(&new_epoch_start_state, &protocol_config),
                    &self.metrics,
                );
                self.show_p2p_auth_key(
                    &new_epoch_start_state,
                    &next_epoch_committee,
                    &mut P2pAuthKeyChoice::default(),
                );
            }

            check_own_pq_network_key(&self.config, &new_epoch_start_state, &self.metrics);

            update_peer_addresses(
                &self.config,
                &self.endpoint_manager,
                &new_epoch_start_state,
                Some(cur_epoch_store.epoch_start_state()),
            );

            let mut validator_components_lock_guard = self.validator_components.lock().await;

            // The following code handles 4 different cases, depending on whether the node
            // was a validator in the previous epoch, and whether the node is a validator
            // in the new epoch.
            let new_epoch_store = self
                .reconfigure_state(
                    &self.state,
                    &cur_epoch_store,
                    next_epoch_committee.clone(),
                    new_epoch_start_state,
                    hasher.clone(),
                )
                .await;

            let new_role = new_epoch_store.node_role();
            if !new_role.is_validator()
                && let Some(context) = &self.transaction_pool_context
            {
                context.set_unavailable(next_epoch);
            }

            let new_validator_components = if let Some(ValidatorComponents {
                validator_server_handle,
                validator_overload_monitor_handle,
                consensus_manager,
                consensus_store_pruner,
                consensus_adapter,
                checkpoint_metrics,
                sui_tx_validator_metrics,
                admission_queue,
                transaction_pool_context,
            }) = validator_components_lock_guard.take()
            {
                info!("Reconfiguring node (was running consensus).");

                fail_point_async!("consensus_transaction_pool_reconfig_before_shutdown");
                consensus_manager.shutdown().await;
                info!("Consensus has shut down.");

                // A node that left the committee must stop serving validator RPCs. The server
                // owns per-epoch state (e.g. the admission queue), so leaving it running would
                // also keep the previous epoch's store alive for the rest of the process.
                let validator_server_handle = match validator_server_handle {
                    Some(server) if !new_role.is_validator() => {
                        info!("Node is no longer a validator, shutting down validator gRPC server");
                        server.shutdown().await;
                        None
                    }
                    other => other,
                };

                if let Some(handle) = &self.address_prober {
                    handle.leave_committee();
                }

                info!("Epoch store finished reconfiguration.");

                // No other components should be holding a strong reference to state hasher
                // at this point. Confirm here before we swap in the new hasher.
                let global_state_hasher_metrics = Arc::into_inner(hasher)
                    .expect("Object state hasher should have no other references at this point")
                    .metrics();
                let new_hasher = Arc::new(GlobalStateHasher::new(
                    self.state.get_global_state_hash_store().clone(),
                    global_state_hasher_metrics,
                ));
                let weak_hasher = Arc::downgrade(&new_hasher);
                *hasher_guard = Some(new_hasher);

                consensus_store_pruner.prune(next_epoch).await;

                if new_role.runs_consensus() {
                    info!("Restarting consensus as {new_role}");
                    let components = Self::start_epoch_specific_validator_components(
                        &self.config,
                        self.state.clone(),
                        consensus_adapter,
                        self.checkpoint_store.clone(),
                        new_epoch_store.clone(),
                        self.state_sync_handle.clone(),
                        self.randomness_handle.clone(),
                        self.randomness_receiver_handle.clone(),
                        consensus_manager,
                        consensus_store_pruner,
                        weak_hasher,
                        self.backpressure_manager.clone(),
                        validator_server_handle,
                        validator_overload_monitor_handle,
                        checkpoint_metrics,
                        self.metrics.clone(),
                        sui_tx_validator_metrics,
                        admission_queue,
                        transaction_pool_context.clone(),
                        new_role,
                        self.locally_built_checkpoint_publisher.clone(),
                    )
                    .await?;
                    self.update_address_prober_epoch(
                        &new_epoch_store,
                        &components.consensus_manager,
                    );
                    Some(components)
                } else {
                    info!(
                        "This node has new role {new_role} and no longer runs consensus after reconfiguration"
                    );
                    self.backpressure_manager
                        .set_checkpoint_rebuild_pending(false);
                    None
                }
            } else {
                // No other components should be holding a strong reference to state hasher
                // at this point. Confirm here before we swap in the new hasher.
                let global_state_hasher_metrics = Arc::into_inner(hasher)
                    .expect("Object state hasher should have no other references at this point")
                    .metrics();
                let new_hasher = Arc::new(GlobalStateHasher::new(
                    self.state.get_global_state_hash_store().clone(),
                    global_state_hasher_metrics,
                ));
                let weak_hasher = Arc::downgrade(&new_hasher);
                *hasher_guard = Some(new_hasher);

                if new_role.runs_consensus() {
                    info!("Promoting node to {new_role}, starting consensus components");

                    let mut components = Self::construct_validator_components(
                        self.config.clone(),
                        self.state.clone(),
                        Arc::new(next_epoch_committee.clone()),
                        new_epoch_store.clone(),
                        self.checkpoint_store.clone(),
                        self.state_sync_handle.clone(),
                        self.randomness_handle.clone(),
                        weak_hasher,
                        self.backpressure_manager.clone(),
                        &self.registry_service,
                        self.transaction_pool_context.clone(),
                        &self.consensus_adapter_metrics,
                        self.metrics.clone(),
                        self.checkpoint_metrics.clone(),
                        new_role,
                        self.randomness_receiver_handle.clone(),
                        self.locally_built_checkpoint_publisher.clone(),
                    )
                    .await?;

                    if new_role.is_validator() {
                        components.validator_server_handle = Some(
                            components
                                .validator_server_handle
                                .take()
                                .unwrap()
                                .start()
                                .await,
                        );

                        self.endpoint_manager
                            .set_consensus_address_updater(components.consensus_manager.clone());
                    }

                    self.update_address_prober_epoch(
                        &new_epoch_store,
                        &components.consensus_manager,
                    );
                    Some(components)
                } else {
                    None
                }
            };
            *validator_components_lock_guard = new_validator_components;

            if cfg!(msim)
                && !matches!(
                    self.config
                        .authority_store_pruning_config
                        .num_epochs_to_retain_for_checkpoints(),
                    None | Some(u64::MAX) | Some(0)
                )
            {
                self.state
                    .prune_checkpoints_for_eligible_epochs_for_testing(
                        self.config.clone(),
                        sui_core::authority::authority_store_pruner::AuthorityStorePruningMetrics::new_for_test(),
                    )
                    .await?;
            }

            let prev_epoch = epoch_store.epoch();
            let prev_epoch_store = Arc::downgrade(&epoch_store);
            drop(cur_epoch_store);
            epoch_store = new_epoch_store;
            spawn_monitored_task!(Self::check_epoch_store_released(
                prev_epoch_store,
                prev_epoch
            ));
            info!("Reconfiguration finished");
        }
    }

    /// Verifies that nothing holds on to the previous epoch's `AuthorityPerEpochStore` once
    /// reconfiguration is complete. A lingering reference keeps that epoch's DB handles and
    /// caches alive for the rest of the process lifetime.
    async fn check_epoch_store_released(
        prev_epoch_store: Weak<AuthorityPerEpochStore>,
        prev_epoch: EpochId,
    ) {
        let grace_period = epoch_store_release_grace_period();
        tokio::time::sleep(grace_period).await;
        let strong_count = prev_epoch_store.strong_count();
        if strong_count > 0 {
            debug_fatal!(
                "AuthorityPerEpochStore for epoch {prev_epoch} still has {strong_count} strong \
                 references {grace_period:?} after reconfiguration"
            );
        } else {
            info!(prev_epoch, "Previous epoch store released");
        }
    }

    async fn shutdown(&self) {
        if let Some(validator_components) = &*self.validator_components.lock().await {
            validator_components.consensus_manager.shutdown().await;
        }
        if let Some(context) = &self.transaction_pool_context {
            context.set_unavailable(self.state.load_epoch_store_one_call_per_task().epoch());
        }
    }

    async fn reconfigure_state(
        &self,
        state: &Arc<AuthorityState>,
        cur_epoch_store: &AuthorityPerEpochStore,
        next_epoch_committee: Committee,
        next_epoch_start_system_state: EpochStartSystemState,
        global_state_hasher: Arc<GlobalStateHasher>,
    ) -> Arc<AuthorityPerEpochStore> {
        let next_epoch = next_epoch_committee.epoch();

        let last_checkpoint = self
            .checkpoint_store
            .get_epoch_last_checkpoint(cur_epoch_store.epoch())
            .expect("Error loading last checkpoint for current epoch")
            .expect("Could not load last checkpoint for current epoch");

        let last_checkpoint_seq = *last_checkpoint.sequence_number();

        assert_eq!(
            Some(last_checkpoint_seq),
            self.checkpoint_store
                .get_highest_executed_checkpoint_seq_number()
                .expect("Error loading highest executed checkpoint sequence number")
        );

        let epoch_start_configuration = EpochStartConfiguration::new(
            next_epoch_start_system_state,
            *last_checkpoint.digest(),
            state.get_object_store().as_ref(),
            EpochFlag::default_flags_for_new_epoch(&state.config),
        )
        .expect("EpochStartConfiguration construction cannot fail");

        let new_epoch_store = self
            .state
            .reconfigure(
                cur_epoch_store,
                self.config.supported_protocol_versions.unwrap(),
                next_epoch_committee,
                epoch_start_configuration,
                global_state_hasher,
                &self.config.expensive_safety_check_config,
                last_checkpoint_seq,
            )
            .await
            .expect("Reconfigure authority state cannot fail");
        info!(next_epoch, "Node State has been reconfigured");
        assert_eq!(next_epoch, new_epoch_store.epoch());
        self.state.get_reconfig_api().update_epoch_flags_metrics(
            cur_epoch_store.epoch_start_config().flags(),
            new_epoch_store.epoch_start_config().flags(),
        );

        new_epoch_store
    }

    /// Reports a Network key that takes effect for this validator in the next epoch and is not a key
    /// of the config, so that the operator can fix it before peers start to refuse the node.
    fn check_own_next_pq_network_key(&self) {
        let next_key = self
            .state
            .get_object_cache_reader()
            .get_sui_system_state_object_unsafe()
            .and_then(|system_state| {
                system_state.next_epoch_pq_network_key(
                    self.state.get_object_store().as_ref(),
                    &self.config.protocol_public_key(),
                )
            });
        let next_key = match next_key {
            Ok(next_key) => next_key.as_ref().and_then(to_auth_public_key),
            Err(err) => {
                debug!("Could not read the post-quantum Network key of the next epoch: {err}");
                return;
            }
        };
        let mismatch = next_key.is_some_and(|next_key| {
            uses_peer_id_key_only(&self.config)
                || configured_p2p_auth_private_keys(&self.config)
                    .iter()
                    .all(|key| key.public_key() != next_key)
        });
        let gauge = &self.metrics.p2p_pq_own_next_key_mismatch;
        if mismatch && gauge.get() == 0 {
            error!(
                "The post-quantum Network key that this validator registered for the next epoch is \
                 not its pq-network-key or next-pq-network-key, or its p2p-config sets \
                 authentication to peer-id-key. With p2p_pq_auth on, peers start to refuse it on \
                 the p2p network when the key takes effect, or one epoch later if the key replaces \
                 one of its config, its network-key-pair does not change and authentication is not \
                 peer-id-key"
            );
        }
        gauge.set(mismatch as i64);
    }

    /// Makes the p2p network show the post-quantum key for this point of the epoch, or the other
    /// key of the config if the node does not reach the committee with that one and is late or has
    /// neither key on record.
    fn show_p2p_auth_key(
        &self,
        epoch_start_state: &EpochStartSystemState,
        committee: &Committee,
        choice: &mut P2pAuthKeyChoice,
    ) {
        let Some(network) = self.p2p_network.upgrade() else {
            return;
        };
        let now_ms = now_ms();
        let configured = configured_p2p_auth_private_keys(&self.config);
        let may_try_other_key =
            is_late(
                epoch_start_state.epoch_start_timestamp_ms(),
                epoch_start_state.epoch_duration_ms(),
                now_ms,
            ) || !has_key_on_record(&self.config, &configured, epoch_start_state);
        let needs_trial =
            may_try_other_key && !reaches_committee(epoch_start_state, committee, &network.peers());
        let key = choice.update(
            &configured,
            p2p_auth_private_key(&self.config, epoch_start_state, now_ms),
            needs_trial,
            Instant::now(),
        );
        network.set_auth_private_key(key);
    }

    pub fn get_config(&self) -> &NodeConfig {
        &self.config
    }

    pub fn randomness_handle(&self) -> randomness::Handle {
        self.randomness_handle.clone()
    }

    pub fn state_sync_handle(&self) -> state_sync::Handle {
        self.state_sync_handle.clone()
    }

    pub fn endpoint_manager(&self) -> &EndpointManager {
        &self.endpoint_manager
    }

    pub async fn address_prober_report(&self) -> Option<address_prober::ProbeReport> {
        match &self.address_prober {
            Some(handle) => handle.probe_report().await,
            None => None,
        }
    }

    /// Get a short prefix of a digest for metric labels
    fn get_digest_prefix(digest: impl std::fmt::Display) -> String {
        let digest_str = digest.to_string();
        if digest_str.len() >= 8 {
            digest_str[0..8].to_string()
        } else {
            digest_str
        }
    }

    /// Check for previously detected forks and handle them appropriately.
    /// For validators with fork recovery config, clear the fork if it matches the recovery config.
    /// For all other cases, block node startup if a fork is detected.
    async fn check_and_recover_forks(
        checkpoint_store: &CheckpointStore,
        checkpoint_metrics: &CheckpointMetrics,
        fork_recovery: Option<&ForkRecoveryConfig>,
        build_version: &str,
    ) -> Result<()> {
        // Manual recovery from operator-supplied overrides; runs regardless of fork_crash_behavior
        // and only acts on the checkpoints / transactions explicitly listed in the config.
        if let Some(recovery) = fork_recovery {
            Self::try_recover_checkpoint_fork(checkpoint_store, recovery)?;
            Self::try_recover_transaction_fork(checkpoint_store, recovery)?;
        }

        let behavior = fork_recovery
            .map(|fr| fr.fork_crash_behavior)
            .unwrap_or_default();

        match behavior {
            ForkCrashBehavior::RecoverOncePerVersion => {
                Self::try_recover_forks(checkpoint_store, checkpoint_metrics, build_version)?;
            }
            ForkCrashBehavior::AwaitForkRecovery | ForkCrashBehavior::ReturnError => {}
        }

        if let Some(fork_info) = checkpoint_store
            .get_checkpoint_fork_detected()
            .map_err(|e| {
                error!("Failed to check for checkpoint fork: {:?}", e);
                e
            })?
        {
            Self::handle_checkpoint_fork(
                fork_info.checkpoint_seq,
                fork_info.checkpoint_digest,
                checkpoint_metrics,
                fork_recovery,
            )
            .await?;
        }
        if let Some(fork_info) = checkpoint_store
            .get_transaction_fork_detected()
            .map_err(|e| {
                error!("Failed to check for transaction fork: {:?}", e);
                e
            })?
        {
            Self::handle_transaction_fork(
                fork_info.tx_digest,
                fork_info.expected_effects_digest,
                fork_info.actual_effects_digest,
                checkpoint_metrics,
                fork_recovery,
            )
            .await?;
        }

        Ok(())
    }

    /// Manual recovery: for each `seq -> digest` override, if the locally computed checkpoint at
    /// `seq` differs, clear locally computed checkpoints from `seq` (and the checkpoint fork marker)
    /// so the node rebuilds toward the operator-specified digest.
    fn try_recover_checkpoint_fork(
        checkpoint_store: &CheckpointStore,
        recovery: &ForkRecoveryConfig,
    ) -> Result<()> {
        if recovery.checkpoint_overrides.is_empty() {
            return Ok(());
        }

        for (seq, expected_digest_str) in &recovery.checkpoint_overrides {
            let Ok(expected_digest) = CheckpointDigest::from_str(expected_digest_str) else {
                anyhow::bail!(
                    "Invalid checkpoint digest override for seq {}: {}",
                    seq,
                    expected_digest_str
                );
            };

            if let Some(local_summary) = checkpoint_store.get_locally_computed_checkpoint(*seq)? {
                let local_digest = sui_types::message_envelope::Message::digest(&local_summary);
                if local_digest != expected_digest {
                    info!(
                        seq,
                        local = %Self::get_digest_prefix(local_digest),
                        expected = %Self::get_digest_prefix(expected_digest),
                        "Fork recovery: clearing locally_computed_checkpoints from {} due to digest mismatch",
                        seq
                    );
                    checkpoint_store
                        .clear_locally_computed_checkpoints_from(*seq)
                        .context(
                            "Failed to clear locally computed checkpoints from override seq",
                        )?;
                }
            }
        }

        if let Some(fork_info) = checkpoint_store.get_checkpoint_fork_detected()?
            && recovery
                .checkpoint_overrides
                .contains_key(&fork_info.checkpoint_seq)
        {
            info!(
                "Fork recovery enabled: clearing checkpoint fork at seq {} with digest {:?}",
                fork_info.checkpoint_seq, fork_info.checkpoint_digest
            );
            checkpoint_store
                .clear_checkpoint_fork_detected()
                .expect("Failed to clear checkpoint fork detected marker");
        }
        Ok(())
    }

    /// Manual recovery: if the forked transaction is listed in transaction_overrides, clear its fork
    /// marker so the node proceeds on restart.
    fn try_recover_transaction_fork(
        checkpoint_store: &CheckpointStore,
        recovery: &ForkRecoveryConfig,
    ) -> Result<()> {
        if recovery.transaction_overrides.is_empty() {
            return Ok(());
        }

        if let Some(fork_info) = checkpoint_store.get_transaction_fork_detected()?
            && recovery
                .transaction_overrides
                .contains_key(&fork_info.tx_digest.to_string())
        {
            info!(
                "Fork recovery enabled: clearing transaction fork for tx {:?}",
                fork_info.tx_digest
            );
            checkpoint_store
                .clear_transaction_fork_detected()
                .expect("Failed to clear transaction fork detected marker");
        }
        Ok(())
    }

    /// Auto-recovery: clear fork markers (the affected seq/tx is read from the markers) so the
    /// node re-derives canonically. A marker is cleared only if both gates pass:
    ///
    /// - Version gate: the marker was recorded by a different binary version than the one now
    ///   running. The binary that forked would deterministically fork again, so clearing under
    ///   it would only add a second equivocation; the node hangs until a corrected binary is
    ///   deployed.
    /// - Certification gate: the marker records the certified checkpoint the node diverged
    ///   from. Markers carry it only when detection compared against a certificate already
    ///   durably persisted locally, so its presence proves the network certified the canonical
    ///   outcome. Recovery is deliberate equivocation — the node may have already signed the
    ///   forked result and will sign a different one after re-deriving — which is safe only
    ///   under that proof: a quorum certificate is irrevocable (a conflicting certificate would
    ///   require f+1 double-signers), so re-signing can no longer influence what finalizes.
    ///   Self-divergence markers (the node disagreeing with its own prior result rather than a
    ///   certificate) carry no certified reference and never pass; the node halts awaiting
    ///   operator intervention.
    fn try_recover_forks(
        checkpoint_store: &CheckpointStore,
        checkpoint_metrics: &CheckpointMetrics,
        build_version: &str,
    ) -> Result<()> {
        if let Some(fork_info) = checkpoint_store.get_checkpoint_fork_detected()? {
            if fork_info.binary_version == build_version {
                error!(
                    checkpoint_seq = fork_info.checkpoint_seq,
                    build_version,
                    "Fork recovery blocked: this binary version produced the checkpoint fork and \
                     would fork again. Halting; deploy a corrected binary to recover."
                );
                checkpoint_metrics
                    .fork_auto_recovery_awaiting_new_binary
                    .set(1);
            } else if fork_info.certified_checkpoint_digest.is_none() {
                // The builder re-derived a previously computed checkpoint differently: the fork
                // is against the node's own prior result, not a certified checkpoint, so there
                // is no canonical outcome to converge toward.
                error!(
                    checkpoint_seq = fork_info.checkpoint_seq,
                    checkpoint_digest = ?fork_info.checkpoint_digest,
                    "Fork recovery blocked: the builder re-derived its own previous checkpoint \
                     differently, so there is no certified checkpoint proving the canonical \
                     outcome to converge toward. Halting awaiting operator intervention."
                );
                checkpoint_metrics
                    .fork_auto_recovery_blocked_uncertified
                    .set(1);
            } else {
                info!(
                    checkpoint_seq = fork_info.checkpoint_seq,
                    checkpoint_digest = ?fork_info.checkpoint_digest,
                    forked_binary_version = ?fork_info.binary_version,
                    build_version,
                    "Fork recovery: clearing checkpoint fork and locally computed checkpoints \
                     from the forked sequence so the builder rebuilds toward the certified \
                     checkpoint"
                );
                checkpoint_store
                    .clear_locally_computed_checkpoints_from(fork_info.checkpoint_seq)
                    .context("Failed to clear locally computed checkpoints during fork recovery")?;
                checkpoint_store.clear_checkpoint_fork_detected()?;
                checkpoint_metrics.checkpoint_fork_auto_recovered.set(1);
            }
        }

        if let Some(fork_info) = checkpoint_store.get_transaction_fork_detected()? {
            if fork_info.binary_version == build_version {
                error!(
                    tx_digest = ?fork_info.tx_digest,
                    build_version,
                    "Fork recovery blocked: this binary version produced the transaction fork and \
                     would fork again. Halting; deploy a corrected binary to recover."
                );
                checkpoint_metrics
                    .fork_auto_recovery_awaiting_new_binary
                    .set(1);
            } else if fork_info.certified_checkpoint_seq.is_none() {
                error!(
                    tx_digest = ?fork_info.tx_digest,
                    "Fork recovery blocked: the expected effects of the forked transaction did \
                     not come from a certified checkpoint (they came from this validator's own \
                     previously signed effects), so the network has not provably certified the \
                     canonical outcome. Halting awaiting operator intervention."
                );
                checkpoint_metrics
                    .fork_auto_recovery_blocked_uncertified
                    .set(1);
            } else {
                info!(
                    tx_digest = ?fork_info.tx_digest,
                    expected_effects = ?fork_info.expected_effects_digest,
                    actual_effects = ?fork_info.actual_effects_digest,
                    certified_checkpoint_seq = ?fork_info.certified_checkpoint_seq,
                    forked_binary_version = ?fork_info.binary_version,
                    build_version,
                    "Fork recovery: clearing transaction fork; re-execution will converge toward \
                     the canonical certified effects"
                );
                checkpoint_store.clear_transaction_fork_detected()?;
                checkpoint_metrics.transaction_fork_auto_recovered.set(1);
            }
        }

        Ok(())
    }

    fn get_current_timestamp() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    async fn handle_checkpoint_fork(
        checkpoint_seq: u64,
        checkpoint_digest: CheckpointDigest,
        checkpoint_metrics: &CheckpointMetrics,
        fork_recovery: Option<&ForkRecoveryConfig>,
    ) -> Result<()> {
        checkpoint_metrics
            .checkpoint_fork_crash_mode
            .with_label_values(&[
                &checkpoint_seq.to_string(),
                &Self::get_digest_prefix(checkpoint_digest),
                &Self::get_current_timestamp().to_string(),
            ])
            .set(1);

        let behavior = fork_recovery
            .map(|fr| fr.fork_crash_behavior)
            .unwrap_or_default();

        match behavior {
            ForkCrashBehavior::AwaitForkRecovery | ForkCrashBehavior::RecoverOncePerVersion => {
                error!(
                    checkpoint_seq = checkpoint_seq,
                    checkpoint_digest = ?checkpoint_digest,
                    "Checkpoint fork detected! Node startup halted. Sleeping indefinitely."
                );
                futures::future::pending::<()>().await;
                unreachable!("pending() should never return");
            }
            ForkCrashBehavior::ReturnError => {
                error!(
                    checkpoint_seq = checkpoint_seq,
                    checkpoint_digest = ?checkpoint_digest,
                    "Checkpoint fork detected! Returning error."
                );
                Err(anyhow::anyhow!(
                    "Checkpoint fork detected! checkpoint_seq: {}, checkpoint_digest: {:?}",
                    checkpoint_seq,
                    checkpoint_digest
                ))
            }
        }
    }

    async fn handle_transaction_fork(
        tx_digest: TransactionDigest,
        expected_effects_digest: TransactionEffectsDigest,
        actual_effects_digest: TransactionEffectsDigest,
        checkpoint_metrics: &CheckpointMetrics,
        fork_recovery: Option<&ForkRecoveryConfig>,
    ) -> Result<()> {
        checkpoint_metrics
            .transaction_fork_crash_mode
            .with_label_values(&[
                &Self::get_digest_prefix(tx_digest),
                &Self::get_digest_prefix(expected_effects_digest),
                &Self::get_digest_prefix(actual_effects_digest),
                &Self::get_current_timestamp().to_string(),
            ])
            .set(1);

        let behavior = fork_recovery
            .map(|fr| fr.fork_crash_behavior)
            .unwrap_or_default();

        match behavior {
            ForkCrashBehavior::AwaitForkRecovery | ForkCrashBehavior::RecoverOncePerVersion => {
                error!(
                    tx_digest = ?tx_digest,
                    expected_effects_digest = ?expected_effects_digest,
                    actual_effects_digest = ?actual_effects_digest,
                    "Transaction fork detected! Node startup halted. Sleeping indefinitely."
                );
                futures::future::pending::<()>().await;
                unreachable!("pending() should never return");
            }
            ForkCrashBehavior::ReturnError => {
                error!(
                    tx_digest = ?tx_digest,
                    expected_effects_digest = ?expected_effects_digest,
                    actual_effects_digest = ?actual_effects_digest,
                    "Transaction fork detected! Returning error."
                );
                Err(anyhow::anyhow!(
                    "Transaction fork detected! tx_digest: {:?}, expected_effects: {:?}, actual_effects: {:?}",
                    tx_digest,
                    expected_effects_digest,
                    actual_effects_digest
                ))
            }
        }
    }
}

#[cfg(not(msim))]
impl SuiNode {
    async fn fetch_jwks(
        _authority: AuthorityName,
        provider: &OIDCProvider,
    ) -> SuiResult<Vec<(JwkId, JWK)>> {
        use fastcrypto_zkp::bn254::zk_login::fetch_jwks;
        use sui_types::error::SuiErrorKind;
        let client = reqwest::Client::new();
        fetch_jwks(provider, &client, true)
            .await
            .map_err(|_| SuiErrorKind::JWKRetrievalError.into())
    }
}

#[cfg(msim)]
impl SuiNode {
    pub fn get_sim_node_id(&self) -> sui_simulator::task::NodeId {
        self.sim_state.sim_node.id()
    }

    pub fn set_safe_mode_expected(&self, new_value: bool) {
        info!("Setting safe mode expected to {}", new_value);
        self.sim_state
            .sim_safe_mode_expected
            .store(new_value, Ordering::Relaxed);
    }

    #[allow(unused_variables)]
    async fn fetch_jwks(
        authority: AuthorityName,
        provider: &OIDCProvider,
    ) -> SuiResult<Vec<(JwkId, JWK)>> {
        get_jwk_injector()(authority, provider)
    }
}

/// The validator gRPC server. Binding is deferred until `start()` so that the rest of the node
/// can finish initializing first; once started, the server runs until `shutdown()` is called.
enum ValidatorGrpcServer {
    // Mutex is only needed to make the future Send
    Unstarted(Mutex<BoxFuture<'static, sui_http::ServerHandle>>),
    Started(sui_http::ServerHandle),
}

impl ValidatorGrpcServer {
    pub fn new(bind: impl Future<Output = sui_http::ServerHandle> + Send + 'static) -> Self {
        Self::Unstarted(Mutex::new(Box::pin(bind)))
    }

    pub async fn start(self) -> Self {
        match self {
            Self::Unstarted(bind) => Self::Started(bind.into_inner().await),
            Self::Started(_) => self,
        }
    }

    /// Stops accepting requests and waits for in-flight ones to drain. The serving task is
    /// owned by sui_http, so merely dropping this value leaves the server running.
    pub async fn shutdown(self) {
        if let Self::Started(handle) = self {
            handle.trigger_shutdown();
            match tokio::time::timeout(
                VALIDATOR_GRPC_SERVER_SHUTDOWN_TIMEOUT,
                handle.wait_for_shutdown(),
            )
            .await
            {
                Ok(()) => info!("Validator gRPC server stopped"),
                // Shutdown was triggered, so the server still winds down in the background.
                Err(e) => warn!(
                    error = ?e,
                    "Validator gRPC server did not stop within {VALIDATOR_GRPC_SERVER_SHUTDOWN_TIMEOUT:?}"
                ),
            }
        }
    }
}

/// The address prober's TLS options. Like consensus, it shows the configured post-quantum key
/// that is on record for us in `committee`, if any.
fn tls_options(
    config: &NodeConfig,
    committee: &consensus_config::Committee,
    protocol_config: &ProtocolConfig,
) -> sui_tls::TlsOptions {
    let network_key =
        consensus_config::NetworkPublicKey::new(config.network_key_pair().public().clone());
    let pq_network_key = sui_core::consensus_manager::pq_network_key_on_record(
        committee,
        &network_key,
        &config.pq_network_keys(),
    );
    sui_tls::TlsOptions {
        auth_private_key: pq_network_key.map(|pq_key| match pq_key {
            consensus_config::PqNetworkKey::MlDsa44(seed) => sui_tls::AuthPrivateKey::MlDsa44(seed),
        }),
        auth_keys_only: protocol_config.tls_pq_auth_only(),
        ..sui_core::authority_client::tls_options(protocol_config)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .expect("the clock is after the Unix epoch")
        .as_millis() as u64
}

/// The post-quantum keys of the config, whichever is in use.
fn configured_p2p_auth_private_keys(config: &NodeConfig) -> Vec<AuthPrivateKey> {
    [config.pq_network_key(), config.next_pq_network_key()]
        .into_iter()
        .flatten()
        .map(|consensus_config::PqNetworkKey::MlDsa44(seed)| AuthPrivateKey::MlDsa44(seed))
        .collect()
}

/// The post-quantum key that this node should show on the p2p network by its records.
///
/// In the epoch in which a new key of this validator takes effect, peers take the old one too.
/// Nodes that have not reached that epoch take only the old one, and nodes in the epoch after it
/// only the new one. So the node moves to the new key halfway through the epoch, by the clock.
/// [`P2pAuthKeyChoice`] covers a node whose peers are ahead of its records.
fn p2p_auth_private_key(
    config: &NodeConfig,
    epoch_start_state: &EpochStartSystemState,
    now_ms: u64,
) -> Option<AuthPrivateKey> {
    let name = config.protocol_public_key();
    let current = epoch_start_state.get_pq_public_key(&name, ValidatorPqPubkeyRole::Network);
    let previous = epoch_start_state.get_previous_pq_network_key(&name);
    let switch_ms = epoch_start_state
        .epoch_start_timestamp_ms()
        .saturating_add(epoch_start_state.epoch_duration_ms() / 2);
    select_p2p_auth_private_key(
        &configured_p2p_auth_private_keys(config),
        current.and_then(to_auth_public_key),
        previous.and_then(to_auth_public_key),
        switch_ms,
        now_ms,
    )
}

/// Whether peers that are in the epoch of `epoch_start_state` take one of the `configured` keys.
fn has_key_on_record(
    config: &NodeConfig,
    configured: &[AuthPrivateKey],
    epoch_start_state: &EpochStartSystemState,
) -> bool {
    let name = config.protocol_public_key();
    [
        epoch_start_state.get_pq_public_key(&name, ValidatorPqPubkeyRole::Network),
        epoch_start_state.get_previous_pq_network_key(&name),
    ]
    .into_iter()
    .flatten()
    .filter_map(to_auth_public_key)
    .any(|recorded| configured.iter().any(|key| key.public_key() == recorded))
}

fn select_p2p_auth_private_key(
    configured: &[AuthPrivateKey],
    current: Option<AuthPublicKey>,
    previous: Option<AuthPublicKey>,
    switch_ms: u64,
    now_ms: u64,
) -> Option<AuthPrivateKey> {
    let find = |recorded: Option<AuthPublicKey>| {
        let recorded = recorded?;
        configured
            .iter()
            .find(|key| key.public_key() == recorded)
            .cloned()
    };
    let (current, previous) = (find(current), find(previous));
    if current.is_some() && previous.is_some() && now_ms < switch_ms {
        return previous;
    }
    // A key that is not on record is shown too: a peer whose records are ahead may have it.
    current.or(previous).or_else(|| configured.first().cloned())
}

const P2P_AUTH_KEY_CHECK_INTERVAL: Duration = Duration::from_secs(10);
const NEXT_PQ_NETWORK_KEY_CHECK_INTERVAL: Duration = Duration::from_secs(60);

/// How long a node goes without the committee before it tries its other key. Longer than anemo's
/// default maximum dial backoff, so that peers dial the node while it shows each key. The node dials
/// its peers again as soon as the key changes.
const P2P_AUTH_KEY_TRIAL: Duration = Duration::from_secs(120);

/// The post-quantum key that this node shows on the p2p network in one epoch.
///
/// The records of a node that is behind its peers can name a key that the peers no longer take, and
/// without peers the node cannot get newer records. So a node that does not reach the committee
/// tries its two keys in turn if it is late, or if neither key is on record, because then peers in
/// the next epoch can have either one. Any other node keeps the key by its records, because an
/// outage is the likely reason that it reaches no one. After a halt of the network that is long
/// enough, every node is late.
#[derive(Default)]
struct P2pAuthKeyChoice {
    by_record: Option<AuthPublicKey>,
    shown: Option<AuthPrivateKey>,
    trial_since: Option<Instant>,
}

impl P2pAuthKeyChoice {
    fn update(
        &mut self,
        configured: &[AuthPrivateKey],
        by_record: Option<AuthPrivateKey>,
        needs_trial: bool,
        now: Instant,
    ) -> Option<AuthPrivateKey> {
        let by_record_public = by_record.as_ref().map(|key| key.public_key());
        if self.by_record != by_record_public {
            self.by_record = by_record_public;
            self.shown = by_record;
            self.trial_since = None;
        }
        if !needs_trial {
            self.trial_since = None;
            return self.shown.clone();
        }
        let since = *self.trial_since.get_or_insert(now);
        if now.duration_since(since) >= P2P_AUTH_KEY_TRIAL {
            let shown = self.shown.as_ref().map(|key| key.public_key());
            if let Some(other) = configured
                .iter()
                .find(|key| Some(key.public_key()) != shown)
            {
                warn!(
                    "The p2p network has no connections to validators with a third of the stake of \
                     this node's epoch. Showing the other post-quantum key on new connections"
                );
                self.shown = Some(other.clone());
            }
            self.trial_since = Some(now);
        }
        self.shown.clone()
    }
}

/// Whether the epoch should have ended so long ago that this node is probably behind the network.
fn is_late(epoch_start_ms: u64, epoch_duration_ms: u64, now_ms: u64) -> bool {
    let late_after_ms = epoch_duration_ms.saturating_add(epoch_duration_ms / 2);
    now_ms >= epoch_start_ms.saturating_add(late_after_ms)
}

/// Whether `peers` include validators with a third of the stake. A single validator is not enough:
/// it can be as far behind as this node. A network that moved on has two thirds, so the validators
/// that are behind together have less than a third.
fn reaches_committee(
    epoch_start_state: &EpochStartSystemState,
    committee: &Committee,
    peers: &[PeerId],
) -> bool {
    let stake: u64 = epoch_start_state
        .get_authority_names_to_peer_ids()
        .iter()
        .filter(|(_, peer_id)| peers.contains(peer_id))
        .map(|(name, _)| committee.weight(name))
        .sum();
    stake >= committee.validity_threshold()
}

/// Whether the p2p config makes this node use its Ed25519 key only, whatever is on record.
fn uses_peer_id_key_only(config: &NodeConfig) -> bool {
    let anemo_config = config.p2p_config.anemo_config.as_ref();
    anemo_config.and_then(|config| config.authentication) == Some(Authentication::PeerIdKey)
}

/// The post-quantum keys that the validators of the epoch have to authenticate with on the p2p
/// network, including this node's own. A validator that rotated its key at the start of the epoch
/// has two. Empty when `p2p_pq_auth` is off.
fn p2p_auth_keys(
    epoch_start_state: &EpochStartSystemState,
    protocol_config: &ProtocolConfig,
) -> Vec<(PeerId, AuthPublicKey)> {
    if !protocol_config.p2p_pq_auth() {
        return vec![];
    }
    epoch_start_state
        .get_peer_ids_to_pq_network_keys()
        .into_iter()
        .filter_map(|(peer_id, key)| Some((peer_id, to_auth_public_key(&key)?)))
        .collect()
}

/// The number of validators with a Network key on record that this binary cannot parse, so that
/// they connect on their Ed25519 key alone. 0 when `p2p_pq_auth` is off.
fn unparsed_p2p_auth_keys(
    epoch_start_state: &EpochStartSystemState,
    protocol_config: &ProtocolConfig,
) -> usize {
    if !protocol_config.p2p_pq_auth() {
        return 0;
    }
    let network = ValidatorPqPubkeyRole::Network;
    epoch_start_state
        .get_authority_names_to_peer_ids()
        .keys()
        .filter(|name| epoch_start_state.has_unparsed_pq_public_key(name, network))
        .count()
}

fn to_auth_public_key(key: &ValidatorPqPublicKey) -> Option<AuthPublicKey> {
    match key {
        ValidatorPqPublicKey::MLDSA44(key) => {
            Some(AuthPublicKey::MlDsa44(key.as_ref().to_vec().into()))
        }
        // A key of the Worker role only.
        ValidatorPqPublicKey::Ed25519FnDsa512(..) => None,
    }
}

/// Reports a Network key on record for this node that is not a key of its config. Runs whether or
/// not `p2p_pq_auth` is on, so that the operator can fix the key before the flag turns on.
/// `SuiNode::check_own_next_pq_network_key` reports a wrong key in the epoch before it takes
/// effect. After a rotation, peers take the previous key for one more epoch.
fn check_own_pq_network_key(
    config: &NodeConfig,
    epoch_start_state: &EpochStartSystemState,
    metrics: &SuiNodeMetrics,
) {
    let recorded = epoch_start_state
        .get_pq_public_key(
            &config.protocol_public_key(),
            ValidatorPqPubkeyRole::Network,
        )
        .and_then(to_auth_public_key);
    let configured = configured_p2p_auth_private_keys(config);
    let is_configured =
        |recorded: &AuthPublicKey| configured.iter().any(|key| key.public_key() == *recorded);
    let previous = epoch_start_state
        .get_previous_pq_network_key(&config.protocol_public_key())
        .and_then(to_auth_public_key);
    let has_pq_network_key = config.pq_network_key().is_some();
    // Without a `pq-network-key`, the first configured key is the `next-pq-network-key`.
    let is_pq_network_key =
        |recorded: &AuthPublicKey| has_pq_network_key && configured[0].public_key() == *recorded;
    let peer_id_key_only = uses_peer_id_key_only(config);
    let mismatch = recorded
        .as_ref()
        .is_some_and(|recorded| peer_id_key_only || !is_configured(recorded));
    if mismatch {
        error!(
            epoch = epoch_start_state.epoch(),
            has_pq_network_key,
            peer_id_key_only,
            has_replaced_key = !peer_id_key_only && previous.as_ref().is_some_and(is_configured),
            "The post-quantum Network key on record for this validator is not its pq-network-key \
             or next-pq-network-key, or its p2p-config sets authentication to peer-id-key. With \
             p2p_pq_auth on, peers refuse it on the p2p network, or from the next epoch on if \
             has_replaced_key is true"
        );
    } else if previous.is_none() && recorded.is_some_and(|recorded| !is_pq_network_key(&recorded)) {
        warn!(
            epoch = epoch_start_state.epoch(),
            "The post-quantum Network key on record for this validator is its \
             next-pq-network-key. Make it the pq-network-key"
        );
    }
    metrics.p2p_pq_own_key_mismatch.set(mismatch as i64);
}

/// Replaces the keys that peers have to authenticate with on the p2p network. Full nodes call
/// this too, so that they hold validators to the keys on record. Anemo drops the open
/// connections that the new keys do not allow.
fn set_p2p_auth_keys(
    config: &NodeConfig,
    known_peers: &KnownPeers,
    auth_keys: Vec<(PeerId, AuthPublicKey)>,
    unparsed: usize,
    metrics: &SuiNodeMetrics,
) {
    let peer_ids: HashSet<_> = auth_keys.iter().map(|(peer_id, _)| *peer_id).collect();
    let skipped = known_peers.set_auth_keys(auth_keys);
    for (peer_id, reason) in &skipped {
        error!(
            %peer_id,
            ?reason,
            keys_left = known_peers.auth_keys(peer_id).len(),
            "Post-quantum p2p key of validator cannot be used. Without another key it connects on \
             its Ed25519 key alone"
        );
    }
    let with_key = if uses_peer_id_key_only(config) {
        0
    } else {
        peer_ids
            .iter()
            .filter(|peer_id| !known_peers.auth_keys(peer_id).is_empty())
            .count()
    };
    metrics.p2p_pq_auth_keys.set(with_key as i64);
    metrics
        .p2p_pq_auth_keys_skipped
        .set((skipped.len() + unparsed) as i64);
}

/// Updates trusted peer addresses in the p2p network (for nodes configured as validators).
/// When `prev_epoch_start_state` is provided, validators that are no longer in the committee
/// have their Chain addresses cleared.
fn update_peer_addresses(
    config: &NodeConfig,
    endpoint_manager: &EndpointManager,
    epoch_start_state: &EpochStartSystemState,
    prev_epoch_start_state: Option<&EpochStartSystemState>,
) {
    if config.consensus_config().is_none() {
        return;
    }
    let new_peers: HashSet<PeerId> = epoch_start_state
        .get_validator_as_p2p_peers(config.protocol_public_key())
        .into_iter()
        .map(|(peer_id, address)| {
            endpoint_manager
                .update_endpoint(
                    EndpointId::P2p(peer_id),
                    AddressSource::Chain,
                    vec![address],
                )
                .expect("Updating peer addresses should not fail");
            peer_id
        })
        .collect();

    // Clear Chain addresses for validators that left the committee.
    if let Some(prev) = prev_epoch_start_state {
        for (peer_id, _) in prev.get_validator_as_p2p_peers(config.protocol_public_key()) {
            if !new_peers.contains(&peer_id) {
                endpoint_manager
                    .update_endpoint(EndpointId::P2p(peer_id), AddressSource::Chain, vec![])
                    .expect("Clearing peer addresses should not fail");
            }
        }
    }
}

/// On-disk directories of index backends that no longer exist: `rpc-index`
/// was the `RpcIndexStore` that the embedded `sui-rpc-store` replaced, and
/// `indexes` was the `IndexStore` behind the removed JSON-RPC service.
const LEGACY_INDEX_STORE_DIRS: [&str; 2] = ["rpc-index", "indexes"];

/// Remove the on-disk directories of the legacy index backends.
///
/// Their data is dead, so remove it on startup so a node upgraded from an
/// older version does not leave it lingering and wasting disk. Best-effort: a
/// node that never ran a legacy backend has nothing to remove, and a failure
/// to remove stale data must not block startup.
fn remove_legacy_index_stores(db_path: &Path) {
    for dir in LEGACY_INDEX_STORE_DIRS {
        let legacy_dir = db_path.join(dir);
        match std::fs::remove_dir_all(&legacy_dir) {
            Ok(()) => info!("removed legacy {dir} directory {}", legacy_dir.display()),
            // The common case: the node never ran the legacy backend, or it
            // was already cleaned up on a prior startup.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                "failed to remove legacy {dir} directory {}: {e:?}",
                legacy_dir.display()
            ),
        }
    }
}

async fn build_http_servers(
    state: Arc<AuthorityState>,
    store: RocksDbStore,
    perpetual_tables: &AuthorityPerpetualTables,
    transaction_orchestrator: &Option<Arc<TransactionOrchestrator<NetworkAuthorityClient>>>,
    config: &NodeConfig,
    prometheus_registry: &Registry,
    server_version: ServerVersion,
    node_role: NodeRole,
    embedded_rpc_store: Option<&EmbeddedRpcStore>,
    rpc_runtime: Option<&tokio::runtime::Handle>,
) -> Result<(
    HttpServers,
    Option<tokio::sync::broadcast::Sender<Arc<Checkpoint>>>,
    Option<tokio::sync::broadcast::Sender<Arc<LocallyBuiltCheckpoint>>>,
)> {
    if !node_role.is_fullnode() {
        // Validators only serve RPC when they opt in.
        let Some(rpc_config) = config.rpc().filter(|rpc| rpc.enable_validator_rpc()) else {
            return Ok((HttpServers::default(), None, None));
        };
        rpc_config.validate()?;
        let (rpc_router, locally_built_checkpoint_sender) = build_validator_rpc_router(
            state,
            store,
            perpetual_tables,
            config,
            prometheus_registry,
            server_version,
            rpc_runtime,
        )
        .await?;
        return Ok((
            on_rpc_runtime(rpc_runtime, || {
                serve_rpc_router(config, rpc_config.http_address, rpc_router)
            })?,
            None,
            Some(locally_built_checkpoint_sender),
        ));
    }

    if let Some(rpc_config) = config.rpc() {
        anyhow::ensure!(
            !rpc_config.enable_validator_rpc(),
            "rpc.enable-validator-rpc is only valid on validators"
        );
        rpc_config.validate()?;
    }

    info!("starting rpc service with config: {:?}", config.rpc);

    // When the embedded rpc-store is active, gate checkpoint delivery on the
    // index so a client that waits for a checkpoint can immediately read its
    // indexed state (matching the legacy synchronously-committed index).
    let indexed_checkpoint = embedded_rpc_store.map(|embedded| embedded.indexed_checkpoint_fn());
    let subscription_watermark_interval = config
        .rpc
        .as_ref()
        .and_then(|rpc| rpc.subscription_watermark_interval);
    let subscription_max_subscribers = config
        .rpc
        .as_ref()
        .and_then(|rpc| rpc.subscription_max_subscribers);
    let subscription_shards = config.rpc().map_or_else(
        || RpcConfig::default().subscription_shards(),
        RpcConfig::subscription_shards,
    );
    let initial_subscription_tip = state
        .get_checkpoint_store()
        .get_highest_executed_checkpoint()?
        .map(|checkpoint| SubscriptionTip::from_summary(checkpoint.data()));
    let (subscription_service_checkpoint_sender, subscription_service_handle) =
        on_rpc_runtime(rpc_runtime, || {
            SubscriptionService::build(
                prometheus_registry,
                indexed_checkpoint,
                subscription_watermark_interval,
                subscription_max_subscribers,
                Some(subscription_shards),
                initial_subscription_tip,
            )
        });
    let rpc_router = {
        // Serve the index read paths from the embedded rpc-store when it
        // is enabled. Raw chain data comes from the perpetual / checkpoint
        // stores either way.
        let reader: Arc<dyn RpcStateReader> = match embedded_rpc_store {
            Some(embedded) => Arc::new(RpcStoreReadStore::new(
                state.clone(),
                store,
                embedded.reader(),
            )),
            None => Arc::new(RestReadStore::new(state.clone(), store)),
        };
        let mut rpc_service = sui_rpc_api::RpcService::new(reader);
        rpc_service.with_server_version(server_version);

        if let Some(config) = config.rpc.clone() {
            rpc_service.with_config(config);
        }

        rpc_service.with_metrics(prometheus_registry);
        // The fullnode's traffic-control policy describes the proxies in front of this RPC
        // service, so its access log resolves client IPs the same way.
        rpc_service.with_client_id_source(
            config
                .policy_config
                .as_ref()
                .map(|policy| policy.client_id_source.clone())
                .unwrap_or_default(),
        );
        rpc_service.with_subscription_service(subscription_service_handle);
        rpc_service.with_monotonic_reads(sui_rpc_api::monotonic_read::HeightChanges {
            executed_checkpoint: state
                .get_checkpoint_store()
                .subscribe_highest_executed_checkpoint(),
            index_progress: embedded_rpc_store.map(|embedded| embedded.index_progress()),
        });

        if let Some(transaction_orchestrator) = transaction_orchestrator {
            rpc_service.with_executor(transaction_orchestrator.clone());
            // The driver knows which validators this node has been submitting to successfully,
            // which is what simulate names as a transaction's allowed proposers. Without a
            // selector, simulate leaves transactions unrestricted.
            if config.enable_simulate_allowed_proposers {
                rpc_service
                    .with_proposer_selector(transaction_orchestrator.transaction_driver().clone());
            }
        }

        // Tasks the router spawns, such as the one refreshing the monotonic-read heights, run on
        // the RPC runtime with the rest of the RPC tasks.
        on_rpc_runtime(rpc_runtime, || tokio::spawn(rpc_service.into_router())).await?
    };

    let http_address = config.fullnode_http_address();
    if let Some(json_rpc_address) = config.json_rpc_address {
        warn!(
            %json_rpc_address,
            "json-rpc-address is deprecated and will be removed; set rpc.http-address instead, \
             which takes precedence"
        );
    }

    Ok((
        on_rpc_runtime(rpc_runtime, || {
            serve_rpc_router(config, Some(http_address), rpc_router)
        })?,
        Some(subscription_service_checkpoint_sender),
        None,
    ))
}

/// Runs `spawn` with `rpc_runtime`, when given, as the current runtime, so that the RPC tasks it
/// spawns run there. `spawn` is synchronous because a runtime context cannot be held across an
/// await point.
fn on_rpc_runtime<T>(rpc_runtime: Option<&tokio::runtime::Handle>, spawn: impl FnOnce() -> T) -> T {
    let _rpc_runtime_context = rpc_runtime.map(tokio::runtime::Handle::enter);
    spawn()
}

/// Serves `rpc_router` over plain HTTP on `http_address` when it is given, and
/// over TLS on `rpc.https-address` when `rpc.tls` is set.
fn serve_rpc_router(
    config: &NodeConfig,
    http_address: Option<std::net::SocketAddr>,
    rpc_router: axum::Router,
) -> Result<HttpServers> {
    let router = with_rpc_http_layers(rpc_router);
    let server_config = rpc_server_config(config);

    let https = if let Some((tls_config, https_address)) = config
        .rpc()
        .and_then(|config| config.tls_config().map(|tls| (tls, config.https_address())))
    {
        let tls_server_config = https_rustls_config(tls_config.cert(), tls_config.key())?;
        let https = sui_http::Builder::new()
            .config(server_config.clone())
            .tls_config(tls_server_config)
            .serve(https_address, router.clone())
            .map_err(|e| anyhow::anyhow!(e))?;

        info!(
            https_address =? https.local_addr(),
            "HTTPS rpc server listening on {}",
            https.local_addr()
        );

        Some(https)
    } else {
        None
    };

    let http = http_address
        .map(|http_address| -> Result<_> {
            let http = sui_http::Builder::new()
                .config(server_config)
                .serve(http_address, router)
                .map_err(|e| anyhow::anyhow!(e))?;

            info!(
                http_address =? http.local_addr(),
                "HTTP rpc server listening on {}",
                http.local_addr()
            );

            Ok(http)
        })
        .transpose()?;

    Ok(HttpServers { http, https })
}

/// Builds the RPC router a validator serves, which streams each checkpoint as
/// soon as the validator builds it and each transaction and its events as soon
/// as the validator executes it; see `RpcConfig::enable_validator_rpc` for
/// what it serves. Returns the router and the sender that feeds it locally
/// built checkpoints.
async fn build_validator_rpc_router(
    state: Arc<AuthorityState>,
    store: RocksDbStore,
    perpetual_tables: &AuthorityPerpetualTables,
    config: &NodeConfig,
    prometheus_registry: &Registry,
    server_version: ServerVersion,
    rpc_runtime: Option<&tokio::runtime::Handle>,
) -> Result<(
    axum::Router,
    tokio::sync::broadcast::Sender<Arc<LocallyBuiltCheckpoint>>,
)> {
    let rpc_config = config.rpc().cloned().unwrap_or_default();
    info!("starting validator rpc service with config: {rpc_config:?}");

    let initial_subscription_tip = state
        .get_checkpoint_store()
        .get_highest_executed_checkpoint()?
        .map(|checkpoint| SubscriptionTip::from_summary(checkpoint.data()));
    let highest_committed_checkpoint = perpetual_tables.get_highest_committed_checkpoint()?;
    let (channels, subscription_service_handle) = on_rpc_runtime(rpc_runtime, || {
        SubscriptionService::build_for_locally_built_checkpoints(
            prometheus_registry,
            rpc_config.subscription_watermark_interval,
            rpc_config.subscription_max_subscribers,
            Some(rpc_config.subscription_shards()),
            initial_subscription_tip,
            highest_committed_checkpoint,
        )
    });
    state.set_locally_executed_transaction_publisher(LocallyExecutedTransactionPublisher::new(
        channels.executed_tx_sender,
        channels.active_tx_and_event_subscribers,
        channels.next_untouched_checkpoint,
        channels.drained_seq,
        prometheus_registry,
    ));

    let mut rpc_service = sui_rpc_api::RpcService::new(Arc::new(RestReadStore::new(state, store)));
    rpc_service.with_server_version(server_version);
    rpc_service.with_config(rpc_config);
    rpc_service.with_metrics(prometheus_registry);
    rpc_service.with_subscription_service(subscription_service_handle);
    rpc_service.with_validator_role();

    Ok((rpc_service.into_router().await, channels.checkpoint_sender))
}

fn with_rpc_http_layers(router: axum::Router) -> axum::Router {
    let layers = ServiceBuilder::new()
        .map_request(|mut request: axum::http::Request<_>| {
            if let Some(connect_info) = request.extensions().get::<sui_http::ConnectInfo>() {
                let axum_connect_info = axum::extract::ConnectInfo(connect_info.remote_addr);
                request.extensions_mut().insert(axum_connect_info);
            }
            request
        })
        .layer(axum::middleware::from_fn(server_timing_middleware))
        // Setup a permissive CORS policy
        .layer(
            tower_http::cors::CorsLayer::new()
                .allow_methods([http::Method::GET, http::Method::POST])
                .allow_origin(tower_http::cors::Any)
                .allow_headers(tower_http::cors::Any)
                .expose_headers(tower_http::cors::Any),
        );

    router.layer(layers)
}

/// On top of sui-http's hardened defaults (bounded concurrent streams;
/// transport keepalives stay disabled by default), bound connection
/// lifetime: GOAWAY at the configured age and force-close after the grace
/// period. The hard close is the only server-side mechanism that reclaims
/// streams wedged behind HTTP/2 flow-control windows that a stalled peer
/// never reopens, and connection age also bounds how long a vanished peer
/// can pin connection state, which keepalives would otherwise detect.
fn rpc_server_config(config: &NodeConfig) -> sui_http::Config {
    let rpc_config = config.rpc().cloned().unwrap_or_default();
    let mut server_config =
        sui_http::Config::default().max_connection_age_grace(rpc_config.max_connection_age_grace());
    if let Some(age) = rpc_config.max_connection_age() {
        server_config = server_config.max_connection_age(age);
    }
    server_config
}

/// Action to take with our deny-config network vote at a startup or epoch-change
/// transition, after reconciling against the current local config.
///
/// An oversized local config can't go on the wire (the consensus validator would reject
/// it), so it is treated as unshareable: on startup a stale prior vote is withdrawn
/// rather than left to diverge from the local config.
#[derive(Debug, PartialEq, Eq)]
enum DenyConfigBroadcastAction {
    /// Leave any existing on-network vote untouched.
    Skip,
    /// Publish these rules as our current vote.
    Broadcast(TransactionDenyRules),
    /// Publish a withdrawal of any prior vote.
    Withdraw,
}

fn deny_config_broadcast_payload(
    local_rules: &TransactionDenyRules,
    broadcast: bool,
    is_startup: bool,
    may_have_prior_broadcast: bool,
    use_v2: bool,
) -> DenyConfigBroadcastAction {
    let shareable = local_rules.is_empty() || check_share_limits(local_rules, use_v2).is_ok();
    if broadcast && shareable {
        // An empty local config broadcasts a withdrawal.
        if local_rules.is_empty() {
            DenyConfigBroadcastAction::Withdraw
        } else {
            DenyConfigBroadcastAction::Broadcast(local_rules.clone())
        }
    } else if is_startup && may_have_prior_broadcast {
        DenyConfigBroadcastAction::Withdraw
    } else {
        DenyConfigBroadcastAction::Skip
    }
}

/// Builds the HTTPS RPC server's rustls config from PEM files, pinning the
/// ring crypto provider.
///
/// `sui_http::Builder::tls_single_cert` resolves the provider from rustls
/// crate features and panics at runtime when more than one provider feature is
/// enabled in the final binary (e.g. `aws-lc-rs` is pulled in through
/// `aws-config` in the `sui` CLI), so the provider is pinned explicitly here
/// instead.
fn https_rustls_config(cert: &str, key: &str) -> Result<sui_http::rustls::ServerConfig> {
    use sui_http::rustls;
    use sui_http::rustls::pki_types::pem::PemObject;

    let certs = rustls::pki_types::CertificateDer::pem_file_iter(cert)
        .with_context(|| format!("failed to read TLS certificate chain from {cert}"))?
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse TLS certificate chain from {cert}"))?;
    let private_key = rustls::pki_types::PrivateKeyDer::from_pem_file(key)
        .with_context(|| format!("failed to read TLS private key from {key}"))?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(rustls::DEFAULT_VERSIONS)?
    .with_no_client_auth()
    .with_single_cert(certs, private_key)?;
    Ok(config)
}

#[derive(Default)]
struct HttpServers {
    #[allow(unused)]
    http: Option<sui_http::ServerHandle>,
    #[allow(unused)]
    https: Option<sui_http::ServerHandle>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus::Registry;
    use std::collections::BTreeMap;
    use sui_config::node::{ForkCrashBehavior, ForkRecoveryConfig};
    use sui_core::checkpoints::{CheckpointMetrics, CheckpointStore};
    use sui_types::base_types::SuiAddress;
    use sui_types::crypto::SignatureScheme;
    use sui_types::digests::{CheckpointDigest, TransactionDigest, TransactionEffectsDigest};

    #[test]
    fn p2p_auth_private_key_follows_the_record() {
        let key = |byte| AuthPrivateKey::MlDsa44([byte; 32]);
        let recorded = |byte| Some(key(byte).public_key());
        let select = |configured: &[u8], current, previous, now_ms| {
            let configured: Vec<_> = configured.iter().map(|byte| key(*byte)).collect();
            select_p2p_auth_private_key(&configured, current, previous, 100, now_ms)
                .map(|key| key.public_key())
        };

        // Nothing on record, or a key that is not in the config.
        assert_eq!(select(&[], None, None, 0), None);
        assert_eq!(select(&[1], None, None, 0), recorded(1));
        assert_eq!(select(&[1, 2], None, None, 0), recorded(1));
        assert_eq!(select(&[1, 2], recorded(3), None, 0), recorded(1));
        // One key, on record.
        assert_eq!(select(&[1], recorded(1), None, 0), recorded(1));
        // The new key is staged, then in effect, then the only one that peers take.
        assert_eq!(select(&[1, 2], recorded(1), None, 0), recorded(1));
        assert_eq!(select(&[1, 2], recorded(2), recorded(1), 99), recorded(1));
        assert_eq!(select(&[1, 2], recorded(2), recorded(1), 100), recorded(2));
        assert_eq!(select(&[1, 2], recorded(2), None, 0), recorded(2));
        // A node with one of the two keys shows it from the start.
        assert_eq!(select(&[2], recorded(2), recorded(1), 0), recorded(2));
        assert_eq!(select(&[1], recorded(2), recorded(1), 100), recorded(1));
    }

    #[test]
    fn p2p_auth_key_choice_tries_the_other_key_of_a_late_node() {
        let key = |byte| AuthPrivateKey::MlDsa44([byte; 32]);
        let public = |byte| Some(key(byte).public_key());
        let start = Instant::now();
        let at = |trials: u32| start + P2P_AUTH_KEY_TRIAL * trials;
        let two = [key(1), key(2)];

        let mut choice = P2pAuthKeyChoice::default();
        let mut update = |configured: &[AuthPrivateKey], by_record, needs_trial, now| {
            choice
                .update(configured, Some(key(by_record)), needs_trial, now)
                .map(|key| key.public_key())
        };
        assert_eq!(update(&two, 1, false, at(0)), public(1));
        assert_eq!(update(&two, 1, true, at(1)), public(1));
        assert_eq!(update(&two, 1, true, at(2)), public(2));
        // The other key stays while it works, and gets the same time to work.
        assert_eq!(update(&two, 1, false, at(3)), public(2));
        assert_eq!(update(&two, 1, true, at(4)), public(2));
        assert_eq!(update(&two, 1, true, at(5)), public(1));
        // A new key by the record is shown at once.
        assert_eq!(update(&two, 2, true, at(5)), public(2));
        assert_eq!(update(&two, 2, true, at(6)), public(1));

        let mut choice = P2pAuthKeyChoice::default();
        for trials in 0..3 {
            let shown = choice.update(&two[..1], Some(key(1)), true, at(trials));
            assert_eq!(shown.map(|key| key.public_key()), public(1));
        }
    }

    #[test]
    fn node_is_late_half_an_epoch_after_the_epoch_should_have_ended() {
        assert!(!is_late(1_000, 100, 1_149));
        assert!(is_late(1_000, 100, 1_150));
        assert!(!is_late(1_000, u64::MAX, u64::MAX - 1));
    }

    #[test]
    fn prober_shows_whichever_configured_pq_network_key_is_on_record() {
        let mut config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(std::num::NonZeroUsize::new(1).unwrap())
                .build()
                .validator_configs[0]
                .clone();
        let current = sui_config::node::SeedWithPath::new([1; 32]);
        let next = sui_config::node::SeedWithPath::new([2; 32]);
        config.pq_network_key = Some(sui_config::node::PqNetworkKeyWithPath::MlDsa44(current));
        config.next_pq_network_key = Some(sui_config::node::PqNetworkKeyWithPath::MlDsa44(next));
        let network_key =
            consensus_config::NetworkPublicKey::new(config.network_key_pair().public().clone());
        let (committee, _) = consensus_config::local_committee_and_keys(0, vec![1]);
        let committee = consensus_config::Committee::new(
            0,
            committee
                .authorities()
                .map(|(_, authority)| consensus_config::Authority {
                    network_key: network_key.clone(),
                    ..authority.clone()
                })
                .collect(),
        );
        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
        let shown = |seed: Option<[u8; 32]>| {
            let records = seed
                .map(|seed| {
                    (
                        network_key.clone(),
                        match sui_tls::AuthPrivateKey::MlDsa44(seed).public_key() {
                            sui_tls::AuthPublicKey::MlDsa44(key) => {
                                consensus_config::PqNetworkPublicKey::MlDsa44(key)
                            }
                        },
                    )
                })
                .into_iter()
                .collect();
            tls_options(
                &config,
                &committee.clone().with_pq_network_keys(&records),
                &protocol_config,
            )
            .auth_private_key
            .map(|key| key.public_key())
        };
        let public = |seed| Some(sui_tls::AuthPrivateKey::MlDsa44(seed).public_key());

        assert_eq!(shown(Some([1; 32])), public([1; 32]));
        assert_eq!(shown(Some([2; 32])), public([2; 32]));
        assert_eq!(shown(Some([3; 32])), None);
        assert_eq!(shown(None), None);
    }

    #[test]
    fn deny_config_broadcast_payload_decisions() {
        let empty = TransactionDenyRules::default();
        let populated = TransactionDenyRules {
            package_publish_disabled: true,
            ..Default::default()
        };
        let oversized = TransactionDenyRules {
            zklogin_disabled_providers: std::iter::once(
                "x".repeat(TransactionDenyRules::MAX_ZKLOGIN_PROVIDER_LENGTH + 1),
            )
            .collect(),
            ..Default::default()
        };

        // broadcast=true: (re-)broadcast the current local config.
        assert_eq!(
            deny_config_broadcast_payload(&populated, true, true, false, true),
            DenyConfigBroadcastAction::Broadcast(populated.clone()),
        );
        // broadcast=true with an empty local config: broadcast a withdrawal.
        assert_eq!(
            deny_config_broadcast_payload(&empty, true, true, false, true),
            DenyConfigBroadcastAction::Withdraw,
        );
        // Not broadcasting, startup, prior vote -> withdraw it.
        assert_eq!(
            deny_config_broadcast_payload(&populated, false, true, true, true),
            DenyConfigBroadcastAction::Withdraw,
        );
        // Not broadcasting, startup, no prior vote -> nothing.
        assert_eq!(
            deny_config_broadcast_payload(&populated, false, true, false, true),
            DenyConfigBroadcastAction::Skip,
        );
        // Epoch change (not startup) without broadcast -> nothing, even with a prior vote.
        assert_eq!(
            deny_config_broadcast_payload(&populated, false, false, true, true),
            DenyConfigBroadcastAction::Skip,
        );
        // An oversized local config is unshareable: broadcast=true falls back to
        // withdrawing a prior vote instead of attempting an (oversized) broadcast.
        assert_eq!(
            deny_config_broadcast_payload(&oversized, true, true, true, true),
            DenyConfigBroadcastAction::Withdraw,
        );
        assert_eq!(
            deny_config_broadcast_payload(&oversized, true, true, false, true),
            DenyConfigBroadcastAction::Skip,
        );
    }

    #[test]
    fn deny_config_broadcast_payload_checks_the_v1_encoding_when_v2_is_off() {
        let populated = TransactionDenyRules {
            package_publish_disabled: true,
            ..Default::default()
        };
        let oversized = TransactionDenyRules {
            zklogin_disabled_providers: std::iter::once(
                "x".repeat(TransactionDenyRules::MAX_ZKLOGIN_PROVIDER_LENGTH + 1),
            )
            .collect(),
            ..Default::default()
        };
        // The denied scheme puts V2 one entry over the limit, and V1 drops it.
        let over_v2_entry_limit = TransactionDenyRules {
            address_deny_list: (0..TransactionDenyRules::MAX_SHARE_ENTRIES)
                .map(|_| SuiAddress::random_for_testing_only())
                .collect(),
            denied_signature_schemes: [SignatureScheme::ED25519.into()].into(),
            ..Default::default()
        };

        assert_eq!(
            deny_config_broadcast_payload(&populated, true, true, false, false),
            DenyConfigBroadcastAction::Broadcast(populated.clone()),
        );
        assert_eq!(
            deny_config_broadcast_payload(&oversized, true, true, true, false),
            DenyConfigBroadcastAction::Withdraw,
        );
        assert_eq!(
            deny_config_broadcast_payload(&over_v2_entry_limit, true, true, false, false),
            DenyConfigBroadcastAction::Broadcast(over_v2_entry_limit.clone()),
        );
        assert_eq!(
            deny_config_broadcast_payload(&over_v2_entry_limit, true, true, true, true),
            DenyConfigBroadcastAction::Withdraw,
        );
    }

    // Present legacy `rpc-index` and `indexes` directories are removed, while
    // their siblings (such as the perpetual `store`) are left untouched, and a
    // missing directory is a no-op.
    #[test]
    fn removes_only_the_legacy_index_directories() {
        let db = tempfile::tempdir().unwrap();
        let rpc_index = db.path().join("rpc-index");
        let indexes = db.path().join("indexes");
        let sibling = db.path().join("store");
        for dir in [&rpc_index, &indexes, &sibling] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("CURRENT"), b"stale").unwrap();
        }

        remove_legacy_index_stores(db.path());
        assert!(
            !rpc_index.exists(),
            "legacy rpc-index directory should be gone"
        );
        assert!(!indexes.exists(), "legacy indexes directory should be gone");
        assert!(sibling.exists(), "sibling stores must be left untouched");

        // Idempotent: a second run (nothing to remove) does not error or touch
        // the siblings.
        remove_legacy_index_stores(db.path());
        assert!(!rpc_index.exists());
        assert!(!indexes.exists());
        assert!(sibling.exists());
    }

    // Halt / ReturnError never clear markers; ReturnError surfaces the fork as a startup error.
    #[tokio::test]
    async fn test_return_error_does_not_recover() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let checkpoint_metrics = CheckpointMetrics::new(&Registry::new());
        let cfg = ForkRecoveryConfig {
            transaction_overrides: Default::default(),
            checkpoint_overrides: Default::default(),
            fork_crash_behavior: ForkCrashBehavior::ReturnError,
        };

        // Checkpoint fork.
        checkpoint_store
            .record_checkpoint_fork_detected(
                42,
                CheckpointDigest::random(),
                Some(CheckpointDigest::random()),
            )
            .unwrap();
        let r = SuiNode::check_and_recover_forks(
            &checkpoint_store,
            &checkpoint_metrics,
            Some(&cfg),
            "v1",
        )
        .await;
        assert!(
            r.unwrap_err()
                .to_string()
                .contains("Checkpoint fork detected")
        );
        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_some()
        );
        checkpoint_store.clear_checkpoint_fork_detected().unwrap();

        // Transaction fork.
        checkpoint_store
            .record_transaction_fork_detected(
                TransactionDigest::random(),
                TransactionEffectsDigest::random(),
                TransactionEffectsDigest::random(),
                Some(1),
            )
            .unwrap();
        let r = SuiNode::check_and_recover_forks(
            &checkpoint_store,
            &checkpoint_metrics,
            Some(&cfg),
            "v1",
        )
        .await;
        assert!(
            r.unwrap_err()
                .to_string()
                .contains("Transaction fork detected")
        );
    }

    // A fork marker carrying the currently running binary version is never cleared — the binary
    // that forked would deterministically fork again — so the node hangs until a corrected
    // binary (different version) runs recovery.
    #[tokio::test]
    async fn test_same_binary_version_does_not_recover() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let checkpoint_metrics = CheckpointMetrics::new(&Registry::new());
        let seq = 7;
        // The fork is recorded by binary "v1", against a certified checkpoint.
        checkpoint_store.set_binary_version("v1");
        checkpoint_store
            .record_checkpoint_fork_detected(
                seq,
                CheckpointDigest::random(),
                Some(CheckpointDigest::random()),
            )
            .unwrap();

        // Restarting the same binary: recovery refused despite certification.
        SuiNode::try_recover_forks(&checkpoint_store, &checkpoint_metrics, "v1").unwrap();
        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_some()
        );
        assert_eq!(
            checkpoint_metrics
                .fork_auto_recovery_awaiting_new_binary
                .get(),
            1
        );
        assert_eq!(checkpoint_metrics.checkpoint_fork_auto_recovered.get(), 0);

        // Corrected binary (new version): recovers.
        SuiNode::try_recover_forks(&checkpoint_store, &checkpoint_metrics, "v2").unwrap();
        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_none()
        );
        assert_eq!(checkpoint_metrics.checkpoint_fork_auto_recovered.get(), 1);
    }

    // The default behavior (RecoverOncePerVersion) recovers with no fork-recovery config present.
    #[tokio::test]
    async fn test_default_recovers() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let checkpoint_metrics = CheckpointMetrics::new(&Registry::new());

        let tx_digest = TransactionDigest::random();
        // The fork was recorded by binary "v1"; its expected effects came from certified
        // checkpoint 3, so recovery under "v2" is permitted.
        checkpoint_store.set_binary_version("v1");
        checkpoint_store
            .record_transaction_fork_detected(
                tx_digest,
                TransactionEffectsDigest::random(),
                TransactionEffectsDigest::random(),
                Some(3),
            )
            .unwrap();

        let r =
            SuiNode::check_and_recover_forks(&checkpoint_store, &checkpoint_metrics, None, "v2")
                .await;
        assert!(r.is_ok());
        assert!(
            checkpoint_store
                .get_transaction_fork_detected()
                .unwrap()
                .is_none()
        );
        assert_eq!(checkpoint_metrics.transaction_fork_auto_recovered.get(), 1);
    }

    // checkpoint_overrides clears only the checkpoint fork marker (when the forked seq is listed); it
    // is decoupled from the transaction fork marker, which is cleared by transaction_overrides.
    #[tokio::test]
    async fn test_checkpoint_overrides_clear_checkpoint_marker_only() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let seq = 9;

        checkpoint_store
            .record_checkpoint_fork_detected(
                seq,
                CheckpointDigest::random(),
                Some(CheckpointDigest::random()),
            )
            .unwrap();
        checkpoint_store
            .record_transaction_fork_detected(
                TransactionDigest::random(),
                TransactionEffectsDigest::random(),
                TransactionEffectsDigest::random(),
                None,
            )
            .unwrap();

        // No overrides: both markers are left intact.
        SuiNode::try_recover_checkpoint_fork(&checkpoint_store, &ForkRecoveryConfig::default())
            .unwrap();
        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_some()
        );
        assert!(
            checkpoint_store
                .get_transaction_fork_detected()
                .unwrap()
                .is_some()
        );

        // Override for the forked seq: clears the checkpoint marker but leaves the transaction marker.
        let mut checkpoint_overrides = BTreeMap::new();
        checkpoint_overrides.insert(seq, CheckpointDigest::random().to_string());
        let cfg = ForkRecoveryConfig {
            transaction_overrides: Default::default(),
            checkpoint_overrides,
            fork_crash_behavior: ForkCrashBehavior::AwaitForkRecovery,
        };
        SuiNode::try_recover_checkpoint_fork(&checkpoint_store, &cfg).unwrap();
        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_none()
        );
        assert!(
            checkpoint_store
                .get_transaction_fork_detected()
                .unwrap()
                .is_some(),
            "checkpoint_overrides must not touch the transaction fork marker"
        );
    }

    // transaction_overrides clears the transaction fork marker when the forked tx is listed.
    #[tokio::test]
    async fn test_transaction_overrides_clear_transaction_marker() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let tx_digest = TransactionDigest::random();
        checkpoint_store
            .record_transaction_fork_detected(
                tx_digest,
                TransactionEffectsDigest::random(),
                TransactionEffectsDigest::random(),
                None,
            )
            .unwrap();

        // Unrelated override: marker stays.
        let mut transaction_overrides = BTreeMap::new();
        transaction_overrides.insert(TransactionDigest::random().to_string(), String::new());
        let cfg = ForkRecoveryConfig {
            transaction_overrides,
            checkpoint_overrides: Default::default(),
            fork_crash_behavior: ForkCrashBehavior::AwaitForkRecovery,
        };
        SuiNode::try_recover_transaction_fork(&checkpoint_store, &cfg).unwrap();
        assert!(
            checkpoint_store
                .get_transaction_fork_detected()
                .unwrap()
                .is_some()
        );

        // Override for the forked tx: marker cleared.
        let mut transaction_overrides = BTreeMap::new();
        transaction_overrides.insert(tx_digest.to_string(), String::new());
        let cfg = ForkRecoveryConfig {
            transaction_overrides,
            checkpoint_overrides: Default::default(),
            fork_crash_behavior: ForkCrashBehavior::AwaitForkRecovery,
        };
        SuiNode::try_recover_transaction_fork(&checkpoint_store, &cfg).unwrap();
        assert!(
            checkpoint_store
                .get_transaction_fork_detected()
                .unwrap()
                .is_none()
        );
    }

    // Under RecoverOncePerVersion, a checkpoint override clears the fork via the manual path
    // even when the auto path would refuse (here: the fork was recorded by the currently running
    // binary version and the sequence is not certified).
    #[tokio::test]
    async fn test_override_clears_fork_auto_recovery_refuses() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let checkpoint_metrics = CheckpointMetrics::new(&Registry::new());
        let seq = 5;
        checkpoint_store.set_binary_version("v1");
        checkpoint_store
            .record_checkpoint_fork_detected(
                seq,
                CheckpointDigest::random(),
                Some(CheckpointDigest::random()),
            )
            .unwrap();

        let mut checkpoint_overrides = BTreeMap::new();
        checkpoint_overrides.insert(seq, CheckpointDigest::random().to_string());
        let cfg = ForkRecoveryConfig {
            transaction_overrides: Default::default(),
            checkpoint_overrides,
            fork_crash_behavior: ForkCrashBehavior::RecoverOncePerVersion,
        };

        SuiNode::check_and_recover_forks(&checkpoint_store, &checkpoint_metrics, Some(&cfg), "v1")
            .await
            .unwrap();

        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_none()
        );
    }

    // A self-divergence checkpoint fork (the builder re-derived its own previous checkpoint
    // differently; no certified digest in the marker) is never auto-recovered, even under a new
    // binary version, because neither result is proven canonical. It requires operator
    // overrides.
    #[tokio::test]
    async fn test_self_divergence_checkpoint_fork_blocks_recovery() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let checkpoint_metrics = CheckpointMetrics::new(&Registry::new());
        let seq = 17;
        checkpoint_store.set_binary_version("v1");
        checkpoint_store
            .record_checkpoint_fork_detected(seq, CheckpointDigest::random(), None)
            .unwrap();

        SuiNode::try_recover_forks(&checkpoint_store, &checkpoint_metrics, "v2").unwrap();

        assert!(
            checkpoint_store
                .get_checkpoint_fork_detected()
                .unwrap()
                .is_some()
        );
        assert_eq!(
            checkpoint_metrics
                .fork_auto_recovery_blocked_uncertified
                .get(),
            1
        );
        assert_eq!(checkpoint_metrics.checkpoint_fork_auto_recovered.get(), 0);
    }

    // A transaction fork whose expected effects did not come from a certified checkpoint (i.e.
    // they came from this validator's own previously signed effects) is never auto-recovered,
    // even on a new binary version.
    #[tokio::test]
    async fn test_uncertified_transaction_fork_blocks_recovery() {
        let checkpoint_store = CheckpointStore::new_for_tests();
        let checkpoint_metrics = CheckpointMetrics::new(&Registry::new());
        checkpoint_store.set_binary_version("v1");
        checkpoint_store
            .record_transaction_fork_detected(
                TransactionDigest::random(),
                TransactionEffectsDigest::random(),
                TransactionEffectsDigest::random(),
                None,
            )
            .unwrap();

        SuiNode::try_recover_forks(&checkpoint_store, &checkpoint_metrics, "v2").unwrap();
        SuiNode::try_recover_forks(&checkpoint_store, &checkpoint_metrics, "v3").unwrap();

        assert!(
            checkpoint_store
                .get_transaction_fork_detected()
                .unwrap()
                .is_some()
        );
        assert_eq!(
            checkpoint_metrics
                .fork_auto_recovery_blocked_uncertified
                .get(),
            1
        );
    }
}
