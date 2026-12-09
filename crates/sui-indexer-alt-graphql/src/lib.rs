// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::any::Any;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use api::types::address::IAddressable;
use api::types::move_datatype::IMoveDatatype;
use api::types::move_object::IMoveObject;
use api::types::object::IObject;
use async_graphql::ObjectType;
use async_graphql::Schema;
use async_graphql::SchemaBuilder;
use async_graphql::SubscriptionType;
use async_graphql::extensions::ExtensionFactory;
use async_graphql::extensions::Tracing;
use async_graphql_axum::GraphQLRequest;
use async_graphql_axum::GraphQLResponse;
use axum::Extension;
use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::Method;
use axum::response::Html;
use axum::response::IntoResponse;
use axum::routing::MethodRouter;
use axum::routing::get;
use axum::routing::post;
use axum_extra::TypedHeader;
use config::LoggingConfig;
use config::RpcConfig;
use extensions::query_limits::QueryDepth;
use extensions::query_limits::QueryLimitsChecker;
use extensions::query_limits::rich;
use extensions::query_limits::show_usage::ShowUsage;
use extensions::timeout::Timeout;
use futures::StreamExt;
use headers::ContentLength;
use health::DbProbe;
use prometheus::Registry;
use sui_futures::service::Service;
use sui_indexer_alt_reader::consistent_reader::ConsistentReader;
use sui_indexer_alt_reader::consistent_reader::ConsistentReaderArgs;
use sui_indexer_alt_reader::fullnode_client::FullnodeArgs;
use sui_indexer_alt_reader::fullnode_client::FullnodeClient;
use sui_indexer_alt_reader::fullnode_client::X_SUI_CLIENT_PROTOCOL_VERSION;
use sui_indexer_alt_reader::kv_loader::KvArgs;
use sui_indexer_alt_reader::kv_loader::KvLoader;
use sui_indexer_alt_reader::monotonic_read::CheckpointFloor;
use sui_indexer_alt_reader::package_resolver::GrpcPackageStore;
use sui_indexer_alt_reader::package_resolver::PackageCache;
use sui_indexer_alt_reader::pg_reader::PgReader;
use sui_indexer_alt_reader::pg_reader::db::DbArgs;
use sui_indexer_alt_reader::system_package_task::SystemPackageTask;
use sui_indexer_alt_reader::system_package_task::SystemPackageTaskArgs;
use sui_rpc::client::HeadersInterceptor;
use task::chain_identifier;
use task::streaming::CheckpointStreamTask;
use task::streaming::StreamedCacheEvictionTask;
use task::streaming::StreamedCaches;
use task::streaming::StreamedObjectStore;
use task::streaming::StreamedTransactionStore;
use task::streaming::StreamingPackageStore;
use task::streaming::SubscriberLimit;
use task::streaming::SubscriptionBroadcast;
use task::streaming::SubscriptionReadiness;
use task::watermark::WatermarkTask;
use task::watermark::WatermarksLock;
use throttle::Throttle;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tonic::metadata::MetadataValue;
use tower_http::catch_panic;
use tower_http::cors;
use tracing::info;
use url::Url;

use crate::api::mutation::Mutation;
use crate::api::query::Query;
use crate::api::subscription::Subscription;
use crate::error::PanicHandler;
use crate::extensions::logging::LoggedSubscription;
use crate::extensions::logging::Logging;
use crate::extensions::logging::REQUEST_ID_HEADER;
use crate::extensions::logging::REQUEST_ID_HEADER_NAME;
use crate::extensions::logging::Session;
use crate::extensions::logging::SubscriptionLog;
use crate::metrics::RpcMetrics;
use crate::metrics::SubscriptionMetrics;
use crate::middleware::client_protocol_version::ClientProtocolVersion;
use crate::middleware::version::Version;

const GRAPHQL_PATH: &str = "/graphql";
const GRAPHQL_SUBSCRIPTIONS_PATH: &str = "/graphql/subscriptions";
const HEALTH_PATH: &str = "/graphql/health";

mod api;
pub use crate::api::scalars::cursor::JsonCursor;
pub use crate::api::types::checkpoint::CCheckpoint;
pub use crate::api::types::checkpoint::CheckpointToken;
pub use crate::api::types::event::CEvent;
pub use crate::api::types::ledger_cursor::Point;
pub use crate::api::types::transaction::CTransaction;
pub mod args;
pub mod config;
mod error;
pub mod extensions;
mod health;
mod intersect;
mod metrics;
mod middleware;
mod pagination;
mod scope;
mod task;
mod throttle;

#[derive(clap::Args, Clone, Debug)]
pub struct RpcArgs {
    /// Address to accept incoming RPC connections on.
    #[clap(long, default_value_t = Self::default().rpc_listen_address)]
    pub rpc_listen_address: SocketAddr,

    /// Do not expose the GraphiQL IDE.
    #[clap(long, default_value_t = Self::default().no_ide)]
    pub no_ide: bool,
}

/// This type is responsible for the set-up and lifecycle of all services related to a GraphQL RPC
/// service (the RPC service, online IDE, health checks etc). It is agnostic to the schema
/// being served (which must be provided to `run`).
pub struct RpcService<Q, M, S> {
    /// Address to accept incoming RPC connections on.
    rpc_listen_address: SocketAddr,

    /// Whether to expose GraphiQL IDE on GET requests
    with_ide: bool,

    /// The version string to report with each response, as an HTTP header.
    version: &'static str,

    /// The axum router that will handle incoming requests.
    router: Router,

    /// The GraphQL schema this service will serve.
    schema: SchemaBuilder<Q, M, S>,

    /// Metrics for the RPC service.
    metrics: Arc<RpcMetrics>,
}

impl<Q, M, S> RpcService<Q, M, S>
where
    Q: ObjectType + 'static,
    M: ObjectType + 'static,
    S: SubscriptionType + 'static,
{
    pub fn new(
        args: RpcArgs,
        version: &'static str,
        schema: SchemaBuilder<Q, M, S>,
        registry: &Registry,
    ) -> Self {
        let RpcArgs {
            rpc_listen_address,
            no_ide,
        } = args;

        let metrics = RpcMetrics::new(registry);
        let router = Router::new();

        // The logging extension should be outermost so that it can surround all other extensions.
        let schema = schema
            .extension(Logging(metrics.clone()))
            .extension(Tracing);

        Self {
            rpc_listen_address,
            with_ide: !no_ide,
            version,
            router,
            schema,
            metrics,
        }
    }

    /// Return a copy of the metrics.
    pub fn metrics(&self) -> Arc<RpcMetrics> {
        self.metrics.clone()
    }

    /// Add a handler to the axum router.
    pub fn route(self, path: &str, router: MethodRouter) -> Self {
        let router = self.router.route(path, router);
        Self { router, ..self }
    }

    /// Add an extension as a layer to the axum router.
    pub fn layer<T>(self, layer: T) -> Self
    where
        T: Clone + Send + Sync + 'static,
    {
        let router = self.router.layer(Extension(layer));
        Self { router, ..self }
    }

    /// Add an extension to the GraphQL schema.
    pub fn extension(self, ext: impl ExtensionFactory) -> Self {
        let schema = self.schema.extension(ext);
        Self { schema, ..self }
    }

    /// Add data to the GraphQL schema that can be accessed from the Context from any request.
    pub fn data<D: Any + Send + Sync>(self, data: D) -> Self {
        let schema = self.schema.data(data);
        Self { schema, ..self }
    }

    /// Run the RPC service. This binds the listener and exposes handlers for the RPC service and IDE
    /// (if enabled).
    pub async fn run(self) -> anyhow::Result<Service>
    where
        Q: ObjectType + 'static,
        M: ObjectType + 'static,
        S: SubscriptionType + 'static,
    {
        let Self {
            rpc_listen_address,
            with_ide,
            version,
            mut router,
            schema,
            metrics,
        } = self;

        if with_ide {
            info!("Starting GraphiQL IDE at 'http://{rpc_listen_address}{GRAPHQL_PATH}'");
        } else {
            info!("Skipping GraphiQL IDE setup");
        }

        router = router
            .layer(Extension(IdeEnabled(with_ide)))
            .layer(Extension(schema.finish()))
            .layer(axum::middleware::from_fn_with_state(
                Version(version),
                middleware::version::set_version,
            ))
            .layer(
                cors::CorsLayer::new()
                    .allow_methods([Method::POST])
                    .allow_origin(cors::Any)
                    .allow_headers(cors::Any),
            )
            .layer(catch_panic::CatchPanicLayer::custom(PanicHandler::new(
                metrics,
            )));

        info!("Starting GraphQL service on {rpc_listen_address}");
        let listener = TcpListener::bind(rpc_listen_address)
            .await
            .context("Failed to bind GraphQL to listen address")?;

        let (stx, srx) = oneshot::channel::<()>();
        Ok(Service::new()
            .with_shutdown_signal(async move {
                let _ = stx.send(());
            })
            .spawn(async move {
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = srx.await;
                    info!("Shutdown received, shutting down GraphQL service");
                })
                .await
                .context("Failed to start GraphQL service")
            }))
    }
}

impl Default for RpcArgs {
    fn default() -> Self {
        Self {
            rpc_listen_address: "0.0.0.0:7000".parse().unwrap(),
            no_ide: false,
        }
    }
}

/// The GraphQL schema this service will serve, without any extensions or context added.
pub fn schema() -> SchemaBuilder<Query, Mutation, Subscription> {
    Schema::build(Query::default(), Mutation, Subscription)
        .register_output_type::<IAddressable>()
        .register_output_type::<IMoveDatatype>()
        .register_output_type::<IMoveObject>()
        .register_output_type::<IObject>()
}

/// Whether the GraphiQL IDE is enabled on this instance.
#[derive(Clone, Copy)]
struct IdeEnabled(bool);

/// Whether subscriptions are enabled on this instance (i.e., `--checkpoint-stream-url` was set).
#[derive(Clone, Copy)]
struct SubscriptionsEnabled(bool);

/// Per-subscriber delivery throttle settings surfaced to the subscription handler: the rate in
/// output nodes per second (`0` disables pacing) and the metric each payload's pacing delay is
/// observed into.
#[derive(Clone)]
struct SubscriptionThrottle {
    nodes_per_second: u32,
    delay_metric: prometheus::Histogram,
}

/// Set-up and run the RPC service, using the provided arguments (expected to be extracted from the
/// command-line).
///
/// Access to most reads is controlled by the `database_url` -- if it is `None`, those reads will
/// not work. KV point-lookups require a Ledger gRPC service, configured via `kv_args`.
///
/// `version` is the version string reported in response headers by the service as part of every
/// request.
///
/// The service may spin up auxiliary services (such as the system package task) to support itself,
/// and will clean these up on shutdown as well.
pub async fn start_rpc(
    database_url: Option<Url>,
    fullnode_args: FullnodeArgs,
    db_args: DbArgs,
    kv_args: KvArgs,
    consistent_reader_args: ConsistentReaderArgs,
    args: RpcArgs,
    system_package_task_args: SystemPackageTaskArgs,
    subscription_args: args::SubscriptionArgs,
    version: &'static str,
    config: RpcConfig,
    pg_pipelines: Vec<String>,
    registry: &Registry,
) -> anyhow::Result<Service> {
    let schema = schema()
        .subscription_resolution_concurrency(config.subscription.max_concurrent_resolutions);
    let rpc = RpcService::new(args, version, schema, registry);
    let metrics = rpc.metrics();

    // Create gRPC full node client wrapper. If left unconfigured, the client will not be stored in
    // the schema data, and resolvers that depend on it return `FeatureUnavailable`.
    let fullnode_client = FullnodeClient::new(Some("graphql_fullnode"), fullnode_args, registry)
        .await
        .context("Failed to create fullnode gRPC client")?;

    let consistent_reader =
        ConsistentReader::new(Some("graphql_consistent"), consistent_reader_args, registry).await?;

    // The highest ledger checkpoint the watermark task has published. The ledger reader stamps it
    // on its requests, so a load-balanced kv-rpc replica never answers from an older view than
    // the one the rest of GraphQL is working from.
    let ledger_grpc_floor = CheckpointFloor::default();

    let ledger_grpc_reader = kv_args
        .ledger_grpc_reader(
            Some("graphql_ledger_grpc"),
            registry,
            Some(config.limits.max_batch_get_transactions as usize),
            Some(config.limits.max_batch_get_objects as usize),
            config.limits.ledger_grpc_num_connections,
            Some(ledger_grpc_floor.clone()),
        )
        .await?
        .context("--ledger-grpc-url must be configured")?;

    let pg_reader =
        PgReader::new(Some("graphql_db"), database_url.clone(), db_args, registry).await?;

    let pg_loader = Arc::new(pg_reader.as_data_loader());

    let kv_loader = KvLoader::new(ledger_grpc_reader.clone());

    // Package resolution reads packages from the ledger gRPC service (kv-rpc or fullnode).
    let package_store = Arc::new(PackageCache::new(GrpcPackageStore::new(
        &ledger_grpc_reader,
    )));

    let system_package_task = SystemPackageTask::new(
        system_package_task_args,
        ledger_grpc_reader.clone(),
        ledger_grpc_floor.clone(),
        package_store.clone(),
    );

    // Fetch and cache the chain identifier from the database.
    let (chain_identifier, s_chain_id) = chain_identifier::task(
        pg_reader.clone(),
        config.watermark.watermark_polling_interval,
    );

    let watermark_task = WatermarkTask::new(
        config.watermark,
        pg_pipelines,
        pg_reader.clone(),
        Some(ledger_grpc_reader.clone()),
        consistent_reader.clone(),
        ledger_grpc_floor,
        metrics.clone(),
    );

    let subscription_metrics = Arc::new(SubscriptionMetrics::new(registry));

    let streaming_setup = match subscription_args.checkpoint_stream_url {
        Some(uri) => {
            let streaming_packages = Arc::new(StreamingPackageStore::new(package_store.clone()));
            let streaming_transactions = Arc::new(StreamedTransactionStore::new());
            let streaming_objects = Arc::new(StreamedObjectStore::new());
            let readiness = SubscriptionReadiness::new(watermark_task.watermarks_rx());
            let (stream_task, broadcaster) = CheckpointStreamTask::new(
                uri,
                &config.subscription,
                streaming_packages.clone(),
                streaming_transactions.clone(),
                streaming_objects.clone(),
                readiness.clone(),
                ledger_grpc_reader.clone(),
                watermark_task.watermarks_rx(),
                subscription_metrics.clone(),
            );
            let caches = Arc::new(StreamedCaches::new(
                streaming_packages,
                streaming_transactions,
                streaming_objects,
            ));
            // One task flushes every streamed cache once its backing index catches up.
            let eviction_task = StreamedCacheEvictionTask::new(
                caches.to_evictable(),
                watermark_task.watermarks(),
                Duration::from_millis(config.subscription.package_eviction_interval_ms),
            );
            Some((stream_task, broadcaster, eviction_task, caches, readiness))
        }
        None => None,
    };

    let throttle_delay_metric = subscription_metrics.subscriber_throttle_delay.clone();
    let mut rpc = rpc
        .route(GRAPHQL_PATH, post(graphql).get(graphiql))
        .route(GRAPHQL_SUBSCRIPTIONS_PATH, post(graphql_subscriptions))
        .route(HEALTH_PATH, get(health::check))
        .layer(watermark_task.watermarks())
        .layer(config.health)
        .layer(config.logging)
        .layer(DbProbe(database_url))
        .extension(Timeout::new(config.limits.timeouts()))
        .extension(QueryLimitsChecker::new(
            config.limits.query_limits(),
            metrics,
        ))
        .data(config.limits.pagination())
        .data(config.limits)
        .data(config.name_service)
        .data(config.zklogin)
        .data(chain_identifier)
        .data(pg_reader)
        .data(consistent_reader)
        .data(pg_loader)
        .data(ledger_grpc_reader)
        .data(package_store)
        // Each request gets its own `KvLoader` handle, created from this one.
        .layer(kv_loader);

    if let Some(fullnode_client) = fullnode_client {
        rpc = rpc.layer(fullnode_client);
    }

    let subscriptions_enabled = streaming_setup.is_some();
    rpc = rpc.layer(SubscriptionsEnabled(subscriptions_enabled));
    rpc = rpc.layer(SubscriptionThrottle {
        nodes_per_second: config
            .subscription
            .per_subscriber_max_output_nodes_per_second,
        delay_metric: throttle_delay_metric,
    });

    // The transaction subscription backfill waits on pipeline watermarks to gate delivery, so it
    // needs a live view of them. Captured before the watermark task is consumed by `run()`.
    let subscription_watermarks_rx = watermark_task.watermarks_rx();

    let s_system_package_task = system_package_task.run();
    let s_watermark = watermark_task.run();

    // Spawn the streaming tasks and wait for subscriptions to be ready before
    // binding the listener, so the schema is only advertised once `ledger_grpc`
    // has caught up to the first streamed checkpoint.
    let streaming_handles = if let Some((
        stream_task,
        _broadcaster,
        eviction_task,
        caches,
        readiness,
    )) = streaming_setup
    {
        let max_subscribers = config.subscription.max_subscribers;
        rpc = rpc.data(caches).data(config.subscription);
        let s_stream = stream_task.run();
        let s_eviction = eviction_task.run();
        readiness.wait_for_ready().await?;
        // The broadcast handle is only consumed by the subscription resolvers.
        {
            // `first_live_checkpoint` is the first checkpoint the live upstream stream
            // broadcast, recorded as readiness fires.
            let first_live_checkpoint = readiness
                .first_live_checkpoint()
                .expect("first_live_checkpoint is set before wait_for_ready returns Ok");
            let subscription_broadcast = Arc::new(SubscriptionBroadcast::new(
                _broadcaster,
                first_live_checkpoint,
                subscription_metrics.clone(),
            ));
            rpc = rpc
                .data(subscription_broadcast)
                .data(subscription_watermarks_rx)
                .data(SubscriberLimit::new(max_subscribers));
        }
        Some((s_stream, s_eviction))
    } else {
        None
    };

    let s_rpc = rpc.run().await?;

    let mut service = s_rpc
        .attach(s_chain_id)
        .attach(s_system_package_task)
        .attach(s_watermark);

    if let Some((s_stream, s_eviction)) = streaming_handles {
        service = service.attach(s_stream).attach(s_eviction);
    }

    Ok(service)
}

/// Handler for RPC requests (POST requests making GraphQL queries).
async fn graphql(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(schema): Extension<Schema<Query, Mutation, Subscription>>,
    Extension(watermark): Extension<WatermarksLock>,
    Extension(logging): Extension<LoggingConfig>,
    TypedHeader(content_length): TypedHeader<ContentLength>,
    show_usage: Option<TypedHeader<ShowUsage>>,
    client_protocol_version: Option<TypedHeader<ClientProtocolVersion>>,
    headers: axum::http::HeaderMap,
    fullnode_client: Option<Extension<FullnodeClient>>,
    kv_loader: Option<Extension<KvLoader>>,
    request: GraphQLRequest,
) -> GraphQLResponse {
    let session = Session::from_http_request(addr, &headers, &logging);
    let mut request = request
        .into_inner()
        .data(content_length)
        .data(watermark.read().await.clone())
        .data(rich::Meter::default());

    if let Some(TypedHeader(show_usage)) = show_usage {
        request = request.data(show_usage);
    }

    let request = with_upstream_clients(
        request,
        &session,
        client_protocol_version,
        fullnode_client,
        kv_loader,
    )
    .data(session);
    schema.execute(request).await.into()
}

/// Add the clients that `request` uses to call the fullnode and the ledger service to its data.
///
/// The fullnode client and the ledger reader send the request id on every call they make, so the
/// fullnode and kv-rpc can attribute those calls to this request. The fullnode client also sends
/// the caller's protocol version. The ledger reader does not, because GraphQL decodes its responses
/// itself. Request data shadows the schema-level `LedgerGrpcReader`, and keeps these headers
/// isolated from other requests. The `KvLoader` handle batches its loads with other requests'
/// loads, so those batched calls carry no request id; the handle counts the keys this request asks
/// for in `session`.
fn with_upstream_clients(
    mut request: async_graphql::Request,
    session: &Session,
    client_protocol_version: Option<TypedHeader<ClientProtocolVersion>>,
    fullnode_client: Option<Extension<FullnodeClient>>,
    kv_loader: Option<Extension<KvLoader>>,
) -> async_graphql::Request {
    // `Client::with_headers` replaces a client's headers, so each client gets one interceptor with
    // every header it forwards.
    let mut ledger_headers = HeadersInterceptor::new();
    ledger_headers.headers_mut().insert(
        REQUEST_ID_HEADER_NAME,
        MetadataValue::try_from(session.uuid.to_string())
            .expect("a UUID's string form is valid metadata"),
    );

    if let Some(Extension(client)) = fullnode_client {
        let mut fullnode_headers = ledger_headers.clone();
        if let Some(version) = client_protocol_version
            .and_then(|TypedHeader(version)| MetadataValue::try_from(version.0.as_bytes()).ok())
        {
            fullnode_headers
                .headers_mut()
                .insert(X_SUI_CLIENT_PROTOCOL_VERSION, version);
        }
        request = request.data(client.with_headers(fullnode_headers));
    }

    if let Some(Extension(kv_loader)) = kv_loader {
        let reader = kv_loader.reader().clone().with_headers(ledger_headers);
        request = request
            .data(kv_loader.for_request(reader.clone(), session.kv_load_counts.clone()))
            .data(reader);
    }

    request
}

/// Handler for GET requests on the GraphQL path. Serves the GraphiQL IDE when enabled,
/// otherwise responds 404. Subscriptions are served separately over SSE at
/// `GRAPHQL_SUBSCRIPTIONS_PATH`.
async fn graphiql(
    Extension(IdeEnabled(ide_enabled)): Extension<IdeEnabled>,
) -> axum::response::Response {
    if !ide_enabled {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }

    Html(
        include_str!("../assets/graphiql.html")
            .replace("__GRAPHQL_PATH__", GRAPHQL_PATH)
            .replace("__GRAPHQL_SUBSCRIPTIONS_PATH__", GRAPHQL_SUBSCRIPTIONS_PATH),
    )
    .into_response()
}

async fn graphql_subscriptions(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(schema): Extension<Schema<Query, Mutation, Subscription>>,
    Extension(SubscriptionsEnabled(subscriptions_enabled)): Extension<SubscriptionsEnabled>,
    Extension(throttle_cfg): Extension<SubscriptionThrottle>,
    Extension(watermark): Extension<WatermarksLock>,
    Extension(logging): Extension<LoggingConfig>,
    client_protocol_version: Option<TypedHeader<ClientProtocolVersion>>,
    headers: axum::http::HeaderMap,
    fullnode_client: Option<Extension<FullnodeClient>>,
    kv_loader: Option<Extension<KvLoader>>,
    request: GraphQLRequest,
) -> axum::response::Response {
    if !subscriptions_enabled {
        return (
            axum::http::StatusCode::NOT_FOUND,
            "Subscriptions are not enabled on this instance.",
        )
            .into_response();
    }

    // Subscriptions do not run the logging extension's `request` hook, which logs queries and
    // sets their request id response header, so this handler does both.
    let session = Session::from_http_request(addr, &headers, &logging);
    let request_id = axum::http::HeaderValue::try_from(session.uuid.to_string())
        .expect("a UUID's string form is a valid header value");

    let watermarks = watermark.read().await.clone();
    // Query depth is computed once by the query-limits extension during validation and stashed here,
    // so the throttle can add its depth surcharge to each payload's cost.
    let query_depth = QueryDepth::default();
    let throttle = Throttle::new(throttle_cfg.nodes_per_second, throttle_cfg.delay_metric);
    let req = request
        .into_inner()
        .data(watermarks)
        .data(rich::Meter::default())
        .data(query_depth.clone());

    let req = with_upstream_clients(
        req,
        &session,
        client_protocol_version,
        fullnode_client,
        kv_loader,
    )
    .data(session.clone());
    let log = SubscriptionLog::start(session);

    // Pace delivery per subscriber, then serialize each payload into an SSE event.
    let stream = throttle
        .wrap(schema.execute_stream(req), query_depth)
        .map(|response| {
            let payload = serde_json::to_string(&response).unwrap_or_else(|_| "null".into());
            Ok::<_, std::convert::Infallible>(
                axum::response::sse::Event::default()
                    .event("next")
                    .data(payload),
            )
        });

    let mut response = axum::response::sse::Sse::new(LoggedSubscription::new(stream, log))
        .keep_alive(
            axum::response::sse::KeepAlive::default()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response();
    response.headers_mut().insert(REQUEST_ID_HEADER, request_id);
    response
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    use async_graphql::EmptyMutation;
    use async_graphql::EmptySubscription;
    use async_graphql::Object;
    use async_graphql::SDLExportOptions;
    use async_graphql::Schema;
    use async_graphql_axum::GraphQLRequest;
    use async_graphql_axum::GraphQLResponse;
    use axum::routing::post;
    use fastcrypto::encoding::Base64;
    use fastcrypto::encoding::Encoding;
    use insta::assert_snapshot;
    use prometheus::Histogram;
    use prometheus::HistogramOpts;
    use reqwest::Client;
    use serde_json::Value;
    use serde_json::json;
    use sui_indexer_alt_reader::ledger_grpc_reader::LedgerGrpcArgs;
    use sui_indexer_alt_reader::ledger_grpc_reader::LedgerGrpcReader;
    use sui_indexer_alt_reader::ledger_grpc_reader::MAX_BATCH_GET_OBJECTS;
    use sui_indexer_alt_reader::ledger_grpc_reader::MAX_BATCH_GET_TRANSACTIONS;
    use sui_pg_db::temp::get_available_port;
    use sui_types::base_types::SuiAddress;
    use sui_types::transaction::ProgrammableTransaction;
    use sui_types::transaction::TransactionData;
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;

    use crate::config::Limits;
    use crate::error::code;
    use crate::extensions::logging::Session;

    use super::*;

    /// A GraphQL service whose fullnode client and ledger reader both call a fake gRPC upstream.
    /// The upstream records the headers of each call it receives and fails the call.
    struct RecordingUpstream {
        address: SocketAddr,
        received: mpsc::Receiver<axum::http::HeaderMap>,
        upstream_task: JoinHandle<()>,
        _service: Service,
    }

    /// The parts of a GraphQL response that these tests inspect.
    struct RecordedResponse {
        request_id: String,
        body: Value,
    }

    impl RecordingUpstream {
        async fn start() -> Self {
            let (sent, received) = mpsc::channel(1);
            let upstream = Router::new().fallback(move |headers: axum::http::HeaderMap| {
                let sent = sent.clone();
                async move {
                    sent.send(headers).await.unwrap();
                    // Stop before response decoding: these tests only need the outgoing metadata.
                    [
                        ("content-type", "application/grpc"),
                        ("grpc-status", "3"),
                        ("grpc-message", "metadata-recorded"),
                    ]
                }
            });
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let upstream_url = format!("http://{}", listener.local_addr().unwrap());
            let upstream_task = tokio::spawn(async move {
                axum::serve(listener, upstream).await.unwrap();
            });

            let registry = Registry::new();
            let fullnode = FullnodeClient::new(
                None,
                FullnodeArgs::new(upstream_url.parse().unwrap()),
                &registry,
            )
            .await
            .unwrap()
            .unwrap();
            let reader = LedgerGrpcReader::new(
                upstream_url.parse().unwrap(),
                LedgerGrpcArgs::default(),
                None,
                &registry,
                MAX_BATCH_GET_TRANSACTIONS,
                MAX_BATCH_GET_OBJECTS,
                None,
            )
            .await
            .unwrap();
            let package_store = Arc::new(PackageCache::new(GrpcPackageStore::new(&reader)));

            let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), get_available_port());
            let watermarks: WatermarksLock = Default::default();
            let service = RpcService::new(
                RpcArgs {
                    rpc_listen_address: address,
                    no_ide: true,
                },
                "test",
                schema(),
                &registry,
            )
            .route(GRAPHQL_PATH, post(super::graphql))
            .route(
                GRAPHQL_SUBSCRIPTIONS_PATH,
                post(super::graphql_subscriptions),
            )
            .layer(fullnode)
            .layer(KvLoader::new(reader.clone()))
            .layer(watermarks)
            .layer(LoggingConfig::default())
            .layer(SubscriptionsEnabled(true))
            .layer(SubscriptionThrottle {
                nodes_per_second: 0,
                delay_metric: Histogram::with_opts(HistogramOpts::new("delay", "delay")).unwrap(),
            })
            .data(Limits::default())
            .data(package_store)
            .data(reader)
            .run()
            .await
            .unwrap();

            Self {
                address,
                received,
                upstream_task,
                _service: service,
            }
        }

        /// Send `query` to the GraphQL endpoint at `path`, forwarding `version` as the client
        /// protocol version if it is set. A response from the subscriptions endpoint must hold
        /// exactly one payload.
        async fn send(&self, path: &str, query: &str, version: Option<&str>) -> RecordedResponse {
            let mut request = Client::new()
                .post(format!("http://{}{path}", self.address))
                .header("authorization", "do-not-forward")
                .json(&json!({ "query": query }));
            if let Some(version) = version {
                request = request.header("X-Sui-Client-Protocol-Version", version);
            }

            let response = request.send().await.unwrap();
            let request_id = response.headers()[REQUEST_ID_HEADER_NAME]
                .to_str()
                .unwrap()
                .to_owned();
            let text = response.text().await.unwrap();
            let body = if path == GRAPHQL_SUBSCRIPTIONS_PATH {
                let payloads: Vec<&str> = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .collect();
                assert_eq!(payloads.len(), 1, "{text}");
                serde_json::from_str(payloads[0]).unwrap()
            } else {
                serde_json::from_str(&text).unwrap()
            };

            RecordedResponse { request_id, body }
        }

        /// The headers of the next call the upstream received.
        async fn next_call(&mut self) -> axum::http::HeaderMap {
            tokio::time::timeout(Duration::from_secs(5), self.received.recv())
                .await
                .unwrap()
                .unwrap()
        }
    }

    impl Drop for RecordingUpstream {
        fn drop(&mut self) {
            self.upstream_task.abort();
        }
    }

    fn header<'h>(headers: &'h axum::http::HeaderMap, name: &str) -> Option<&'h str> {
        headers.get(name).map(|value| value.to_str().unwrap())
    }

    #[tokio::test]
    async fn test_forward_client_protocol_version() {
        let mut upstream = RecordingUpstream::start().await;

        let tx = TransactionData::new_programmable(
            SuiAddress::ZERO,
            vec![],
            ProgrammableTransaction {
                inputs: vec![],
                commands: vec![],
            },
            1,
            1,
        );
        let bcs = Base64::encode(bcs::to_bytes(&tx).unwrap());
        let queries = [
            "{ simulateTransaction(transaction: {}) { effects { status } } }".to_owned(),
            format!(
                "mutation {{ executeTransaction(transactionDataBcs: \"{bcs}\", signatures: []) {{ effects {{ status }} }} }}"
            ),
        ];
        for query in queries {
            for version in [Some("138"), Some("7"), None, Some("malformed"), None] {
                let response = upstream.send(GRAPHQL_PATH, &query, version).await;
                assert!(
                    response.body["errors"][0]["message"]
                        .as_str()
                        .unwrap()
                        .contains("metadata-recorded"),
                    "{}",
                    response.body
                );
                let headers = upstream.next_call().await;
                // Without a caller header, sui-rpc's client fills in its own version.
                let sdk_default = sui_rpc::headers::MAX_PROTOCOL_VERSION.to_string();
                assert_eq!(
                    header(&headers, X_SUI_CLIENT_PROTOCOL_VERSION),
                    version.or(Some(sdk_default.as_str()))
                );
                assert_eq!(
                    header(&headers, REQUEST_ID_HEADER_NAME),
                    Some(response.request_id.as_str())
                );
                assert!(!headers.contains_key("authorization"));
            }
        }
    }

    /// Calls to the ledger service that bypass the `KvLoader`'s `DataLoader` carry the request id.
    /// Batched loads are shared between requests, so they do not. Neither forwards the caller's
    /// protocol version: the SDK sends its own, because GraphQL decodes the responses.
    #[tokio::test]
    async fn test_forward_request_id_to_ledger_service() {
        let mut upstream = RecordingUpstream::start().await;
        let sdk_default = sui_rpc::headers::MAX_PROTOCOL_VERSION.to_string();

        let direct =
            "{ checkpoint(digest: \"11111111111111111111111111111111\") { sequenceNumber } }";
        let response = upstream.send(GRAPHQL_PATH, direct, Some("138")).await;
        let headers = upstream.next_call().await;
        assert_eq!(
            header(&headers, REQUEST_ID_HEADER_NAME),
            Some(response.request_id.as_str())
        );
        assert_eq!(
            header(&headers, X_SUI_CLIENT_PROTOCOL_VERSION),
            Some(sdk_default.as_str())
        );
        assert!(!headers.contains_key("authorization"));

        let batched = "{ checkpoint(sequenceNumber: 0) { digest } }";
        let response = upstream.send(GRAPHQL_PATH, batched, Some("138")).await;
        assert!(response.body["errors"].is_array(), "{}", response.body);
        let headers = upstream.next_call().await;
        assert_eq!(header(&headers, REQUEST_ID_HEADER_NAME), None);
        assert_eq!(
            header(&headers, X_SUI_CLIENT_PROTOCOL_VERSION),
            Some(sdk_default.as_str())
        );
    }

    /// Calls made while executing an operation sent to the subscriptions endpoint carry the request
    /// id that the endpoint returns in its response headers.
    #[tokio::test]
    async fn test_forward_request_id_from_subscription_stream() {
        let mut upstream = RecordingUpstream::start().await;
        let sdk_default = sui_rpc::headers::MAX_PROTOCOL_VERSION.to_string();

        // The fullnode call forwards the caller's protocol version; the ledger call does not.
        let queries = [
            (
                "{ simulateTransaction(transaction: {}) { effects { status } } }",
                "138",
            ),
            (
                "{ checkpoint(digest: \"11111111111111111111111111111111\") { sequenceNumber } }",
                sdk_default.as_str(),
            ),
        ];
        for (query, protocol_version) in queries {
            let response = upstream
                .send(GRAPHQL_SUBSCRIPTIONS_PATH, query, Some("138"))
                .await;
            assert!(response.body["errors"].is_array(), "{}", response.body);
            let headers = upstream.next_call().await;
            assert_eq!(
                header(&headers, REQUEST_ID_HEADER_NAME),
                Some(response.request_id.as_str())
            );
            assert_eq!(
                header(&headers, X_SUI_CLIENT_PROTOCOL_VERSION),
                Some(protocol_version)
            );
        }
    }

    /// Check that the exported schema is up-to-date.
    #[test]
    fn test_schema_sdl_export() {
        let options = SDLExportOptions::new().sorted_fields();
        let sdl = schema().finish().sdl_with_options(options);

        let file = if cfg!(feature = "staging") {
            "staging.graphql"
        } else {
            "schema.graphql"
        };

        // Update the current schema file
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(file);
        fs::write(path, &sdl).unwrap();

        assert_snapshot!(file, sdl);
    }

    #[tokio::test]
    async fn test_panic_handling() {
        struct Query;

        #[Object]
        impl Query {
            async fn panic(&self) -> bool {
                assert_eq!(1, 2, "Boom!");
                true
            }
        }

        async fn graphql(
            Extension(schema): Extension<Schema<Query, EmptyMutation, EmptySubscription>>,
            request: GraphQLRequest,
        ) -> GraphQLResponse {
            let request = request
                .into_inner()
                .data(Session::new("0.0.0.0:0".parse().unwrap()));
            schema.execute(request).await.into()
        }

        let registry = Registry::new();
        let rpc_listen_address =
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), get_available_port());

        let rpc = RpcService::new(
            RpcArgs {
                rpc_listen_address,
                no_ide: true,
            },
            "test",
            Schema::build(Query, EmptyMutation, EmptySubscription),
            &registry,
        )
        .route("/graphql", post(graphql));

        let metrics = rpc.metrics();
        let _svc = rpc.run().await.unwrap();

        let url = format!("http://{rpc_listen_address}/graphql");
        let client = Client::new();

        let resp = client
            .post(&url)
            .json(&json!({
                "query": "{ panic }"
            }))
            .send()
            .await
            .expect("Request should succeed");

        assert_eq!(resp.status(), 500);

        let body: Value = resp.json().await.expect("Response should be JSON");

        // Verify the response is a GraphQL error
        let error = &body["errors"].as_array().unwrap()[0];

        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("Request panicked")
        );

        assert_eq!(
            error["extensions"]["code"].as_str(),
            Some(code::INTERNAL_SERVER_ERROR)
        );

        // The panic message is in the chain
        let chain = error["extensions"]["chain"].as_array().unwrap();
        assert!(chain.iter().any(|c| c.as_str().unwrap().contains("Boom!")));

        // Verify the panic is recorded in metrics
        assert_eq!(metrics.queries_panicked.get(), 1);
    }
}
