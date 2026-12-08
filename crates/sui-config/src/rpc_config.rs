// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::time::Duration;

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct RpcConfig {
    /// Enable indexing of transactions and objects
    ///
    /// This enables indexing of transactions and objects which allows for a slightly richer rpc
    /// api. There are some APIs which will be disabled/enabled based on this config while others
    /// (eg GetTransaction) will still be enabled regardless of this config but may return slight
    /// less data (eg GetTransaction won't return the checkpoint that includes the requested
    /// transaction).
    ///
    /// Defaults to `false`, with indexing and APIs which require indexes being disabled
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_indexing: Option<bool>,

    /// Address to listen on for plaintext gRPC.
    ///
    /// When this is unset, a fullnode serves plaintext on the deprecated
    /// top-level `json-rpc-address`, or on `0.0.0.0:9000` when that is unset
    /// too. A validator with `enable-validator-rpc` serves no plaintext.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_address: Option<SocketAddr>,

    /// Configure the address to listen on for https
    ///
    /// Defaults to `0.0.0.0:9443` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub https_address: Option<SocketAddr>,

    /// TLS configuration to use for https.
    ///
    /// If not provided then the node will not create an https service.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<RpcTlsConfig>,

    /// Maxumum budget for rendering a Move value into JSON.
    ///
    /// This sets the numbers of bytes that we are willing to spend on rendering field names and
    /// values when rendering a Move value into a JSON value.
    ///
    /// Defaults to `1MiB` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_json_move_value_size: Option<usize>,

    /// Aggregate budget for Move-value JSON rendering across a single response.
    ///
    /// Endpoints that render many Move values in one response share this budget
    /// across all per-item renders, so the response cannot multiply one request
    /// into hundreds of MiB of materialized `prost_types::Value`. The budget
    /// covers one checkpoint in `GetCheckpoint`, `ListCheckpoints`, and
    /// `SubscribeCheckpoints`, one checkpoint across the parts one request
    /// sends in the `sui.rpc.v2beta` checkpoint parts RPCs (a request that
    /// resumes partway through a checkpoint starts with a full budget), and one
    /// transaction frame in `SubscribeTransactions`. Values rendered after the
    /// budget runs out have no `json`.
    ///
    /// `GetTransaction`, `ListTransactions`, `ListEvents`, and `SubscribeEvents`
    /// instead render each value with its own `max_json_move_value_size` budget
    /// and no aggregate cap, so one transaction's event JSON can differ between
    /// `SubscribeTransactions` and `GetTransaction`.
    ///
    /// Defaults to `16 MiB` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_json_move_value_response_size: Option<usize>,

    /// Largest single response message, in bytes, that `GetCheckpoint`,
    /// `ListCheckpoints`, and `SubscribeCheckpoints` send. A checkpoint whose
    /// rendered message exceeds it is refused with `RESOURCE_EXHAUSTED` and
    /// reason `RESPONSE_TOO_LARGE`; clients read such a checkpoint in parts
    /// with the `sui.rpc.v2beta` checkpoint parts RPCs.
    ///
    /// Defaults to `128 MiB` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_checkpoint_message_size: Option<usize>,

    /// Target size, in bytes, of one `CheckpointPart` sent by the
    /// `sui.rpc.v2beta` checkpoint parts RPCs. Parts fill up to about this
    /// size; a part that carries one large transaction or object can exceed
    /// it.
    ///
    /// Defaults to `4 MiB` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_part_target_size: Option<usize>,

    /// Bytes that one `GetCheckpointParts` or `ListCheckpointParts` request
    /// of the `sui.rpc.v2beta` checkpoint parts RPCs reads from the store
    /// (checkpoint contents, transactions, effects, events and objects, by
    /// their BCS size) before it ends. A request ends successfully after the
    /// part that reaches the budget, and the client continues with that
    /// part's resume token. Every request sends at least one part.
    ///
    /// Defaults to `128 MiB` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_parts_read_budget: Option<usize>,

    /// Configuration for RPC index initialization and bulk loading
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_initialization: Option<RpcIndexInitConfig>,

    /// Tunables for the ledger-history list APIs (`list_transactions`,
    /// `list_events`, `list_checkpoints`). These scan the historical inverted
    /// indexes, unlike the live object-set listings (`list_owned_objects`,
    /// `list_dynamic_fields`), so they carry their own time and scan-cost bounds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_history: Option<LedgerHistoryConfig>,

    /// Number of consecutive checkpoints a filtered subscription may go without
    /// producing an item before the server emits a progress-only frame,
    /// so sparse subscribers always learn their resume point. Defaults to 25
    /// (~5 seconds at mainnet checkpoint cadence).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_watermark_interval: Option<u32>,

    /// Maximum number of concurrent RPC subscriptions. Defaults to 1024.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_max_subscribers: Option<usize>,

    /// Number of parallel shard tasks that evaluate subscription filters and
    /// deliver updates. Each subscriber lives on one shard; per-checkpoint
    /// filter evaluation parallelizes across shards. Defaults to
    /// `worker-threads`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subscription_shards: Option<u32>,

    /// Number of worker threads of the Tokio runtime that serves RPC, separate
    /// from the runtime that runs the rest of the node, so that RPC load cannot
    /// take every core from execution and consensus. Blocking work that RPC
    /// handlers offload with `spawn_blocking` runs on that runtime's blocking
    /// pool, which this does not bound.
    ///
    /// Defaults to half of the available parallelism (which follows the
    /// container CPU quota on Linux), at least 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_threads: Option<usize>,

    /// Configuration for rendering Objects based on the Display standard
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display: Option<DisplayConfig>,

    /// Maximum age of an RPC connection, in seconds. When a connection
    /// reaches this age the server sends GOAWAY and stops accepting new
    /// streams on it; in-flight requests are allowed to complete within
    /// `max-connection-age-grace-secs`. Bounding connection lifetime is the
    /// server-side backstop that reclaims streams wedged behind HTTP/2
    /// flow-control windows that a stalled peer never reopens.
    ///
    /// Defaults to 4 hours. Set to `0` to disable (connections then live
    /// forever).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connection_age_secs: Option<u64>,

    /// Grace period, in seconds, that in-flight requests are given to
    /// complete after a connection begins shutting down (its
    /// `max-connection-age-secs` expired, or the node is stopping). When
    /// the grace period expires the connection is closed even if streams
    /// are still open. Set to `0` to close immediately at shutdown.
    ///
    /// Defaults to 10 minutes. Has no effect while
    /// `max-connection-age-secs` is disabled and the node is running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connection_age_grace_secs: Option<u64>,

    /// Server-side timeout for gRPC requests, in milliseconds. Requests
    /// that carry a `grpc-timeout` header are bounded by the smaller of the
    /// two values. The timeout covers a unary request's full execution and
    /// a streaming request's time to first response; it does not bound the
    /// lifetime of an established stream.
    ///
    /// Defaults to 60 seconds. Set to `0` to disable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grpc_timeout_ms: Option<u64>,

    /// Serve gRPC from a validator, without rpc indexes: plaintext on
    /// `http-address` when it is set, and TLS on `https-address` when `tls` is
    /// set. At least one of the two is required. When clients connect over
    /// networks the operator does not control, set `tls` and either leave
    /// `http-address` unset or bind it to `127.0.0.1`.
    ///
    /// A request names the least settled data it accepts in the
    /// `x-sui-finality-level` header. Served today:
    ///
    /// - `certified` (the default): `GetServiceInfo`, and `GetCheckpoint` and
    ///   `GetCheckpointParts` for checkpoints above the object pruning
    ///   watermark.
    /// - `executed`: also the subscription APIs, which stream each checkpoint
    ///   once this validator has executed it, usually before certification,
    ///   and reads of live state (`GetObject`, `BatchGetObjects`, `GetEpoch`,
    ///   `GetProtocolConfig`, `GetPackage`, `GetDatatype`, `GetFunction`,
    ///   `LookupName`, `ReverseLookupName`, `VerifySignature`).
    ///
    /// A method requested at a level it is not served at is refused with
    /// `UNIMPLEMENTED` / `NOT_SERVED_HERE` (`uncertified_live_state`), and
    /// every other `sui.rpc` method with `UNIMPLEMENTED` / `NOT_SERVED_HERE`
    /// (`no_rpc_indexes`). `TransactionExecutionService` is not mounted, so
    /// its methods get a bare `UNIMPLEMENTED`.
    ///
    /// The full design adds `ordered` streams of transactions as soon as
    /// consensus assigns them a checkpoint, before execution; `executed`
    /// transaction streams that emit each transaction as it runs; and
    /// certified streams from validators.
    ///
    /// Valid only on validators. Defaults to `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_validator_rpc: Option<bool>,
}

const DEFAULT_MAX_CONNECTION_AGE: Duration = Duration::from_secs(4 * 60 * 60);
const DEFAULT_MAX_CONNECTION_AGE_GRACE: Duration = Duration::from_secs(10 * 60);
const DEFAULT_GRPC_TIMEOUT: Duration = Duration::from_secs(60);

impl RpcConfig {
    pub fn enable_indexing(&self) -> bool {
        self.enable_indexing.unwrap_or(false)
    }

    pub fn https_address(&self) -> SocketAddr {
        self.https_address
            .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 9443)))
    }

    pub fn tls_config(&self) -> Option<&RpcTlsConfig> {
        self.tls.as_ref()
    }

    pub fn max_json_move_value_size(&self) -> usize {
        self.max_json_move_value_size.unwrap_or(1024 * 1024)
    }

    pub fn max_json_move_value_response_size(&self) -> usize {
        self.max_json_move_value_response_size
            .unwrap_or(16 * 1024 * 1024)
    }

    pub fn max_checkpoint_message_size(&self) -> usize {
        self.max_checkpoint_message_size
            .unwrap_or(128 * 1024 * 1024)
    }

    pub fn checkpoint_part_target_size(&self) -> usize {
        self.checkpoint_part_target_size.unwrap_or(4 * 1024 * 1024)
    }

    pub fn checkpoint_parts_read_budget(&self) -> usize {
        self.checkpoint_parts_read_budget
            .unwrap_or(128 * 1024 * 1024)
    }

    pub fn index_initialization_config(&self) -> Option<&RpcIndexInitConfig> {
        self.index_initialization.as_ref()
    }

    pub fn ledger_history(&self) -> &LedgerHistoryConfig {
        const DEFAULT_LEDGER_HISTORY_CONFIG: LedgerHistoryConfig = LedgerHistoryConfig {
            list_transactions: None,
            list_events: None,
            list_checkpoints: None,
            list_checkpoint_parts: None,
            list_object_versions: None,
            bitmap_bucket_scan_budget: None,
            chunk_bucket_scan_budget: None,
            max_bitmap_filter_literals: None,
        };

        self.ledger_history
            .as_ref()
            .unwrap_or(&DEFAULT_LEDGER_HISTORY_CONFIG)
    }

    /// Maximum age of an RPC connection; `None` means unlimited.
    pub fn max_connection_age(&self) -> Option<Duration> {
        match self.max_connection_age_secs {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None => Some(DEFAULT_MAX_CONNECTION_AGE),
        }
    }

    /// Grace period for in-flight requests once a connection begins
    /// shutting down; `Duration::ZERO` closes immediately.
    pub fn max_connection_age_grace(&self) -> Duration {
        self.max_connection_age_grace_secs
            .map(Duration::from_secs)
            .unwrap_or(DEFAULT_MAX_CONNECTION_AGE_GRACE)
    }

    /// Server-side default deadline for gRPC requests; `None` means no
    /// server-imposed deadline (client `grpc-timeout` headers still apply).
    pub fn grpc_timeout(&self) -> Option<Duration> {
        match self.grpc_timeout_ms {
            Some(0) => None,
            Some(ms) => Some(Duration::from_millis(ms)),
            None => Some(DEFAULT_GRPC_TIMEOUT),
        }
    }

    /// Validate cross-field invariants. Call once at startup to fail fast on a
    /// misconfiguration rather than surfacing it per-request.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.enable_validator_rpc() {
            anyhow::ensure!(
                self.http_address.is_some() || self.tls.is_some(),
                "rpc.enable-validator-rpc needs rpc.http-address, rpc.tls, or both"
            );
        }
        anyhow::ensure!(
            self.max_checkpoint_message_size() > 0,
            "rpc.max-checkpoint-message-size must be greater than zero",
        );
        anyhow::ensure!(
            self.checkpoint_part_target_size() > 0,
            "rpc.checkpoint-part-target-size must be greater than zero",
        );
        anyhow::ensure!(
            self.checkpoint_parts_read_budget() > 0,
            "rpc.checkpoint-parts-read-budget must be greater than zero",
        );
        self.ledger_history().validate()
    }

    pub fn enable_validator_rpc(&self) -> bool {
        self.enable_validator_rpc.unwrap_or(false)
    }

    pub fn worker_threads(&self) -> usize {
        self.worker_threads
            .unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(1, |parallelism| parallelism.get() / 2)
            })
            .max(1)
    }

    pub fn subscription_shards(&self) -> u32 {
        self.subscription_shards
            .unwrap_or_else(|| u32::try_from(self.worker_threads()).unwrap_or(u32::MAX))
    }

    pub fn display(&self) -> &DisplayConfig {
        const DEFAULT_DISPLAY_CONFIG: DisplayConfig = DisplayConfig {
            max_field_depth: None,
            max_format_nodes: None,
            max_object_loads: None,
            max_move_value_depth: None,
            max_output_size: None,
        };

        self.display.as_ref().unwrap_or(&DEFAULT_DISPLAY_CONFIG)
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct RpcTlsConfig {
    /// File path to a PEM formatted TLS certificate chain
    cert: String,
    /// File path to a PEM formatted TLS private key
    key: String,
}

impl RpcTlsConfig {
    pub fn cert(&self) -> &str {
        &self.cert
    }

    pub fn key(&self) -> &str {
        &self.key
    }
}

/// Configuration for RPC index initialization and bulk loading
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct RpcIndexInitConfig {
    /// Override for RocksDB's set_db_write_buffer_size during bulk indexing.
    /// This is the total memory budget for all column families' memtables.
    ///
    /// Defaults to 90% of system RAM if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db_write_buffer_size: Option<usize>,

    /// Override for each column family's write buffer size during bulk indexing.
    ///
    /// Defaults to 25% of system RAM divided by max_write_buffer_number if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cf_write_buffer_size: Option<usize>,

    /// Override for the maximum number of write buffers per column family during bulk indexing.
    /// This value is capped at 32 as an upper bound.
    ///
    /// Defaults to a dynamic value based on system RAM if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cf_max_write_buffer_number: Option<i32>,

    /// Override for the number of background jobs during bulk indexing.
    ///
    /// Defaults to the number of CPU cores if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_background_jobs: Option<i32>,

    /// Override for the batch size limit during bulk indexing.
    /// This controls how much data is accumulated in memory before flushing to disk.
    ///
    /// Defaults to half the write buffer size or 128MB, whichever is smaller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub batch_size_limit: Option<usize>,
}

#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct DisplayConfig {
    /// Maximum number of times the parser can recurse into nested structures. Depth does not
    /// account for all nodes, only nodes that can be contained within themselves.
    ///
    /// Defaults to `32` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_field_depth: Option<usize>,

    /// Maximum number of AST nodes that can be allocated during parsing. This counts all values
    /// that are instances of AST types (but not, for example, `Vec<T>`).
    ///
    /// Defaults to `32768` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_format_nodes: Option<usize>,

    /// Maximum number of objects that can be loaded during formatting.
    ///
    /// Defaults to `8` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_object_loads: Option<usize>,

    /// Maximum depth to use when converting a rendered Display value to JSON.
    ///
    /// Defaults to `32` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_move_value_depth: Option<usize>,

    /// Maxumum budget for rendering an object based on its Display template.
    ///
    /// This sets the numbers of bytes that we are willing to spend on rendering field names and
    /// values when rendering an object based on its Display template.
    ///
    /// Defaults to `1MiB` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_size: Option<usize>,
}

impl DisplayConfig {
    pub fn max_field_depth(&self) -> usize {
        self.max_field_depth.unwrap_or(32)
    }

    pub fn max_format_nodes(&self) -> usize {
        self.max_format_nodes.unwrap_or(32768)
    }

    pub fn max_object_loads(&self) -> usize {
        self.max_object_loads.unwrap_or(8)
    }

    pub fn max_move_value_depth(&self) -> usize {
        self.max_move_value_depth.unwrap_or(32)
    }

    pub fn max_output_size(&self) -> usize {
        self.max_output_size.unwrap_or(1024 * 1024)
    }
}

#[cfg(test)]
mod connection_lifecycle_tests {
    use super::*;

    /// These defaults are availability-relevant: connection age plus grace
    /// is the server-side backstop that reclaims streams wedged behind
    /// HTTP/2 flow-control windows, and the gRPC deadline bounds requests
    /// from clients that set none. Pin them so they cannot silently regress
    /// to disabled.
    #[test]
    fn connection_lifecycle_defaults_are_enabled() {
        let config = RpcConfig::default();
        assert_eq!(
            config.max_connection_age(),
            Some(Duration::from_secs(4 * 60 * 60))
        );
        assert_eq!(
            config.max_connection_age_grace(),
            Duration::from_secs(10 * 60)
        );
        assert_eq!(config.grpc_timeout(), Some(Duration::from_secs(60)));
    }

    #[test]
    fn zero_disables_age_and_timeout() {
        let config = RpcConfig {
            max_connection_age_secs: Some(0),
            max_connection_age_grace_secs: Some(0),
            grpc_timeout_ms: Some(0),
            ..Default::default()
        };
        assert_eq!(config.max_connection_age(), None);
        // A zero grace is a valid setting: close immediately at shutdown.
        assert_eq!(config.max_connection_age_grace(), Duration::ZERO);
        assert_eq!(config.grpc_timeout(), None);
    }

    #[test]
    fn explicit_values_are_used() {
        let config = RpcConfig {
            max_connection_age_secs: Some(60),
            max_connection_age_grace_secs: Some(5),
            grpc_timeout_ms: Some(1_500),
            ..Default::default()
        };
        assert_eq!(config.max_connection_age(), Some(Duration::from_secs(60)));
        assert_eq!(config.max_connection_age_grace(), Duration::from_secs(5));
        assert_eq!(config.grpc_timeout(), Some(Duration::from_millis(1_500)));
    }
}

#[cfg(test)]
mod validator_rpc_tests {
    use super::*;

    #[test]
    fn validator_rpc_needs_a_listener() {
        let address = SocketAddr::from(([127, 0, 0, 1], 9000));
        let tls = RpcTlsConfig {
            cert: "cert.pem".to_owned(),
            key: "key.pem".to_owned(),
        };
        let config = |enable, http_address, tls| RpcConfig {
            enable_validator_rpc: enable,
            http_address,
            tls,
            ..Default::default()
        };

        assert!(config(Some(true), None, None).validate().is_err());
        assert!(config(Some(true), Some(address), None).validate().is_ok());
        assert!(config(Some(true), None, Some(tls)).validate().is_ok());
        assert!(config(None, Some(address), None).validate().is_ok());
    }
}

const DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS: u64 = 5_000;
// A listing of checkpoint parts can carry checkpoints of hundreds of MiB, so
// it gets more time than the other listings.
const DEFAULT_LIST_CHECKPOINT_PARTS_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_BITMAP_BUCKET_SCAN_BUDGET: usize = 1_024;
const DEFAULT_CHUNK_BUCKET_SCAN_BUDGET: usize = 256;
const DEFAULT_MAX_BITMAP_FILTER_LITERALS: usize = 10;
// A chunk never evaluates more buckets than the whole request is allowed, so the
// per-chunk cap must not exceed the per-request budget. Enforced for the
// defaults here; the accessors clamp configured values the same way.
const _: () = assert!(DEFAULT_CHUNK_BUCKET_SCAN_BUDGET <= DEFAULT_BITMAP_BUCKET_SCAN_BUDGET);

/// Built-in per-endpoint defaults. These differ per endpoint (e.g. checkpoints
/// page smaller than transactions, and scan a narrower chunk).
struct LedgerHistoryMethodDefaults {
    timeout_ms: u64,
    default_limit_items: u32,
    max_limit_items: u32,
    chunk_max: usize,
}

const LIST_TRANSACTIONS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    timeout_ms: DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS,
    default_limit_items: 50,
    max_limit_items: 500,
    chunk_max: 32,
};
const LIST_EVENTS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    timeout_ms: DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS,
    default_limit_items: 50,
    max_limit_items: 1_000,
    chunk_max: 32,
};
const LIST_CHECKPOINTS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    timeout_ms: DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS,
    default_limit_items: 10,
    max_limit_items: 50,
    chunk_max: 16,
};
const LIST_CHECKPOINT_PARTS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    timeout_ms: DEFAULT_LIST_CHECKPOINT_PARTS_TIMEOUT_MS,
    default_limit_items: 10,
    max_limit_items: 50,
    chunk_max: 16,
};
const LIST_OBJECT_VERSIONS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    timeout_ms: DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS,
    default_limit_items: 50,
    max_limit_items: 1_000,
    chunk_max: 32,
};

/// Per-endpoint tunables for one ledger-history list API. Every field is optional
/// and falls back to a built-in default; see [`ResolvedLedgerHistoryMethodConfig`].
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct LedgerHistoryMethodConfig {
    /// Per-request wall-clock timeout, in milliseconds. Defaults to `5000`,
    /// and to `60000` for `list_checkpoint_parts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,

    /// Page size used when a request omits `limit_items`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_limit_items: Option<u32>,

    /// Upper bound a request's `limit_items` is clamped to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_limit_items: Option<u32>,

    /// Maximum items materialized per internal scan chunk. For
    /// `list_checkpoint_parts`, the most checkpoints one chunk starts; a chunk
    /// also stops once its parts reach the checkpoint part target size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_max: Option<usize>,
}

/// A [`LedgerHistoryMethodConfig`] with all defaults applied.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedLedgerHistoryMethodConfig {
    pub timeout: Duration,
    pub default_limit_items: u32,
    pub max_limit_items: u32,
    pub chunk_max: usize,
}

impl LedgerHistoryMethodConfig {
    fn resolve(
        this: Option<&LedgerHistoryMethodConfig>,
        defaults: LedgerHistoryMethodDefaults,
    ) -> ResolvedLedgerHistoryMethodConfig {
        ResolvedLedgerHistoryMethodConfig {
            timeout: Duration::from_millis(
                this.and_then(|c| c.timeout_ms)
                    .unwrap_or(defaults.timeout_ms),
            ),
            default_limit_items: this
                .and_then(|c| c.default_limit_items)
                .unwrap_or(defaults.default_limit_items),
            max_limit_items: this
                .and_then(|c| c.max_limit_items)
                .unwrap_or(defaults.max_limit_items),
            chunk_max: this.and_then(|c| c.chunk_max).unwrap_or(defaults.chunk_max),
        }
    }
}

/// Tunables for the ledger-history list APIs. Per-endpoint knobs live in
/// the [`LedgerHistoryMethodConfig`] fields; the remaining knobs are global across
/// the bitmap-filtered lists. Every field is optional and falls back to a built-in default.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct LedgerHistoryConfig {
    /// Per-endpoint tunables for `list_transactions`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_transactions: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_events`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_events: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_checkpoints`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_checkpoints: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_checkpoint_parts`. Its timeout also
    /// bounds `get_checkpoint_parts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_checkpoint_parts: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_object_versions`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_object_versions: Option<LedgerHistoryMethodConfig>,

    /// Total evaluated-bucket budget for one filtered request, shared by all
    /// three list APIs. Exhausting it ends the query with `SCAN_LIMIT` and a
    /// resume cursor, bounding the worst-case scan cost of a sparse filter.
    ///
    /// Defaults to `1024` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitmap_bucket_scan_budget: Option<usize>,

    /// Per-chunk evaluated-bucket cap. A chunk that hits this while the request
    /// budget remains emits a progress watermark and resumes in the next chunk,
    /// so a long sparse scan reports incremental progress. Clamped to
    /// `bitmap_bucket_scan_budget`.
    ///
    /// Defaults to `256` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunk_bucket_scan_budget: Option<usize>,

    /// Maximum total filter literals (bitmap dimensions) accepted in one filtered
    /// request, across all DNF terms. Each literal becomes one bitmap leaf (an
    /// `AffectedAddress` literal also scans the `Sender` dimension, so it becomes
    /// two), so this bounds a single filter's scan fanout. Must not exceed
    /// `bitmap_bucket_scan_budget` (see [`LedgerHistoryConfig::validate`]).
    ///
    /// Defaults to `10` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bitmap_filter_literals: Option<usize>,
}

impl LedgerHistoryConfig {
    pub fn list_transactions(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_transactions.as_ref(),
            LIST_TRANSACTIONS_DEFAULTS,
        )
    }

    pub fn list_events(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(self.list_events.as_ref(), LIST_EVENTS_DEFAULTS)
    }

    pub fn list_checkpoints(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_checkpoints.as_ref(),
            LIST_CHECKPOINTS_DEFAULTS,
        )
    }

    pub fn list_checkpoint_parts(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_checkpoint_parts.as_ref(),
            LIST_CHECKPOINT_PARTS_DEFAULTS,
        )
    }

    pub fn list_object_versions(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_object_versions.as_ref(),
            LIST_OBJECT_VERSIONS_DEFAULTS,
        )
    }

    pub fn bitmap_bucket_scan_budget(&self) -> usize {
        self.bitmap_bucket_scan_budget
            .unwrap_or(DEFAULT_BITMAP_BUCKET_SCAN_BUDGET)
    }

    pub fn chunk_bucket_scan_budget(&self) -> usize {
        self.chunk_bucket_scan_budget
            .unwrap_or(DEFAULT_CHUNK_BUCKET_SCAN_BUDGET)
            .min(self.bitmap_bucket_scan_budget())
    }

    pub fn max_bitmap_filter_literals(&self) -> usize {
        self.max_bitmap_filter_literals
            .unwrap_or(DEFAULT_MAX_BITMAP_FILTER_LITERALS)
    }

    /// Reject configurations that cannot make forward progress. Every filter
    /// leaf must fetch at least one bucket to emit its first watermark. The
    /// fullnode evaluator reserves each leaf's first bucket regardless of the
    /// budget, so a query with more leaves than literals (an `AffectedAddress`
    /// literal also scans the `Sender` dimension) still progresses; this check
    /// keeps the per-request budget at or above the literal cap so ordinary
    /// filters have room to page past their first buckets before `SCAN_LIMIT`.
    /// Mirrors the archival/BigTable side's `LedgerHistoryConfig::validate`.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.bitmap_bucket_scan_budget() >= self.max_bitmap_filter_literals(),
            "ledger_history.bitmap_bucket_scan_budget ({}) must be >= \
             max_bitmap_filter_literals ({}) so filtered scans can progress past \
             each leaf's first bucket before SCAN_LIMIT",
            self.bitmap_bucket_scan_budget(),
            self.max_bitmap_filter_literals(),
        );
        // A limit cannot be clamped into an empty range, and a listing reads at least one
        // version per chunk.
        anyhow::ensure!(
            self.list_object_versions().max_limit_items > 0,
            "ledger_history.list_object_versions.max_limit_items must be greater than zero",
        );
        anyhow::ensure!(
            self.list_object_versions().chunk_max > 0,
            "ledger_history.list_object_versions.chunk_max must be greater than zero",
        );
        anyhow::ensure!(
            self.list_checkpoint_parts().max_limit_items > 0,
            "ledger_history.list_checkpoint_parts.max_limit_items must be greater than zero",
        );
        anyhow::ensure!(
            self.list_checkpoint_parts().chunk_max > 0,
            "ledger_history.list_checkpoint_parts.chunk_max must be greater than zero",
        );
        Ok(())
    }
}
