// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde::Serialize;
use sui_indexer_alt_reader::ledger_grpc_reader::MAX_BATCH_GET_OBJECTS;
use sui_indexer_alt_reader::ledger_grpc_reader::MAX_BATCH_GET_TRANSACTIONS;
use sui_name_service::NameServiceConfig;
use sui_protocol_config::ProtocolConfig;
use sui_protocol_config::max_across_protocol;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SuiAddress;
use sui_types::traffic_control::ClientIdSource;

use crate::extensions::query_limits::QueryLimitsConfig;
use crate::extensions::timeout::TimeoutConfig;
use crate::pagination::PageLimits;
use crate::pagination::PaginationConfig;

pub use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;

#[derive(Default)]
pub struct RpcConfig {
    /// Constraints that the service will impose on requests.
    pub limits: Limits,

    /// Configuration for health checks.
    pub health: HealthConfig,

    /// Configure for SuiNS related RPC methods.
    pub name_service: NameServiceConfig,

    /// Configuration for the watermark task.
    pub watermark: WatermarkConfig,

    /// Configuration for zkLogin verification.
    pub zklogin: ZkLoginConfig,

    /// Configuration for streaming subscriptions.
    pub subscription: SubscriptionConfig,

    /// Configuration for the request-logging extension.
    pub logging: LoggingConfig,
}

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct RpcLayer {
    pub limits: LimitsLayer,
    pub health: HealthLayer,
    pub name_service: NameServiceLayer,
    pub watermark: WatermarkLayer,
    pub zklogin: ZkLoginLayer,
    pub subscription: SubscriptionLayer,
    pub logging: LoggingLayer,
}

#[derive(Clone)]
pub struct HealthConfig {
    /// How long to wait for a health check to complete before timing out.
    pub max_checkpoint_lag: Duration,
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct HealthLayer {
    pub max_checkpoint_lag_ms: Option<u64>,
}

/// Config for an indexer writing to a database used by this RPC service. It is simplified w.r.t.
/// to the actual indexer config to focus on extracting the names of pipelines enabled on that
/// indexer.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct IndexerConfig {
    pub pipeline: toml::Table,
}

pub struct Limits {
    /// Time (in milliseconds) to wait for a transaction to be executed and the results returned
    /// from GraphQL. If the transaction takes longer than this time to execute, the request will
    /// return a timeout error, but the transaction may continue executing.
    pub mutation_timeout_ms: u32,

    /// Time (in milliseconds) to wait for a read request from the GraphQL service. Requests that
    /// take longer than this time to return a result will return a timeout error.
    pub query_timeout_ms: u32,

    /// Maximum depth of a GraphQL query that can be accepted by this service.
    pub max_query_depth: u32,

    /// The maximum number of nodes (field names) the service will accept in a single query.
    pub max_query_nodes: u32,

    /// Maximum number of estimated output nodes in a GraphQL response.
    pub max_output_nodes: u32,

    /// Maximum size in bytes allowed for the `txBytes` and `signatures` parameters of an
    /// `executeTransaction` or `simulateTransaction` field, the `message` and `signature`
    /// parameters of a `verifySignature` field, or the `bytes` and `signature` parameters of a
    /// `verifyZkLoginSignature` field.
    ///
    /// This is cumulative across all matching fields in a single GraphQL request.
    pub max_tx_payload_size: u32,

    /// Maximum size in bytes of a single GraphQL request, excluding the elements covered by
    /// `max_transaction_payload_size`.
    pub max_query_payload_size: u32,

    /// By default, paginated queries will return this many elements if a page size is not
    /// provided. This may be overridden for paginated queries that are limited by the protocol.
    pub default_page_size: u32,

    /// By default, paginated queries can return at most this many elements. A request to fetch
    /// more elements will result in an error. This limit may be superseded when the field being
    /// paginated is limited by the protocol (e.g. object changes for a transaction).
    pub max_page_size: u32,

    /// Maximum number of keys that can be passed to a multi-get query. A request to fetch more
    /// keys will result in an error.
    pub max_multi_get_size: u32,

    /// Maximum number of transaction digests forwarded in a single chunked
    /// request to the underlying ledger gRPC (kv-rpc) reader. A configured value only ever
    /// lowers this; the backing service enforces the same cap, so a larger value would just
    /// be rejected.
    pub max_batch_get_transactions: u32,

    /// Maximum number of object keys forwarded in a single chunked request to
    /// the underlying ledger gRPC (kv-rpc) reader. Same clamping behavior as
    /// `max_batch_get_transactions`.
    pub max_batch_get_objects: u32,

    /// Number of HTTP/2 connections each ledger gRPC (kv-rpc) reader spreads its requests over, so
    /// concurrent calls are not capped by one connection's flow-control window.
    pub ledger_grpc_num_connections: usize,

    /// Maximum (and default) number of object changes that can be returned in a single page of
    /// `TransactionEffects.objectChanges`.
    pub page_size_override_fx_object_changes: u32,

    /// Maximum (and default) number of packages that can be returned in a single page of
    /// `Query.packages`.
    pub page_size_override_packages: u32,

    /// Maximum amount of nesting among type arguments (type arguments nest when a type argument is
    /// itself generic and has arguments).
    pub max_type_argument_depth: usize,

    /// Maximum number of type parameters a type can have.
    pub max_type_argument_width: usize,

    /// Maximum number of datatypes processed and nodes in each type tag during resolution.
    pub max_type_nodes: usize,

    /// Maximum nesting allowed in datatype fields when calculating the layout of a single type.
    pub max_move_value_depth: usize,

    /// Maximum cumulative number of layout and type-tag nodes constructed or copied.
    pub max_type_resolution_work: usize,

    /// Maximum budget in bytes to spend when outputting a structured Move value.
    pub max_move_value_bound: usize,

    /// Maximum depth of nested field access supported in display outputs.
    pub max_display_field_depth: usize,

    /// Maximum number of components in a Display v2 format string.
    pub max_display_format_nodes: usize,

    /// Maximum number of objects that can be loaded while evaluating a display.
    pub max_display_object_loads: usize,

    /// Maximum output size of a display output.
    pub max_display_output_size: usize,

    /// Maximum output size of a disassembled Move module, in bytes.
    pub max_disassembled_module_size: usize,

    /// Maximum number of "rich" queries that can be performed in a single request. Rich queries are
    /// queries that require dedicated requests to the backing store.
    pub max_rich_queries: usize,
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct LimitsLayer {
    pub mutation_timeout_ms: Option<u32>,
    pub query_timeout_ms: Option<u32>,
    pub max_query_depth: Option<u32>,
    pub max_query_nodes: Option<u32>,
    pub max_output_nodes: Option<u32>,
    pub max_tx_payload_size: Option<u32>,
    pub max_query_payload_size: Option<u32>,
    pub default_page_size: Option<u32>,
    pub max_page_size: Option<u32>,
    pub max_multi_get_size: Option<u32>,
    pub max_batch_get_transactions: Option<u32>,
    pub max_batch_get_objects: Option<u32>,
    pub ledger_grpc_num_connections: Option<usize>,
    pub page_size_override_fx_object_changes: Option<u32>,
    pub page_size_override_packages: Option<u32>,
    pub max_type_argument_depth: Option<usize>,
    pub max_type_argument_width: Option<usize>,
    pub max_type_nodes: Option<usize>,
    pub max_move_value_depth: Option<usize>,
    pub max_type_resolution_work: Option<usize>,
    pub max_move_value_bound: Option<usize>,
    pub max_display_field_depth: Option<usize>,
    pub max_display_format_nodes: Option<usize>,
    pub max_display_object_loads: Option<usize>,
    pub max_display_output_size: Option<usize>,
    pub max_disassembled_module_size: Option<usize>,
    pub max_rich_queries: Option<usize>,
}

#[derive(Clone, Default, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct NameServiceLayer {
    pub package_address: Option<SuiAddress>,
    pub registry_id: Option<ObjectID>,
    pub reverse_registry_id: Option<ObjectID>,
}

pub struct WatermarkConfig {
    /// How long to wait between updating the watermark.
    pub watermark_polling_interval: Duration,
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct WatermarkLayer {
    pub watermark_polling_interval_ms: Option<u64>,
}

pub struct ZkLoginConfig {
    pub env: ZkLoginEnv,
    pub max_epoch_upper_bound_delta: Option<u64>,
    pub v2_max_epoch_upper_bound_delta: Option<u64>,
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct ZkLoginLayer {
    pub env: Option<ZkLoginEnv>,
    pub max_epoch_upper_bound_delta: Option<Option<u64>>,
    pub v2_max_epoch_upper_bound_delta: Option<Option<u64>>,
}

#[derive(Clone)]
pub struct SubscriptionConfig {
    /// Number of checkpoints the broadcast channel can buffer before slow subscribers are
    /// dropped. Higher values give subscribers more time to catch up but use more memory,
    /// as each buffered checkpoint's data is kept alive until it leaves the buffer.
    /// Subscribers that fall behind by this many checkpoints receive a lagged error.
    pub broadcast_buffer: usize,

    /// How often (in milliseconds) the eviction task checks the `ledger_grpc` watermark
    /// and evicts indexed packages, transactions, and objects from the streamed caches.
    pub package_eviction_interval_ms: u64,

    /// Number of checkpoints fetched concurrently per chunk during upstream gap recovery.
    pub gap_recovery_chunk_size: usize,

    /// Maximum payloads a subscription resolves concurrently. Applies to every subscription type;
    /// a higher value resolves more payloads at once, at the cost of more in-flight work per
    /// subscriber.
    ///
    /// It also bounds a subscription backfill's scan page: a page is kept at or below this, so a
    /// batch's matches resolve within the concurrency budget and coalesce their content reads into
    /// one `KvLoader` round trip.
    pub max_concurrent_resolutions: usize,

    /// Per-subscriber delivery budget, in output nodes per second. After each payload we compute its
    /// cost in output-node-equivalents (its actual output nodes, plus a surcharge for query depth)
    /// and pause `cost / budget` seconds before the next payload, so a heavier payload streams slower
    /// while the per-second total stays within budget. The up-front `max_output_nodes` estimate
    /// already rejects a query whose worst case is too large, so this bounds the sustained rate, not
    /// the peak.
    pub per_subscriber_max_output_nodes_per_second: u32,

    /// Maximum number of checkpoints ahead of the current tip a subscription may start from. There
    /// is nothing to backfill ahead of the tip, so a request beyond it just waits for the chain to
    /// reach that checkpoint; a far-future request would hold a connection open indefinitely, so it
    /// is rejected instead. Raising this admits starts further past the tip, at the cost of
    /// connections parked waiting longer.
    ///
    /// `afterCheckpoint` and the `after` cursor's checkpoint are checked when the subscription
    /// starts.
    pub max_start_checkpoints_ahead_of_tip: u64,

    /// For a subscription that opted into progress (the `progress` argument), the number of
    /// consecutive live checkpoints with no match after which it delivers a live progress edge (a
    /// cursor with a `null` node), letting a client on a sparse filter resume from near the tip
    /// instead of from its last match. Lower values advance the resume point sooner at the cost of
    /// more payloads on sparse filters. 0 disables live progress edges; backfill still delivers one
    /// per scan page that ends past its last match.
    pub unmatched_checkpoints_before_progress: u64,

    /// Maximum number of concurrent subscriptions the server admits at once. A subscription opened
    /// while this many are already active is rejected so it can retry later.
    pub max_subscribers: usize,
}

impl Default for SubscriptionConfig {
    fn default() -> Self {
        Self {
            broadcast_buffer: 256,
            package_eviction_interval_ms: 300_000,
            gap_recovery_chunk_size: 50,
            max_concurrent_resolutions: 100,
            per_subscriber_max_output_nodes_per_second: 1_000_000,
            // About a minute at the average checkpoint rate.
            max_start_checkpoints_ahead_of_tip: 300,
            // About a minute on mainnet.
            unmatched_checkpoints_before_progress: 240,
            max_subscribers: 512,
        }
    }
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct SubscriptionLayer {
    pub broadcast_buffer: Option<usize>,
    pub package_eviction_interval_ms: Option<u64>,
    pub gap_recovery_chunk_size: Option<usize>,
    pub max_concurrent_resolutions: Option<usize>,
    pub per_subscriber_max_output_nodes_per_second: Option<u32>,
    pub max_start_checkpoints_ahead_of_tip: Option<u64>,
    pub unmatched_checkpoints_before_progress: Option<u64>,
    pub max_subscribers: Option<usize>,
}

impl SubscriptionLayer {
    pub(crate) fn finish(self, base: SubscriptionConfig) -> SubscriptionConfig {
        SubscriptionConfig {
            broadcast_buffer: self.broadcast_buffer.unwrap_or(base.broadcast_buffer),
            package_eviction_interval_ms: self
                .package_eviction_interval_ms
                .unwrap_or(base.package_eviction_interval_ms),
            gap_recovery_chunk_size: self
                .gap_recovery_chunk_size
                .unwrap_or(base.gap_recovery_chunk_size),
            max_concurrent_resolutions: self
                .max_concurrent_resolutions
                .unwrap_or(base.max_concurrent_resolutions),
            per_subscriber_max_output_nodes_per_second: self
                .per_subscriber_max_output_nodes_per_second
                .unwrap_or(base.per_subscriber_max_output_nodes_per_second),
            max_start_checkpoints_ahead_of_tip: self
                .max_start_checkpoints_ahead_of_tip
                .unwrap_or(base.max_start_checkpoints_ahead_of_tip),
            unmatched_checkpoints_before_progress: self
                .unmatched_checkpoints_before_progress
                .unwrap_or(base.unmatched_checkpoints_before_progress),
            max_subscribers: self.max_subscribers.unwrap_or(base.max_subscribers),
        }
    }
}

#[derive(Clone, Default, Debug)]
pub struct LoggingConfig {
    /// Per-SDK list of versions emitted verbatim as the `client_sdk_version` Prometheus label.
    /// Versions outside this list map to `"other"`. Add an entry only when explicitly tracking
    /// adoption or retention of a specific SDK version.
    pub sdk_version_allowlist: BTreeMap<String, BTreeSet<String>>,

    /// Where request logs read the client's IP address from: the connection's peer address
    /// (`"socket-addr"`), or the `x-forwarded-for` entry the given number of hops from the right
    /// (`{ x-forwarded-for = N }`). A request whose `x-forwarded-for` header cannot supply that
    /// entry is logged without a client IP. With `x-forwarded-for`, request logs also include the
    /// raw header as `forwarded_for`; `{ x-forwarded-for = 0 }` logs no client IP and helps find
    /// the number of hops from those lines.
    pub client_id_source: ClientIdSource,
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct LoggingLayer {
    pub sdk_version_allowlist: Option<BTreeMap<String, BTreeSet<String>>>,
    pub client_id_source: Option<ClientIdSource>,
}

impl LoggingLayer {
    pub(crate) fn finish(self, base: LoggingConfig) -> LoggingConfig {
        LoggingConfig {
            sdk_version_allowlist: self
                .sdk_version_allowlist
                .unwrap_or(base.sdk_version_allowlist),
            client_id_source: self.client_id_source.unwrap_or(base.client_id_source),
        }
    }
}

impl From<LoggingConfig> for LoggingLayer {
    fn from(value: LoggingConfig) -> Self {
        Self {
            sdk_version_allowlist: Some(value.sdk_version_allowlist),
            client_id_source: Some(value.client_id_source),
        }
    }
}

impl RpcLayer {
    pub fn example() -> Self {
        Self {
            limits: Limits::default().into(),
            health: HealthConfig::default().into(),
            name_service: NameServiceConfig::default().into(),
            watermark: WatermarkConfig::default().into(),
            zklogin: ZkLoginConfig::default().into(),
            subscription: SubscriptionConfig::default().into(),
            logging: LoggingConfig::default().into(),
        }
    }

    pub fn finish(self) -> RpcConfig {
        RpcConfig {
            limits: self.limits.finish(Limits::default()),
            health: self.health.finish(HealthConfig::default()),
            name_service: self.name_service.finish(NameServiceConfig::default()),
            watermark: self.watermark.finish(WatermarkConfig::default()),
            zklogin: self.zklogin.finish(ZkLoginConfig::default()),
            subscription: self.subscription.finish(SubscriptionConfig::default()),
            logging: self.logging.finish(LoggingConfig::default()),
        }
    }
}

impl HealthLayer {
    pub(crate) fn finish(self, base: HealthConfig) -> HealthConfig {
        HealthConfig {
            max_checkpoint_lag: self
                .max_checkpoint_lag_ms
                .map(Duration::from_millis)
                .unwrap_or(base.max_checkpoint_lag),
        }
    }
}

impl IndexerConfig {
    /// Pipelines detected as enabled in this indexer configuration.
    pub fn pipelines(&self) -> impl Iterator<Item = &str> {
        self.pipeline.iter().map(|(k, _)| k.as_str())
    }
}

impl Limits {
    pub(crate) fn timeouts(&self) -> TimeoutConfig {
        TimeoutConfig {
            query: Duration::from_millis(self.query_timeout_ms as u64),
            mutation: Duration::from_millis(self.mutation_timeout_ms as u64),
        }
    }

    pub(crate) fn query_limits(&self) -> QueryLimitsConfig {
        QueryLimitsConfig {
            max_output_nodes: self.max_output_nodes,
            max_query_nodes: self.max_query_nodes,
            max_query_depth: self.max_query_depth,
            max_query_payload_size: self.max_query_payload_size,
            max_tx_payload_size: self.max_tx_payload_size,
            tx_payload_args: BTreeSet::from([
                ("Mutation", "executeTransaction", "transactionDataBcs"),
                ("Mutation", "executeTransaction", "signatures"),
                ("Query", "simulateTransaction", "transaction"),
                ("Query", "verifySignature", "message"),
                ("Query", "verifySignature", "signature"),
                ("Query", "verifyZkLoginSignature", "bytes"),
                ("Query", "verifyZkLoginSignature", "signature"),
            ]),
        }
    }

    pub(crate) fn pagination(&self) -> PaginationConfig {
        PaginationConfig::new(
            self.max_multi_get_size,
            PageLimits {
                default: self.default_page_size,
                max: self.max_page_size,
            },
            BTreeMap::from([
                (
                    ("TransactionEffects", "objectChanges"),
                    PageLimits {
                        default: self.page_size_override_fx_object_changes,
                        max: self.page_size_override_fx_object_changes,
                    },
                ),
                (
                    ("Query", "packages"),
                    PageLimits {
                        default: self.page_size_override_packages,
                        max: self.page_size_override_packages,
                    },
                ),
            ]),
        )
    }

    pub(crate) fn package_resolver(&self) -> sui_package_resolver::Limits {
        sui_package_resolver::Limits {
            max_type_argument_depth: self.max_type_argument_depth,
            max_type_argument_width: self.max_type_argument_width,
            max_type_nodes: self.max_type_nodes,
            max_move_value_depth: self.max_move_value_depth,
            max_type_resolution_work: self.max_type_resolution_work,
        }
    }

    pub(crate) fn display(&self) -> sui_display::v2::Limits {
        sui_display::v2::Limits {
            max_depth: self.max_display_field_depth,
            max_nodes: self.max_display_format_nodes,
            max_loads: self.max_display_object_loads,
        }
    }
}

impl LimitsLayer {
    pub(crate) fn finish(self, base: Limits) -> Limits {
        Limits {
            mutation_timeout_ms: self.mutation_timeout_ms.unwrap_or(base.mutation_timeout_ms),
            query_timeout_ms: self.query_timeout_ms.unwrap_or(base.query_timeout_ms),
            max_query_depth: self.max_query_depth.unwrap_or(base.max_query_depth),
            max_query_nodes: self.max_query_nodes.unwrap_or(base.max_query_nodes),
            max_output_nodes: self.max_output_nodes.unwrap_or(base.max_output_nodes),
            max_tx_payload_size: self.max_tx_payload_size.unwrap_or(base.max_tx_payload_size),
            max_query_payload_size: self
                .max_query_payload_size
                .unwrap_or(base.max_query_payload_size),
            default_page_size: self.default_page_size.unwrap_or(base.default_page_size),
            max_page_size: self.max_page_size.unwrap_or(base.max_page_size),
            max_multi_get_size: self.max_multi_get_size.unwrap_or(base.max_multi_get_size),
            max_batch_get_transactions: self
                .max_batch_get_transactions
                .unwrap_or(base.max_batch_get_transactions),
            max_batch_get_objects: self
                .max_batch_get_objects
                .unwrap_or(base.max_batch_get_objects),
            ledger_grpc_num_connections: self
                .ledger_grpc_num_connections
                .unwrap_or(base.ledger_grpc_num_connections),
            page_size_override_fx_object_changes: self
                .page_size_override_fx_object_changes
                .unwrap_or(base.page_size_override_fx_object_changes),
            page_size_override_packages: self
                .page_size_override_packages
                .unwrap_or(base.page_size_override_packages),
            max_type_argument_depth: self
                .max_type_argument_depth
                .unwrap_or(base.max_type_argument_depth),
            max_type_argument_width: self
                .max_type_argument_width
                .unwrap_or(base.max_type_argument_width),
            max_type_nodes: self.max_type_nodes.unwrap_or(base.max_type_nodes),
            max_move_value_depth: self
                .max_move_value_depth
                .unwrap_or(base.max_move_value_depth),
            max_type_resolution_work: self
                .max_type_resolution_work
                .unwrap_or(base.max_type_resolution_work),
            max_move_value_bound: self
                .max_move_value_bound
                .unwrap_or(base.max_move_value_bound),
            max_display_field_depth: self
                .max_display_field_depth
                .unwrap_or(base.max_display_field_depth),
            max_display_format_nodes: self
                .max_display_format_nodes
                .unwrap_or(base.max_display_format_nodes),
            max_display_object_loads: self
                .max_display_object_loads
                .unwrap_or(base.max_display_object_loads),
            max_display_output_size: self
                .max_display_output_size
                .unwrap_or(base.max_display_output_size),
            max_disassembled_module_size: self
                .max_disassembled_module_size
                .unwrap_or(base.max_disassembled_module_size),
            max_rich_queries: self.max_rich_queries.unwrap_or(base.max_rich_queries),
        }
    }
}

impl NameServiceLayer {
    pub(crate) fn finish(self, base: NameServiceConfig) -> NameServiceConfig {
        NameServiceConfig {
            package_address: self.package_address.unwrap_or(base.package_address),
            registry_id: self.registry_id.unwrap_or(base.registry_id),
            reverse_registry_id: self.reverse_registry_id.unwrap_or(base.reverse_registry_id),
        }
    }
}

impl WatermarkLayer {
    pub(crate) fn finish(self, base: WatermarkConfig) -> WatermarkConfig {
        WatermarkConfig {
            watermark_polling_interval: self
                .watermark_polling_interval_ms
                .map(Duration::from_millis)
                .unwrap_or(base.watermark_polling_interval),
        }
    }
}

impl ZkLoginLayer {
    pub(crate) fn finish(self, base: ZkLoginConfig) -> ZkLoginConfig {
        ZkLoginConfig {
            env: self.env.unwrap_or(base.env),
            max_epoch_upper_bound_delta: self
                .max_epoch_upper_bound_delta
                .unwrap_or(base.max_epoch_upper_bound_delta),
            v2_max_epoch_upper_bound_delta: self
                .v2_max_epoch_upper_bound_delta
                .unwrap_or(base.v2_max_epoch_upper_bound_delta),
        }
    }
}

impl From<HealthConfig> for HealthLayer {
    fn from(value: HealthConfig) -> Self {
        Self {
            max_checkpoint_lag_ms: Some(value.max_checkpoint_lag.as_millis() as u64),
        }
    }
}

impl From<Limits> for LimitsLayer {
    fn from(value: Limits) -> Self {
        Self {
            mutation_timeout_ms: Some(value.mutation_timeout_ms),
            query_timeout_ms: Some(value.query_timeout_ms),
            max_query_depth: Some(value.max_query_depth),
            max_query_nodes: Some(value.max_query_nodes),
            max_output_nodes: Some(value.max_output_nodes),
            max_tx_payload_size: Some(value.max_tx_payload_size),
            max_query_payload_size: Some(value.max_query_payload_size),
            default_page_size: Some(value.default_page_size),
            max_page_size: Some(value.max_page_size),
            max_multi_get_size: Some(value.max_multi_get_size),
            max_batch_get_transactions: Some(value.max_batch_get_transactions),
            max_batch_get_objects: Some(value.max_batch_get_objects),
            ledger_grpc_num_connections: Some(value.ledger_grpc_num_connections),
            page_size_override_fx_object_changes: Some(value.page_size_override_fx_object_changes),
            page_size_override_packages: Some(value.page_size_override_packages),
            max_type_argument_depth: Some(value.max_type_argument_depth),
            max_type_argument_width: Some(value.max_type_argument_width),
            max_type_nodes: Some(value.max_type_nodes),
            max_move_value_depth: Some(value.max_move_value_depth),
            max_type_resolution_work: Some(value.max_type_resolution_work),
            max_move_value_bound: Some(value.max_move_value_bound),
            max_display_field_depth: Some(value.max_display_field_depth),
            max_display_format_nodes: Some(value.max_display_format_nodes),
            max_display_object_loads: Some(value.max_display_object_loads),
            max_display_output_size: Some(value.max_display_output_size),
            max_disassembled_module_size: Some(value.max_disassembled_module_size),
            max_rich_queries: Some(value.max_rich_queries),
        }
    }
}

impl From<NameServiceConfig> for NameServiceLayer {
    fn from(config: NameServiceConfig) -> Self {
        Self {
            package_address: Some(config.package_address),
            registry_id: Some(config.registry_id),
            reverse_registry_id: Some(config.reverse_registry_id),
        }
    }
}

impl From<WatermarkConfig> for WatermarkLayer {
    fn from(value: WatermarkConfig) -> Self {
        Self {
            watermark_polling_interval_ms: Some(value.watermark_polling_interval.as_millis() as u64),
        }
    }
}

impl From<ZkLoginConfig> for ZkLoginLayer {
    fn from(value: ZkLoginConfig) -> Self {
        Self {
            env: Some(value.env),
            max_epoch_upper_bound_delta: Some(value.max_epoch_upper_bound_delta),
            v2_max_epoch_upper_bound_delta: Some(value.v2_max_epoch_upper_bound_delta),
        }
    }
}

impl From<SubscriptionConfig> for SubscriptionLayer {
    fn from(value: SubscriptionConfig) -> Self {
        Self {
            broadcast_buffer: Some(value.broadcast_buffer),
            package_eviction_interval_ms: Some(value.package_eviction_interval_ms),
            gap_recovery_chunk_size: Some(value.gap_recovery_chunk_size),
            max_concurrent_resolutions: Some(value.max_concurrent_resolutions),
            per_subscriber_max_output_nodes_per_second: Some(
                value.per_subscriber_max_output_nodes_per_second,
            ),
            max_start_checkpoints_ahead_of_tip: Some(value.max_start_checkpoints_ahead_of_tip),
            unmatched_checkpoints_before_progress: Some(
                value.unmatched_checkpoints_before_progress,
            ),
            max_subscribers: Some(value.max_subscribers),
        }
    }
}

impl Default for HealthConfig {
    fn default() -> Self {
        Self {
            max_checkpoint_lag: Duration::from_secs(300),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        let max_tx_size_bytes = max_across_protocol(ProtocolConfig::max_tx_size_bytes_as_option)
            .unwrap_or(u32::MAX as u64) as u32;

        let max_type_argument_depth =
            max_across_protocol(ProtocolConfig::max_type_argument_depth_as_option)
                .unwrap_or(u32::MAX) as usize;

        let max_type_argument_width =
            max_across_protocol(ProtocolConfig::max_generic_instantiation_length_as_option)
                .unwrap_or(u32::MAX as u64) as usize;

        let max_type_nodes = max_across_protocol(ProtocolConfig::max_type_nodes_as_option)
            .unwrap_or(u32::MAX as u64) as usize;

        let max_move_value_depth =
            max_across_protocol(ProtocolConfig::max_move_value_depth_as_option)
                .unwrap_or(u32::MAX as u64) as usize;

        let display_limits = sui_display::v2::Limits::default();

        Self {
            // This default was picked as the sum of pre- and post- quorum timeouts from
            // [sui_core::authority_aggregator::TimeoutConfig], with a 10% buffer.
            //
            // <https://github.com/MystenLabs/sui/blob/eaf05fe5d293c06e3a2dfc22c87ba2aef419d8ea/crates/sui-core/src/authority_aggregator.rs#L84-L85>
            mutation_timeout_ms: 74_000,
            query_timeout_ms: 40_000,
            max_query_depth: 20,
            max_query_nodes: 300,
            max_output_nodes: 1_000_000,
            // Add a 30% buffer to the protocol limit, rounded up to account Base64 overhead.
            max_tx_payload_size: (max_tx_size_bytes * 4).div_ceil(3),
            max_query_payload_size: 5_000,
            default_page_size: 20,
            max_page_size: 50,
            max_multi_get_size: 200,
            max_batch_get_transactions: MAX_BATCH_GET_TRANSACTIONS as u32,
            max_batch_get_objects: MAX_BATCH_GET_OBJECTS as u32,
            ledger_grpc_num_connections: 4,
            // A much larger page size than the default, to make it unlikely that users need to
            // fetch a second page.
            page_size_override_fx_object_changes: 1024,
            page_size_override_packages: 200,
            max_type_argument_depth,
            max_type_argument_width,
            max_type_nodes,
            max_move_value_depth,
            max_type_resolution_work: sui_package_resolver::DEFAULT_MAX_TYPE_RESOLUTION_WORK,
            max_move_value_bound: 1024 * 1024,
            max_display_field_depth: display_limits.max_depth,
            max_display_format_nodes: display_limits.max_nodes,
            max_display_object_loads: display_limits.max_loads,
            max_display_output_size: 1024 * 1024,
            max_disassembled_module_size: 1024 * 1024,
            max_rich_queries: 21,
        }
    }
}

impl Default for WatermarkConfig {
    fn default() -> Self {
        Self {
            watermark_polling_interval: Duration::from_millis(500),
        }
    }
}

impl Default for ZkLoginConfig {
    fn default() -> Self {
        Self {
            env: ZkLoginEnv::Prod,
            max_epoch_upper_bound_delta: max_across_protocol(
                ProtocolConfig::zklogin_max_epoch_upper_bound_delta,
            ),
            v2_max_epoch_upper_bound_delta: max_across_protocol(
                ProtocolConfig::zklogin_v2_max_epoch_upper_bound_delta,
            ),
        }
    }
}
