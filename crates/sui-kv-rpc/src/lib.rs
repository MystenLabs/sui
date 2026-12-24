// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Context as _;
use prometheus::HistogramVec;
use prometheus::IntCounterVec;
use prometheus::IntGauge;
use prometheus::IntGaugeVec;
use prometheus::Registry;
use prometheus::register_histogram_vec_with_registry;
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_gauge_vec_with_registry;
use prometheus::register_int_gauge_with_registry;
use sui_kvstore::BigTableClient;
pub use sui_kvstore::ChannelHealthConfig;
pub use sui_kvstore::PoolConfig;
pub use sui_kvstore::ReadRowsRetryConfig;
use sui_kvstore::tables::checkpoints;
use sui_package_resolver::PackageStore;
use sui_package_resolver::PackageStoreWithLruCache;
use sui_package_resolver::Resolver;
use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService;
use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerServiceServer;
use sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageService;
use sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageServiceServer;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionService;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionServiceServer;
use sui_rpc_api::ServerVersion;
use sui_types::digests::ChainIdentifier;
use sui_types::message_envelope::Message;
use sui_types::traffic_control::ClientIdSource;
use tokio::sync::watch;
use tokio::time::Duration;
use tokio::time::sleep;
use tonic::transport::Identity;
use tonic::transport::Server;
use tonic::transport::ServerTlsConfig;
use tonic::transport::server::TcpIncoming;
use tracing::error;

mod admission;
mod bigtable_client;
mod clever_error;
mod config;
mod epoch_start;
mod error_log;
mod indexer_streams;
mod method_pipelines;
mod object_cache;
mod operation;
mod package_store;
mod pipeline;
mod render;
mod request_cache;
mod resolve;
mod served_height;
mod served_watermarks;
mod simulate;
mod transaction_checks;
mod transaction_driver;
mod v2;
mod version_cache;

use admission::AdmissionLayer;
pub use admission::X_SUI_MIN_CHECKPOINT;
use bigtable_client::Metrics as BigTableLimiterMetrics;
pub use config::AlphaFeatures;
pub use config::KvRpcConfig;
pub use config::LedgerHistoryConfig;
pub use config::LedgerHistoryMethodConfig;
pub use config::PipelineStage;
pub use config::ReadCacheConfig;
pub use config::ResolvedLedgerHistoryMethodConfig;
pub use config::ResolvedStageConfig;
pub use config::StageConfig;
pub use config::StagesConfig;
pub use indexer_streams::WatermarkSource;
use package_store::BigTablePackageStore;
use served_watermarks::PipelineWatermark;
use served_watermarks::ServedPipelines;
use served_watermarks::ServedWatermarks;

pub type PackageResolver = Arc<Resolver<Arc<dyn PackageStore>>>;

#[derive(Clone)]
pub(crate) struct KvRpcMetrics {
    bigtable_limiter: Arc<BigTableLimiterMetrics>,
    response_render_latency_ms: HistogramVec,
    response_page_bytes: HistogramVec,
    stream_first_frame_latency_ms: HistogramVec,
    stream_frame_yield_wait_ms: HistogramVec,
    stream_watermark_frames_total: IntCounterVec,
    final_stream_poll_wait_ms: HistogramVec,
    bitmap_buckets_evaluated: HistogramVec,
    bitmap_buckets_discarded: HistogramVec,
    bitmap_leaf_seeks: HistogramVec,
    served_checkpoint: IntGauge,
    served_checkpoint_timestamp_ms: IntGauge,
    served_pipeline_checkpoint: IntGaugeVec,
}

impl KvRpcMetrics {
    fn new(registry: &Registry) -> Arc<Self> {
        Arc::new(Self {
            bigtable_limiter: BigTableLimiterMetrics::new(registry),
            response_render_latency_ms: register_histogram_vec_with_registry!(
                "kv_rpc_response_render_latency_ms",
                "Wall time spent rendering one consumed or emitted List response item. Histogram sums across concurrent render work are not an additive request critical-path waterfall. The resolution label is the coarse response detail selected from the read mask; it does not describe filter or scan complexity.",
                &["method", "resolution"],
                prometheus::exponential_buckets(0.01, 2.0, 24).unwrap(),
                registry,
            )
            .unwrap(),
            response_page_bytes: register_histogram_vec_with_registry!(
                "kv_rpc_response_page_bytes",
                "Protobuf encoded size of data-bearing List response frames, measured with encoded_len without serializing or copying the response for metrics. Watermark-only and terminal-only frames are excluded and counted by kv_rpc_stream_watermark_frames_total. The histogram sum reports data-page byte throughput. The resolution label is the coarse response detail selected from the read mask; it does not describe filter or scan complexity.",
                &["method", "resolution"],
                prometheus::exponential_buckets(1_024.0, 2.0, 17).unwrap(),
                registry,
            )
            .unwrap(),
            stream_first_frame_latency_ms: register_histogram_vec_with_registry!(
                "kv_rpc_stream_first_frame_latency_ms",
                "Wall time from List request start to the first response frame of any kind, the client's first actionable signal; a watermark carries the resume cursor. Do not treat it as purely server-owned latency or page on it alone without checking yield-wait and backpressure. The resolution label is the coarse response detail selected from the read mask; it does not describe filter or scan complexity.",
                &["method", "resolution"],
                prometheus::exponential_buckets(1.0, 2.0, 17).unwrap(),
                registry,
            )
            .unwrap(),
            stream_frame_yield_wait_ms: register_histogram_vec_with_registry!(
                "kv_rpc_stream_frame_yield_wait_ms",
                "Wall time from yielding one List response frame of any kind until the handler stream is polled again. It may include mpsc blocking, tonic/protobuf/Hyper/H2 work, executor scheduling, network flow control, and client drain. It is a broad downstream transport-consumption and backpressure signal, not proof of a slow client; correlate it with payload bytes, client telemetry, and network metrics. The resolution label is the coarse response detail selected from the read mask; it does not describe filter or scan complexity.",
                &["method", "resolution"],
                prometheus::exponential_buckets(0.01, 2.0, 24).unwrap(),
                registry,
            )
            .unwrap(),
            stream_watermark_frames_total: register_int_counter_vec_with_registry!(
                "kv_rpc_stream_watermark_frames_total",
                "Total non-data List response frames (watermark-only and terminal-only) emitted by streaming List APIs.",
                &["method"],
                registry,
            )
            .unwrap(),
            final_stream_poll_wait_ms: register_histogram_vec_with_registry!(
                "kv_rpc_final_stream_poll_wait_ms",
                "Wall time from polling the final resolved response stream until the poll returns data, a watermark, an error, or EOF. Excludes time when downstream backpressure prevents the response producer from being polled. May include hydration, scheduling, and render work performed inside the upstream stream. The resolution label is the coarse response detail selected from the read mask; it does not describe filter or scan complexity.",
                &["method", "resolution"],
                prometheus::exponential_buckets(0.01, 2.0, 24).unwrap(),
                registry,
            )
            .unwrap(),
            bitmap_buckets_evaluated: register_histogram_vec_with_registry!(
                "kv_rpc_bitmap_buckets_evaluated",
                "Buckets evaluated against the per-request bitmap scan budget. Caps at the effective budget (the configured budget, raised to the query's unique leaf count when that is larger); actual backend bucket reads may exceed it by up to the number of Bigtable-backed leaves (one extra fetched-and-discarded bucket per leaf stream at exhaustion; at most twice max_bitmap_filter_literals). Tail near the per-request cap means clients are hitting SCAN_LIMIT and paging.",
                &["method"],
                // Exponential 1..2048: many requests evaluate few buckets
                // (small or empty scans), a tail saturates at the default 1k cap.
                prometheus::exponential_buckets(1.0, 2.0, 12).unwrap(),
                registry,
            )
            .unwrap(),
            bitmap_buckets_discarded: register_histogram_vec_with_registry!(
                "kv_rpc_bitmap_buckets_discarded",
                "Charged dead bucket rows discarded while bitmap leaves catch up across provably unmatchable gaps.",
                &["method"],
                prometheus::exponential_buckets(1.0, 2.0, 12).unwrap(),
                registry,
            )
            .unwrap(),
            bitmap_leaf_seeks: register_histogram_vec_with_registry!(
                "kv_rpc_bitmap_leaf_seeks",
                "Bitmap leaf scans abandoned and reopened beyond provably unmatchable gaps.",
                &["method"],
                prometheus::exponential_buckets(1.0, 2.0, 12).unwrap(),
                registry,
            )
            .unwrap(),
            served_checkpoint: register_int_gauge_with_registry!(
                "kv_rpc_served_checkpoint",
                "Highest checkpoint this replica serves: the checkpoint height GetServiceInfo reports, i.e. the lowest checkpoint_hi_inclusive across the watermarks of the pipelines this replica serves. The watermarks are read from Bigtable's watermark rows, or, when indexer-urls lists any indexer, are the highest each pipeline has reached in the kvstore indexers' watermark streams. Set in the background, so it is reported without request traffic. Keeps its last value while Bigtable reads fail or every indexer stream is down. It is 0 until the first successful refresh: when polling, the first Bigtable read that returns a readable watermark for every served pipeline; when following indexers, the first time every served pipeline has a streamed watermark.",
                registry,
            )
            .unwrap(),
            served_checkpoint_timestamp_ms: register_int_gauge_with_registry!(
                "kv_rpc_served_checkpoint_timestamp_ms",
                "Consensus timestamp (Unix ms) of kv_rpc_served_checkpoint, read from the same watermark; time() - value / 1000 is how stale this replica's data is. Set together with kv_rpc_served_checkpoint, so it is reported without request traffic, keeps its last value whenever that gauge does, and is 0 until that gauge's first successful refresh.",
                registry,
            )
            .unwrap(),
            served_pipeline_checkpoint: register_int_gauge_vec_with_registry!(
                "kv_rpc_served_pipeline_checkpoint",
                "Watermark checkpoint (checkpoint_hi_inclusive) of each pipeline this replica serves, as this replica sees it, from the same refresh as kv_rpc_served_checkpoint. A request is served at the lowest of these among the pipelines its method reads, so a pipeline below the others holds back exactly the methods that read it. Keeps its last value whenever kv_rpc_served_checkpoint does, and has no series until that gauge's first successful refresh.",
                &["pipeline"],
                registry,
            )
            .unwrap(),
        })
    }

    /// Record the watermarks `served` says this replica serves. The per-pipeline gauges are set
    /// first, so a reader that sees `kv_rpc_served_checkpoint` move sees them as of the same
    /// refresh.
    fn observe_served_watermarks(&self, served: &ServedWatermarks) {
        for pipeline in served.watermarks() {
            self.served_pipeline_checkpoint
                .with_label_values(&[pipeline.name])
                .set(pipeline.watermark.checkpoint_hi_inclusive as i64);
        }
        let lowest = served.lowest();
        self.served_checkpoint.set(lowest.checkpoint as i64);
        self.served_checkpoint_timestamp_ms
            .set(lowest.timestamp_ms as i64);
    }

    fn observe_response_render(
        &self,
        method: &'static str,
        resolution: &'static str,
        elapsed: std::time::Duration,
    ) {
        self.response_render_latency_ms
            .with_label_values(&[method, resolution])
            .observe(elapsed.as_secs_f64() * 1000.0);
    }

    fn observe_response_page_bytes(
        &self,
        method: &'static str,
        resolution: &'static str,
        bytes: usize,
    ) {
        self.response_page_bytes
            .with_label_values(&[method, resolution])
            .observe(bytes as f64);
    }

    fn observe_stream_first_frame_latency(
        &self,
        method: &'static str,
        resolution: &'static str,
        elapsed: std::time::Duration,
    ) {
        self.stream_first_frame_latency_ms
            .with_label_values(&[method, resolution])
            .observe(elapsed.as_secs_f64() * 1000.0);
    }

    fn observe_stream_frame_yield_wait(
        &self,
        method: &'static str,
        resolution: &'static str,
        elapsed: std::time::Duration,
    ) {
        self.stream_frame_yield_wait_ms
            .with_label_values(&[method, resolution])
            .observe(elapsed.as_secs_f64() * 1000.0);
    }

    fn inc_stream_watermark_frames(&self, method: &'static str) {
        self.stream_watermark_frames_total
            .with_label_values(&[method])
            .inc();
    }

    fn observe_final_stream_poll_wait(
        &self,
        method: &'static str,
        resolution: &'static str,
        elapsed: std::time::Duration,
    ) {
        self.final_stream_poll_wait_ms
            .with_label_values(&[method, resolution])
            .observe(elapsed.as_secs_f64() * 1000.0);
    }

    fn observe_bitmap_buckets_evaluated(&self, method: &'static str, buckets: u64) {
        self.bitmap_buckets_evaluated
            .with_label_values(&[method])
            .observe(buckets as f64);
    }
    fn observe_bitmap_buckets_discarded(&self, method: &'static str, buckets: u64) {
        self.bitmap_buckets_discarded
            .with_label_values(&[method])
            .observe(buckets as f64);
    }

    fn observe_bitmap_leaf_seeks(&self, method: &'static str, seeks: u64) {
        self.bitmap_leaf_seeks
            .with_label_values(&[method])
            .observe(seeks as f64);
    }
}

#[derive(Clone)]
pub struct KvRpcServer {
    chain_id: ChainIdentifier,
    client: BigTableClient,
    server_version: Option<ServerVersion>,
    served_pipelines: ServedPipelines,
    /// Latest watermarks of the pipelines this replica serves, `None` until every one of them has
    /// a watermark. Refreshed from Bigtable's watermark rows by the task spawned in
    /// [`KvRpcServer::init`], or from indexer watermark streams by the service started in
    /// [`KvRpcServer::start_service`], as `watermark_source` selects, and published only when a
    /// watermark changes (see [`KvRpcServer::publish_watermarks`]).
    /// A `watch` channel so a monotonic read can await a refresh rather than poll for one.
    cache: Arc<watch::Sender<Option<ServedWatermarks>>>,
    watermark_source: WatermarkSource,
    // Every subscription and listener shares the same applied version frontier.
    version_streams: Arc<OnceLock<indexer_streams::VersionStreams>>,
    watermark_poller: Option<Arc<sui_futures::task::TaskGuard<()>>>,
    read_cache_uses_progress: bool,
    package_resolver: PackageResolver,
    metrics: Arc<KvRpcMetrics>,
    pub(crate) ledger_history: LedgerHistoryConfig,
    pub(crate) request_bigtable_concurrency: usize,
    pub(crate) monotonic_read_wait_timeout: Duration,
    pub(crate) stages: StagesConfig,
    /// The alpha-pipeline features this instance serves. Without `objects_v2`, it rejects object
    /// reads bounded by a checkpoint or a version, every `ListObjectVersions` request and the
    /// running epoch's `GetEpoch.system_state`; without `protocol_configs_v2`, it rejects
    /// `GetProtocolConfig` and computes `GetEpoch`'s `protocol_config` from the configs compiled
    /// into this binary. Each refusal is `Unimplemented` (`NOT_SERVED_HERE`, cause
    /// `disabled_by_config`). With `objects_v2`, every object any method reads, packages
    /// included, comes from the `objects_v2` table, and the `objects` table is not read.
    alpha_features: AlphaFeatures,
    /// Submits the transactions `ExecuteTransaction` executes, once
    /// [`KvRpcServer::start_service`] starts a transaction driver. Without one,
    /// `ExecuteTransaction` refuses as `disabled_by_config`.
    transaction_submitter: Option<Arc<dyn transaction_driver::SubmitTransaction>>,
    /// Checks the user signatures and the validity of the transactions `ExecuteTransaction`
    /// submits.
    transaction_checks: Arc<transaction_checks::TransactionChecker>,
    /// Simulates the transactions of `SimulateTransaction`, once [`KvRpcServer::start_service`]
    /// starts it. Without it, `SimulateTransaction` refuses as `disabled_by_config`.
    simulation: Option<Arc<simulate::SimulationService>>,
}

/// Answers whether a replica is ready for traffic, for its `/health` endpoint.
#[derive(Clone)]
pub struct Health {
    served: watch::Receiver<Option<ServedWatermarks>>,
}

impl Health {
    /// Whether the replica is ready: once it knows the checkpoint it serves, from its first
    /// successful watermark refresh or, following indexer watermark streams, once every served
    /// pipeline has a streamed watermark. It stays ready after that, because its served checkpoint
    /// is never cleared.
    pub fn is_ready(&self) -> bool {
        self.served.borrow().is_some()
    }
}

/// Optional configuration for the gRPC server (TLS, metrics, reflection, and
/// an optional second plaintext listener).
#[derive(Default)]
pub struct ServerConfig {
    pub tls_identity: Option<Identity>,
    pub metrics_registry: Option<Registry>,
    pub enable_reflection: bool,
    /// Address a second, unencrypted gRPC listener binds to, serving the
    /// same services as the primary listener without TLS. See
    /// [`KvRpcConfig::plaintext_address`] for the rationale.
    pub plaintext_address: Option<SocketAddr>,
    /// How the primary listener resolves each request's client IP for its access log. The
    /// plaintext listener, reached without a proxy, uses `socket-addr`.
    pub client_id_source: ClientIdSource,
    /// Serve `ExecuteTransaction` with a transaction driver for the validators of the latest
    /// epoch in the `epochs` table, which follows each later epoch this replica serves. See
    /// [`KvRpcConfig::enable_execute_transaction`].
    pub execute_transaction: Option<ExecuteTransactionConfig>,
    /// Serve `SimulateTransaction` against BigTable at each request's served checkpoint. See
    /// [`KvRpcConfig::enable_simulate_transaction`].
    pub simulate_transaction: Option<SimulateTransactionConfig>,
}

/// How [`KvRpcServer::start_service`] serves `ExecuteTransaction`.
#[derive(Clone, Copy, Debug)]
pub struct ExecuteTransactionConfig {
    /// How long a transaction may take to reach finality. See
    /// [`KvRpcConfig::execute_transaction_finality_timeout_ms`].
    pub finality_timeout: Duration,
}

/// How [`KvRpcServer::start_service`] serves `SimulateTransaction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimulateTransactionConfig {
    /// How many requests may run at once. See
    /// [`KvRpcConfig::simulate_transaction_max_concurrency`].
    pub max_concurrency: usize,
    /// How long a request may take. See [`KvRpcConfig::simulate_transaction_timeout_ms`].
    pub timeout: Duration,
    /// How long one BigTable read may take. See
    /// [`KvRpcConfig::simulate_transaction_read_timeout_ms`].
    pub read_timeout: Duration,
    /// The size of the package cache. See
    /// [`KvRpcConfig::simulate_transaction_package_cache_bytes`].
    pub package_cache_bytes: u64,
    /// Whether a request reads what it names before its simulation runs. See
    /// [`KvRpcConfig::simulate_transaction_prefetch`].
    pub prefetch: bool,
}

fn ledger_service_with_response_compression<T>(service: T) -> LedgerServiceServer<T>
where
    T: LedgerService,
{
    LedgerServiceServer::new(service).send_compressed(tonic::codec::CompressionEncoding::Zstd)
}

fn move_package_service_with_response_compression<T>(service: T) -> MovePackageServiceServer<T>
where
    T: MovePackageService,
{
    MovePackageServiceServer::new(service).send_compressed(tonic::codec::CompressionEncoding::Zstd)
}

fn transaction_execution_service_with_response_compression<T>(
    service: T,
) -> TransactionExecutionServiceServer<T>
where
    T: TransactionExecutionService,
{
    TransactionExecutionServiceServer::new(service)
        .send_compressed(tonic::codec::CompressionEncoding::Zstd)
}

/// Build and start one gRPC listener serving `ledger`'s `LedgerService`, `MovePackageService`, and
/// `TransactionExecutionService`, wired with the given (shared, already-constructed)
/// metrics/logging layers and optional reflection. `builder` carries whatever TLS config the caller
/// wants for this listener (or none, for a plaintext listener).
///
/// Used once per listener -- the primary listener, and the optional second plaintext one -- so
/// that expensive shared pieces (metrics, allowlist, request-log layer) are constructed once by
/// the caller and passed in here, rather than rebuilt (and, for `RpcMetrics`, re-registered against
/// the same `Registry`, which panics) per listener.
fn spawn_listener(
    listen_address: SocketAddr,
    builder: Server,
    ledger: KvRpcServer,
    rpc_metrics: Arc<sui_rpc_api::RpcMetrics>,
    grpc_method_allowlist: sui_rpc_api::GrpcMethodAllowlist,
    request_log_layer: mysten_network::request_log::GrpcRequestLogLayer,
    client_id_source: ClientIdSource,
    enable_reflection: bool,
    file_descriptor_sets: &[&'static [u8]],
) -> anyhow::Result<sui_futures::service::Service> {
    use sui_http::middleware::callback::CallbackLayer;
    use sui_rpc_api::RpcMetricsMakeCallbackHandler;

    let mut router = builder
        .layer(CallbackLayer::new(sui_rpc_api::MakeAccessLog::new(
            client_id_source,
        )))
        .layer(CallbackLayer::new(
            RpcMetricsMakeCallbackHandler::with_grpc_method_allowlist(
                rpc_metrics,
                grpc_method_allowlist,
            ),
        ))
        // Logs each response that ends in a server-side error; outside the admission layer so its
        // rejections are logged too.
        .layer(CallbackLayer::new(error_log::MakeServerErrorLog))
        .layer(request_log_layer)
        // Innermost, so a request held or rejected here is still counted by the metrics layer,
        // which splits the time it was held out of its latency. The request log above it records
        // a request as its body is read, so it records held requests that are served, not
        // rejected ones.
        .layer(AdmissionLayer::new(
            ledger.cache.subscribe(),
            ledger.monotonic_read_wait_timeout,
        ))
        .add_service(move_package_service_with_response_compression(
            ledger.clone(),
        ))
        .add_service(transaction_execution_service_with_response_compression(
            ledger.clone(),
        ))
        .add_service(ledger_service_with_response_compression(ledger));

    if enable_reflection {
        let mut reflection_v1_builder = tonic_reflection::server::Builder::configure();
        let mut reflection_v1alpha_builder = tonic_reflection::server::Builder::configure();
        for &fds in file_descriptor_sets {
            reflection_v1_builder = reflection_v1_builder.register_encoded_file_descriptor_set(fds);
            reflection_v1alpha_builder =
                reflection_v1alpha_builder.register_encoded_file_descriptor_set(fds);
        }
        router = router
            .add_service(reflection_v1_builder.build_v1()?)
            .add_service(reflection_v1alpha_builder.build_v1alpha()?);
    }

    // Bind here rather than inside the spawned task. `serve_with_shutdown` binds
    // within the future it returns, so the caller would get a `Service` back while
    // the address still refuses connections, and anything that dials immediately
    // races the bind. Binding first also turns an unusable address into an error
    // from `start_service` instead of a task that dies after start-up.
    //
    // `serve_with_incoming_shutdown` discards the builder's TCP configuration, so
    // restate the `TCP_NODELAY` that `serve_with_shutdown` would have applied from
    // its default. Keepalive stays off, which is also tonic's default.
    let incoming = TcpIncoming::bind(listen_address)
        .map_err(|e| anyhow::anyhow!("Failed to bind kv-rpc listener on {listen_address}: {e}"))?
        .with_nodelay(Some(true));

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server_future = router.serve_with_incoming_shutdown(incoming, async {
        let _ = rx.await;
    });

    Ok(sui_futures::service::Service::new()
        .spawn(async move {
            server_future.await?;
            Ok(())
        })
        .with_shutdown_signal(async move {
            let _ = tx.send(());
        }))
}

impl KvRpcServer {
    pub async fn new(
        instance_id: String,
        project_id: Option<String>,
        app_profile_id: Option<String>,
        channel_timeout: Option<Duration>,
        server_version: Option<ServerVersion>,
        registry: &Registry,
        credentials_path: Option<String>,
        pool_config: PoolConfig,
        read_rows_retry: ReadRowsRetryConfig,
        read_cache: ReadCacheConfig,
        ledger_history: LedgerHistoryConfig,
        request_bigtable_concurrency: usize,
        monotonic_read_wait_timeout: Duration,
        stages: StagesConfig,
        watermark_source: WatermarkSource,
        alpha_features: AlphaFeatures,
    ) -> anyhow::Result<Self> {
        ledger_history.validate()?;
        let mut client = BigTableClient::new_remote_with_credentials(
            instance_id,
            project_id,
            false,
            channel_timeout,
            None,
            "sui-kv-rpc".to_string(),
            Some(registry),
            app_profile_id,
            pool_config,
            credentials_path,
            false,
        )
        .await?
        .with_read_rows_retry(read_rows_retry);
        let genesis = client
            .get_checkpoints_filtered(&[0], Some(&[checkpoints::col::SUMMARY]))
            .await?
            .pop()
            .expect("failed to fetch genesis checkpoint from the KV store");
        let summary = genesis.summary.expect("genesis checkpoint missing summary");
        let chain_id = ChainIdentifier::from(summary.digest());
        let metrics = KvRpcMetrics::new(registry);
        Self::init(
            client,
            read_cache,
            chain_id,
            server_version,
            alpha_features,
            metrics,
            ledger_history,
            request_bigtable_concurrency,
            monotonic_read_wait_timeout,
            stages,
            watermark_source,
        )
    }

    /// Construct a KvRpcServer backed by a local BigTable emulator with explicit ledger-history and
    /// per-stage configuration. Tests use this to exercise scan-budget / read-size behavior (e.g.
    /// small `tx_seq_digest` reads) against a modest synthetic dataset. `chain_id` names the chain
    /// whose data the emulator holds: the remote constructor reads it from the genesis checkpoint,
    /// which a synthetic dataset may not have.
    pub async fn new_local_with_config(
        host: String,
        instance_id: String,
        chain_id: ChainIdentifier,
        server_version: Option<ServerVersion>,
        read_cache: ReadCacheConfig,
        ledger_history: LedgerHistoryConfig,
        request_bigtable_concurrency: usize,
        monotonic_read_wait_timeout: Duration,
        stages: StagesConfig,
        watermark_source: WatermarkSource,
        alpha_features: AlphaFeatures,
    ) -> anyhow::Result<Self> {
        let client = BigTableClient::new_local(host, instance_id).await?;
        // Emulator/test path: metrics are inert (no scrape endpoint), but the
        // request-scoped BigTable wrapper still expects a handle.
        let metrics = KvRpcMetrics::new(&Registry::default());
        Self::init(
            client,
            read_cache,
            chain_id,
            server_version,
            alpha_features,
            metrics,
            ledger_history,
            request_bigtable_concurrency,
            monotonic_read_wait_timeout,
            stages,
            watermark_source,
        )
    }

    fn init(
        client: BigTableClient,
        read_cache: ReadCacheConfig,
        chain_id: ChainIdentifier,
        server_version: Option<ServerVersion>,
        alpha_features: AlphaFeatures,
        metrics: Arc<KvRpcMetrics>,
        ledger_history: LedgerHistoryConfig,
        request_bigtable_concurrency: usize,
        monotonic_read_wait_timeout: Duration,
        stages: StagesConfig,
        watermark_source: WatermarkSource,
    ) -> anyhow::Result<Self> {
        ledger_history.validate()?;

        if let WatermarkSource::ObjectVersionStreams {
            urls,
            capacity_bytes,
        } = &watermark_source
        {
            indexer_streams::validate_version_streams(
                urls,
                *capacity_bytes,
                &read_cache,
                alpha_features,
            )?;
        }
        let cache = Arc::new(watch::Sender::<Option<ServedWatermarks>>::new(None));
        let mut client = client.with_read_cache(read_cache.capacity_bytes);
        let read_cache_uses_progress = read_cache.capacity_bytes > 0 && read_cache.consistent_reads;
        if read_cache_uses_progress {
            let served = cache.subscribe();
            client = client.with_cache_progress(move |name| served.borrow().as_ref()?.sample(name));
        }

        let package_store: Arc<dyn PackageStore> = Arc::new(PackageStoreWithLruCache::new(
            BigTablePackageStore::new(client.clone(), alpha_features.objects_v2),
        ));
        let package_resolver = Arc::new(Resolver::new(package_store));

        let mut server = Self {
            chain_id,
            client,
            server_version,
            served_pipelines: ServedPipelines::new(ledger_history.bitmap_schema(), alpha_features),
            cache,
            watermark_source,
            version_streams: Arc::default(),
            watermark_poller: None,
            read_cache_uses_progress,
            package_resolver,
            metrics,
            ledger_history,
            request_bigtable_concurrency,
            monotonic_read_wait_timeout,
            stages,
            alpha_features,
            transaction_submitter: None,
            transaction_checks: Arc::new(transaction_checks::TransactionChecker::new(chain_id)),
            simulation: None,
        };

        if server.watermark_source == WatermarkSource::Bigtable {
            // Clone before installing the guard so the poller cannot keep itself alive.
            let server_clone = server.clone();
            let poller = tokio::spawn(async move {
                let mut client = server_clone.client.clone();
                loop {
                    match server_clone
                        .served_pipelines
                        .read_from_bigtable(&mut client)
                        .await
                    {
                        Ok(watermarks) => server_clone.publish_watermarks(watermarks),
                        Err(e) => error!("Failed to refresh the served watermarks: {:?}", e),
                    }
                    sleep(Duration::from_millis(10)).await;
                }
            });
            server.watermark_poller = Some(Arc::new(sui_futures::task::TaskGuard::new(poller)));
        }

        Ok(server)
    }

    /// Publish `watermarks`, one per served pipeline, as this replica's served watermarks, unless
    /// they are the ones already published: every publish wakes every monotonic read waiting on
    /// them.
    fn publish_watermarks(&self, mut watermarks: Vec<PipelineWatermark>) {
        self.cache.send_if_modified(|published| {
            if let Some(previous) = published {
                let changed = if self.read_cache_uses_progress {
                    previous.merge_progress(&mut watermarks)
                } else {
                    previous.admission_changed(&watermarks)
                };
                if !changed {
                    return false;
                }
            }
            let served = ServedWatermarks::new(watermarks);
            self.metrics.observe_served_watermarks(&served);
            *published = Some(served);
            true
        });
    }

    /// The readiness this replica reports on its `/health` endpoint.
    pub fn health(&self) -> Health {
        Health {
            served: self.cache.subscribe(),
        }
    }

    /// Start this server as a tonic gRPC service on the given address, start following the indexer
    /// watermark streams if `watermark_source` names them, start a transaction driver that serves
    /// `ExecuteTransaction` if `config.execute_transaction` is set, and serve
    /// `SimulateTransaction` if `config.simulate_transaction` is set.
    /// Returns a `Service` handle for lifecycle management.
    pub async fn start_service(
        mut self,
        listen_address: SocketAddr,
        config: ServerConfig,
    ) -> anyhow::Result<sui_futures::service::Service> {
        use sui_rpc_api::{RpcMetrics, grpc_method_paths_from_file_descriptor_sets};

        let registry = config.metrics_registry.unwrap_or_default();
        // Started before the listeners, so that an invalid indexer URL fails startup before any
        // address is bound.
        let indexer_streams = match &self.watermark_source {
            WatermarkSource::Bigtable => None,
            WatermarkSource::IndexerStreams(indexer_urls) => {
                Some(indexer_streams::follow(&self, indexer_urls)?)
            }
            WatermarkSource::ObjectVersionStreams {
                urls,
                capacity_bytes,
            } => {
                anyhow::ensure!(
                    config.simulate_transaction.is_some(),
                    "simulation version cache requires SimulateTransaction"
                );
                self.version_streams
                    .set(indexer_streams::VersionStreams::new(
                        *capacity_bytes,
                        &registry,
                    )?)
                    .map_err(|_| anyhow::anyhow!("object version follower already started"))?;
                Some(indexer_streams::VersionStreams::follow(&self, urls)?)
            }
        };

        // Single source of truth for every encoded FileDescriptorSet that
        // backs a gRPC service mounted below. Consumed by both the
        // reflection services and the metrics allowlist so they cannot drift
        // out of sync, and shared by the optional second (plaintext)
        // listener below.
        let file_descriptor_sets: Vec<&'static [u8]> = vec![
            sui_rpc_api::proto::google::protobuf::FILE_DESCRIPTOR_SET,
            sui_rpc_api::proto::google::rpc::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
        ];

        let grpc_method_allowlist = Arc::new(grpc_method_paths_from_file_descriptor_sets(
            &file_descriptor_sets,
        )?);
        // Constructed once and shared (via `Arc`/`Clone`) across both
        // listeners below: `RpcMetrics::new` registers Prometheus collectors
        // against `registry`, and doing that twice would panic on duplicate
        // registration.
        let rpc_metrics = Arc::new(RpcMetrics::new(&registry));

        // Started before the listeners, so that a replica that cannot read its validator committee
        // fails startup before any address is bound, and before `self` is cloned for the second
        // listener, so that both listeners submit through it.
        if let Some(execute) = config.execute_transaction {
            let driver = transaction_driver::start(
                self.client.clone(),
                self.cache.subscribe(),
                self.chain_id.chain(),
                &registry,
            )
            .await
            .context("failed to start the transaction driver")?;
            self.transaction_submitter = Some(Arc::new(transaction_driver::DriverSubmitter {
                driver,
                finality_timeout: execute.finality_timeout,
            }));
        }
        // Built before `self` is cloned for the second listener, so that both listeners share its
        // concurrency limit and caches.
        if let Some(simulate) = config.simulate_transaction {
            let service = simulate::SimulationService::new(self.chain_id, simulate, &registry)
                .context("invalid SimulateTransaction config")?;
            self.simulation = Some(Arc::new(service));
        }
        let request_log_layer =
            mysten_network::request_log::GrpcRequestLogLayer::from_encoded_file_descriptor_sets(
                file_descriptor_sets.iter().copied(),
            )?;

        let mut builder = Server::builder();
        if let Some(identity) = config.tls_identity {
            builder = builder.tls_config(ServerTlsConfig::new().identity(identity))?;
        }

        // Cloned up-front (before `self` is consumed below) only when the
        // second listener is actually being started.
        let ledger_for_plaintext = config.plaintext_address.is_some().then(|| self.clone());

        let mut service = spawn_listener(
            listen_address,
            builder,
            self,
            rpc_metrics.clone(),
            grpc_method_allowlist.clone(),
            request_log_layer.clone(),
            config.client_id_source,
            config.enable_reflection,
            &file_descriptor_sets,
        )?;

        // Second, unencrypted listener for trusted internal callers (e.g.
        // other in-cluster services) that should not need to negotiate TLS
        // to reach this server. Serves the same services.
        if let Some(plaintext_address) = config.plaintext_address {
            let ledger =
                ledger_for_plaintext.expect("cloned above whenever plaintext_address is set");
            let plaintext_service = spawn_listener(
                plaintext_address,
                Server::builder(),
                ledger,
                rpc_metrics,
                grpc_method_allowlist,
                request_log_layer,
                ClientIdSource::SocketAddr,
                config.enable_reflection,
                &file_descriptor_sets,
            )?;
            service = service.merge(plaintext_service);
        }

        if let Some(indexer_streams) = indexer_streams {
            service = service.attach(indexer_streams);
        }

        Ok(service)
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use sui_kvstore::BitmapSchema;
    use sui_kvstore::EVENT_BITMAP_INDEX_V2_PIPELINE;
    use sui_kvstore::OBJECTS_PIPELINE;
    use sui_kvstore::PROTOCOL_CONFIGS_V2_PIPELINE;
    use sui_kvstore::SYSTEM_PACKAGES_PIPELINE;
    use sui_kvstore::WatermarkV1;
    use sui_kvstore::tables::watermarks;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_rpc::headers::X_SUI_CHECKPOINT_HEIGHT;
    use sui_rpc::headers::X_SUI_EPOCH;
    use sui_rpc::headers::X_SUI_TIMESTAMP;
    use sui_rpc::headers::X_SUI_TIMESTAMP_MS;
    use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionRequest;
    use sui_rpc::proto::sui::rpc::v2::GetObjectRequest;
    use sui_rpc::proto::sui::rpc::v2::GetServiceInfoRequest;
    use sui_rpc::proto::sui::rpc::v2::GetServiceInfoResponse;
    use sui_rpc::proto::sui::rpc::v2::ListCheckpointsRequest;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_client::LedgerServiceClient;
    use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
    use sui_rpc_api::proto::timestamp_ms_to_proto;
    use sui_types::base_types::ObjectID;
    use tokio::time::timeout;
    use tonic::metadata::MetadataMap;

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    fn u64_be(value: u64) -> Bytes {
        Bytes::copy_from_slice(&value.to_be_bytes())
    }

    /// Number of reads the mock has served from the watermarks table.
    pub(crate) async fn watermark_reads(mock: &MockBigtableServer) -> usize {
        mock.read_rows_calls()
            .await
            .iter()
            .filter(|call| call.table == watermarks::NAME)
            .count()
    }

    /// A free local address.
    pub(crate) fn local_address() -> SocketAddr {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    /// List-API configuration that reads the v2 bitmap tables.
    pub(crate) fn v2_ledger_history() -> LedgerHistoryConfig {
        LedgerHistoryConfig {
            bitmap_schema: Some(BitmapSchema::V2),
            ..Default::default()
        }
    }

    async fn wait_for_served_checkpoint(server: &KvRpcServer, checkpoint: i64) {
        timeout(WAIT, async {
            while server.metrics.served_checkpoint.get() != checkpoint {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("served checkpoint never reached {checkpoint}"));
    }

    /// Start a replica that polls Bigtable for watermarks, reads the v2 bitmap tables, and serves
    /// `alpha_features`.
    async fn start_v2_server(bigtable: SocketAddr, alpha_features: AlphaFeatures) -> KvRpcServer {
        KvRpcServer::new_local_with_config(
            bigtable.to_string(),
            "test".to_string(),
            ChainIdentifier::default(),
            None,
            ReadCacheConfig::default(),
            v2_ledger_history(),
            KvRpcConfig::default().request_bigtable_concurrency(),
            KvRpcConfig::default().monotonic_read_wait_timeout(),
            StagesConfig::default(),
            WatermarkSource::Bigtable,
            alpha_features,
        )
        .await
        .expect("start kv-rpc server")
    }

    /// Write a watermark row for each of the `served` pipelines, at the checkpoint
    /// `checkpoint_of` names for it.
    pub(crate) async fn seed_watermarks(
        client: &mut BigTableClient,
        served: &ServedPipelines,
        checkpoint_of: impl Fn(&str) -> u64,
    ) {
        for pipeline in served.names() {
            let checkpoint = checkpoint_of(pipeline);
            client
                .create_pipeline_watermark_if_absent(
                    pipeline,
                    &WatermarkV1 {
                        epoch_hi_inclusive: 0,
                        checkpoint_hi_inclusive: Some(checkpoint),
                        tx_hi: 0,
                        timestamp_ms_hi_inclusive: checkpoint * 1_000,
                        reader_lo: 0,
                        pruner_hi: 0,
                        pruner_timestamp_ms: 0,
                        bucket_start_cp: None,
                    },
                )
                .await
                .expect("seed watermark");
        }
    }

    pub(crate) async fn get_service_info(
        server: &KvRpcServer,
    ) -> Result<GetServiceInfoResponse, tonic::Status> {
        LedgerService::get_service_info(
            server,
            server.admitted_request(GetServiceInfoRequest::default()),
        )
        .await
        .map(tonic::Response::into_inner)
    }

    #[tokio::test]
    async fn polling_replica_is_ready_from_its_first_refresh() {
        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.expect("start mock BigTable");
        let mut client = BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");
        let server = start_v2_server(addr, AlphaFeatures::default()).await;

        // Without watermark rows no refresh succeeds, so the served checkpoint stays unknown.
        sleep(Duration::from_millis(50)).await;
        assert!(!server.health().is_ready());
        let error = get_service_info(&server).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);

        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        seed_watermarks(&mut client, &served, |_| 20).await;
        timeout(WAIT, server.cache.subscribe().wait_for(Option::is_some))
            .await
            .expect("service info never refreshed")
            .expect("service info sender dropped");
        assert!(server.health().is_ready());
        let info = get_service_info(&server).await.unwrap();
        assert_eq!(info.checkpoint_height, Some(20));
    }

    #[tokio::test]
    async fn served_checkpoint_gauges_follow_refresh_and_survive_failed_refresh() {
        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.expect("start mock BigTable");
        let mut client = BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");

        // The objects pipeline lags, so it bounds the served checkpoint, and the timestamp must
        // come from its watermark rather than from a pipeline that is further ahead.
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        seed_watermarks(&mut client, &served, |pipeline| {
            if pipeline == OBJECTS_PIPELINE { 20 } else { 25 }
        })
        .await;

        let server = start_v2_server(addr, AlphaFeatures::default()).await;
        timeout(WAIT, server.cache.subscribe().wait_for(Option::is_some))
            .await
            .expect("service info never refreshed")
            .expect("service info sender dropped");
        assert_eq!(server.metrics.served_checkpoint.get(), 20);
        assert_eq!(server.metrics.served_checkpoint_timestamp_ms.get(), 20_000);
        // Each pipeline's own watermark is kept, so a method that does not read the objects
        // table is served above it.
        let pipeline_gauge = |pipeline| {
            server
                .metrics
                .served_pipeline_checkpoint
                .with_label_values(&[pipeline])
                .get()
        };
        assert_eq!(pipeline_gauge(OBJECTS_PIPELINE), 20);
        assert_eq!(pipeline_gauge(SYSTEM_PACKAGES_PIPELINE), 25);

        // Hide the objects watermark (checkpoint_hi_inclusive < reader_lo), so every refresh
        // fails. Once a second watermark read arrives, the refresh behind the first has finished.
        let objects_key = Bytes::from(watermarks::encode_key(OBJECTS_PIPELINE));
        mock.insert_row(
            watermarks::NAME,
            objects_key.clone(),
            [(watermarks::col::READER_LO, u64_be(21))],
        )
        .await;
        mock.clear_read_rows_calls().await;
        timeout(WAIT, async {
            while watermark_reads(&mock).await < 2 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("service info refresh stopped polling");
        assert_eq!(server.metrics.served_checkpoint.get(), 20);
        assert_eq!(server.metrics.served_checkpoint_timestamp_ms.get(), 20_000);
        assert!(server.health().is_ready());

        // Once the objects pipeline catches up past the others, they bound the served checkpoint.
        mock.insert_row(
            watermarks::NAME,
            objects_key,
            [
                (watermarks::col::CHECKPOINT_HI, u64_be(30)),
                (watermarks::col::TIMESTAMP_MS_HI, u64_be(30_000)),
            ],
        )
        .await;
        wait_for_served_checkpoint(&server, 25).await;
        assert_eq!(server.metrics.served_checkpoint_timestamp_ms.get(), 25_000);
        assert_eq!(pipeline_gauge(OBJECTS_PIPELINE), 30);
    }

    fn execute_config() -> ExecuteTransactionConfig {
        ExecuteTransactionConfig {
            finality_timeout: Duration::from_secs(1),
        }
    }

    /// A replica that executes transactions starts its transaction driver before it binds any
    /// address, so it fails to start without the `epochs` table's genesis row. Once the row is
    /// present it starts, and both listeners execute through the driver. One that does not execute
    /// transactions never reads the `epochs` table, and refuses `ExecuteTransaction`.
    #[tokio::test]
    async fn execute_transaction_starts_the_driver_before_the_listeners() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock BigTable");
        let server = start_v2_server(bigtable, AlphaFeatures::default()).await;
        let address = local_address();

        let error = server
            .clone()
            .start_service(
                address,
                ServerConfig {
                    execute_transaction: Some(execute_config()),
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("the epochs table has no row for epoch 0"),
            "{error:#}"
        );
        assert!(tokio::net::TcpStream::connect(address).await.is_err());

        mock.clear_read_rows_calls().await;
        let _service = server
            .clone()
            .start_service(address, ServerConfig::default())
            .await
            .expect("start without a transaction driver");
        tokio::net::TcpStream::connect(address)
            .await
            .expect("the listener is bound");
        let epoch_reads = mock
            .read_rows_calls()
            .await
            .iter()
            .filter(|call| call.table == sui_kvstore::tables::epochs::NAME)
            .count();
        assert_eq!(epoch_reads, 0);

        // The driver's metrics share the registry with the RPC metrics, and registering a name
        // twice would panic.
        let genesis = transaction_driver::tests::genesis_system_state();
        transaction_driver::tests::insert_epoch(
            &mock,
            0,
            &transaction_driver::tests::system_state_at(&genesis, 0),
        )
        .await;
        let primary = local_address();
        let plaintext = local_address();
        let _service = server
            .start_service(
                primary,
                ServerConfig {
                    execute_transaction: Some(execute_config()),
                    plaintext_address: Some(plaintext),
                    ..Default::default()
                },
            )
            .await
            .expect("start with a transaction driver");

        // An empty request reaches request validation only on a replica that executes
        // transactions. One that does not refuses it as `Unimplemented`.
        for (address, code) in [
            (address, tonic::Code::Unimplemented),
            (primary, tonic::Code::InvalidArgument),
            (plaintext, tonic::Code::InvalidArgument),
        ] {
            let status = TransactionExecutionServiceClient::connect(format!("http://{address}"))
                .await
                .unwrap_or_else(|e| panic!("connect to {address}: {e}"))
                .execute_transaction(ExecuteTransactionRequest::default())
                .await
                .unwrap_err();
            assert_eq!(status.code(), code, "{address}: {status:?}");
        }
    }

    /// The protocol configs v2 pipeline bounds the served checkpoint only on a replica that serves
    /// protocol configs from its table.
    #[tokio::test]
    async fn protocol_configs_v2_watermark_bounds_the_served_checkpoint_only_when_enabled() {
        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.expect("start mock BigTable");
        let mut client = BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");
        for alpha_features in [AlphaFeatures::default(), AlphaFeatures::all()] {
            let served = ServedPipelines::new(BitmapSchema::V2, alpha_features);
            seed_watermarks(&mut client, &served, |pipeline| {
                if pipeline == PROTOCOL_CONFIGS_V2_PIPELINE {
                    20
                } else {
                    25
                }
            })
            .await;
        }

        for (alpha_features, served_checkpoint) in
            [(AlphaFeatures::default(), 25), (AlphaFeatures::all(), 20)]
        {
            let server = start_v2_server(addr, alpha_features).await;
            timeout(WAIT, server.cache.subscribe().wait_for(Option::is_some))
                .await
                .expect("service info never refreshed")
                .expect("service info sender dropped");
            let info = get_service_info(&server).await.unwrap();
            assert_eq!(
                info.checkpoint_height,
                Some(served_checkpoint),
                "{alpha_features:?}"
            );
        }
    }

    async fn server_with_cache(
        addr: SocketAddr,
        cfg: &KvRpcConfig,
        source: WatermarkSource,
    ) -> KvRpcServer {
        KvRpcServer::new_local_with_config(
            addr.to_string(),
            "test".into(),
            ChainIdentifier::default(),
            None,
            cfg.read_cache(),
            cfg.ledger_history(),
            cfg.request_bigtable_concurrency(),
            cfg.monotonic_read_wait_timeout(),
            cfg.stages(),
            source,
            cfg.alpha_features(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn dropping_the_last_server_stops_the_watermark_poller() {
        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.unwrap();
        let gate = mock.pause_next_read_rows(None).await;
        let server =
            server_with_cache(addr, &KvRpcConfig::default(), WatermarkSource::Bigtable).await;
        let peer = server.clone();
        let mut updates = server.cache.subscribe();
        drop(server);
        timeout(WAIT, gate.wait_for_arrival()).await.unwrap();
        drop(peer);
        assert!(
            timeout(WAIT, updates.changed())
                .await
                .expect("poller retained the server")
                .is_err()
        );
        timeout(WAIT, gate.wait_for_drop()).await.unwrap();
    }

    #[tokio::test]
    async fn only_progress_cache_keeps_bigtable_watermarks_monotonic() {
        for (capacity_bytes, consistent_reads, expected) in
            [(0, true, 19), (1024, false, 19), (1024, true, 20)]
        {
            let mock = MockBigtableServer::new();
            let (addr, _mock_server) = mock.start().await.unwrap();
            let mut client = BigTableClient::new_local(addr.to_string(), "test".into())
                .await
                .unwrap();
            let cfg = KvRpcConfig {
                bigtable_read_cache: Some(ReadCacheConfig {
                    capacity_bytes,
                    consistent_reads,
                }),
                ..Default::default()
            };
            let server = server_with_cache(addr, &cfg, WatermarkSource::Bigtable).await;
            seed_watermarks(&mut client, &server.served_pipelines, |_| 20).await;
            wait_for_served_checkpoint(&server, 20).await;

            // Advance another pipeline last so we can wait for a refresh that saw both writes.
            for (pipeline, checkpoint) in [(OBJECTS_PIPELINE, 19), (SYSTEM_PACKAGES_PIPELINE, 21)] {
                mock.insert_row(
                    watermarks::NAME,
                    Bytes::from(watermarks::encode_key(pipeline)),
                    [
                        (watermarks::col::CHECKPOINT_HI, u64_be(checkpoint)),
                        (watermarks::col::TIMESTAMP_MS_HI, u64_be(checkpoint * 1_000)),
                    ],
                )
                .await;
            }
            let mut updates = server.cache.subscribe();
            timeout(
                WAIT,
                updates.wait_for(|served| {
                    served
                        .as_ref()
                        .and_then(|s| s.sample(SYSTEM_PACKAGES_PIPELINE))
                        .is_some_and(|sample| sample.checkpoint_hi_inclusive == 21)
                }),
            )
            .await
            .expect("system packages watermark never advanced")
            .unwrap();
            let info = get_service_info(&server).await.unwrap();
            assert_eq!(info.checkpoint_height, Some(expected), "{cfg:?}");
            assert_eq!(
                info.timestamp,
                Some(timestamp_ms_to_proto(expected * 1_000))
            );
        }
    }

    #[tokio::test]
    async fn only_consistent_routing_allows_progress_dependent_reuse() {
        use crate::v2::test_utils::insert_epoch_protocol_version;
        use crate::v2::test_utils::two_transaction_object_checkpoint;
        use sui_indexer_alt_framework_store_traits::CommitterWatermark;
        use sui_kvstore::EPOCH_END_PIPELINE;
        use sui_kvstore::tables::epochs;
        use sui_kvstore::testing::insert_checkpoint_rows;

        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.unwrap();
        let checkpoint = two_transaction_object_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        insert_epoch_protocol_version(&mock, 0, 1).await;
        for (toml, checkpoint_reads, progress_reads) in [
            ("", 2, 2),
            (
                "[bigtable-read-cache]\ncapacity-bytes = 0\nconsistent-reads = true",
                2,
                2,
            ),
            ("[bigtable-read-cache]\ncapacity-bytes = 1048576", 1, 2),
            (
                "[bigtable-read-cache]\ncapacity-bytes = 1048576\nconsistent-reads = true",
                1,
                1,
            ),
        ] {
            let cfg: KvRpcConfig = toml::from_str(toml).unwrap();
            cfg.validate().unwrap();
            let server =
                server_with_cache(addr, &cfg, WatermarkSource::IndexerStreams(vec![])).await;
            let publish = |end| {
                let samples = server
                    .served_pipelines
                    .watermarks(|name| {
                        let checkpoint = if name == EPOCH_END_PIPELINE { end } else { 10 };
                        Some(CommitterWatermark {
                            checkpoint_hi_inclusive: checkpoint,
                            tx_hi: checkpoint * 5,
                            ..Default::default()
                        })
                    })
                    .unwrap();
                server.publish_watermarks(samples);
            };
            publish(10);
            mock.clear_read_rows_calls().await;
            let missing =
                || {
                    server.get_checkpoint(server.admitted_request(
                        sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest::default(),
                    ))
                };
            let held = mock.pause_next_read_rows(None).await;
            let mut miss = missing();
            tokio::select! {
                _ = held.wait_for_arrival() => (),
                _ = &mut miss => panic!("missing checkpoint bypassed the gate"),
            }
            let mut concurrent = missing();
            assert!(futures::poll!(&mut concurrent).is_pending());
            held.release();
            assert_eq!(miss.await.unwrap_err().code(), tonic::Code::NotFound);
            assert_eq!(concurrent.await.unwrap_err().code(), tonic::Code::NotFound);
            assert_eq!(mock.read_rows_calls().await.len(), progress_reads, "{toml}");
            mock.clear_read_rows_calls().await;
            for _ in 0..2 {
                let client = server.limited_client("GetCheckpoint", None);
                let rows = client
                    .get_checkpoints_filtered(
                        &[checkpoint.summary.sequence_number],
                        Some(&[checkpoints::col::SUMMARY]),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    rows[0].summary.as_ref().unwrap().sequence_number,
                    checkpoint.summary.sequence_number
                );
                let client = server.limited_client("GetEpoch", None);
                let rows = client
                    .get_epochs_filtered(
                        &[0],
                        Some(&[epochs::col::EPOCH, epochs::col::PROTOCOL_VERSION]),
                    )
                    .await
                    .unwrap();
                assert_eq!(rows[0].protocol_version, Some(1));
            }
            let calls = mock.read_rows_calls().await;
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.table == checkpoints::NAME)
                    .count(),
                checkpoint_reads,
                "{toml}"
            );
            assert_eq!(
                calls.iter().filter(|c| c.table == epochs::NAME).count(),
                progress_reads,
                "{toml}"
            );

            // The method's lowest checkpoint stays fixed. A change to one epoch writer alone
            // still requires a fresh read through every clone of the process cache.
            publish(11);
            mock.clear_read_rows_calls().await;
            let client = server.limited_client("GetEpoch", None);
            client
                .get_epochs_filtered(
                    &[0],
                    Some(&[epochs::col::EPOCH, epochs::col::PROTOCOL_VERSION]),
                )
                .await
                .unwrap();
            assert_eq!(mock.read_rows_calls().await.len(), 1, "{toml}");
        }
    }

    /// The checkpoint, epoch and timestamps a response's `metadata` reports it was served at.
    fn served_at(metadata: &MetadataMap) -> Option<(u64, u64, u64, String)> {
        let header = |name| Some(metadata.get(name)?.to_str().unwrap().to_owned());
        Some((
            header(X_SUI_CHECKPOINT_HEIGHT)?.parse().unwrap(),
            header(X_SUI_EPOCH)?.parse().unwrap(),
            header(X_SUI_TIMESTAMP_MS)?.parse().unwrap(),
            header(X_SUI_TIMESTAMP)?,
        ))
    }

    /// Every response to an admitted request reports the checkpoint its method was served at,
    /// over gRPC, unary and streamed, answer or handler error, with the floor header or without.
    /// A refusal for the floor reports no height in its headers.
    #[tokio::test]
    async fn responses_carry_the_height_their_method_was_served_at() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock BigTable");
        let mut client = BigTableClient::new_local(bigtable.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");
        // The event bitmap lags, so `GetServiceInfo`, which reads every pipeline, is served at 20,
        // and `GetObject` and `ListCheckpoints`, which do not read it, at 25.
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        seed_watermarks(&mut client, &served, |pipeline| {
            if pipeline == EVENT_BITMAP_INDEX_V2_PIPELINE {
                20
            } else {
                25
            }
        })
        .await;
        let server = start_v2_server(bigtable, AlphaFeatures::default()).await;
        timeout(WAIT, server.cache.subscribe().wait_for(Option::is_some))
            .await
            .expect("service info never refreshed")
            .expect("service info sender dropped");
        let address = local_address();
        let _service = server
            .start_service(address, ServerConfig::default())
            .await
            .expect("start kv-rpc server");
        let mut ledger = LedgerServiceClient::connect(format!("http://{address}"))
            .await
            .expect("connect to kv-rpc");

        let at = |checkpoint: u64| {
            Some((
                checkpoint,
                0,
                checkpoint * 1_000,
                timestamp_ms_to_proto(checkpoint * 1_000).to_string(),
            ))
        };
        fn with_floor<T>(message: T, floor: Option<u64>) -> tonic::Request<T> {
            let mut request = tonic::Request::new(message);
            if let Some(floor) = floor {
                request
                    .metadata_mut()
                    .insert(X_SUI_MIN_CHECKPOINT, floor.into());
            }
            request
        }

        for floor in [None, Some(20)] {
            let info = ledger
                .get_service_info(with_floor(GetServiceInfoRequest::default(), floor))
                .await
                .unwrap();
            assert_eq!(served_at(info.metadata()), at(20), "floor {floor:?}");
            assert_eq!(info.get_ref().checkpoint_height, Some(20));

            let mut request = GetObjectRequest::default();
            request.object_id = Some(ObjectID::random().to_canonical_string(true));
            let not_found = ledger
                .get_object(with_floor(request, floor))
                .await
                .unwrap_err();
            assert_eq!(not_found.code(), tonic::Code::NotFound);
            assert_eq!(served_at(not_found.metadata()), at(25), "floor {floor:?}");

            let checkpoints = ledger
                .list_checkpoints(with_floor(ListCheckpointsRequest::default(), floor))
                .await
                .unwrap();
            assert_eq!(served_at(checkpoints.metadata()), at(25), "floor {floor:?}");
        }

        let refused = ledger
            .get_service_info(with_floor(GetServiceInfoRequest::default(), Some(21)))
            .await
            .unwrap_err();
        assert_eq!(refused.code(), tonic::Code::Unavailable);
        assert!(refused.metadata().get(X_SUI_CHECKPOINT_HEIGHT).is_none());
    }
}
