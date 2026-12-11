// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::convert::Infallible;
use std::sync::Arc;

use reader::StateReader;
use subscription::SubscriptionServiceHandle;
use sui_http::middleware::callback::CallbackLayer;
use sui_types::storage::RpcStateReader;
use sui_types::transaction_executor::ProposerSelector;
use sui_types::transaction_executor::TransactionExecutor;
use tap::Pipe;
use tonic::server::NamedService;
use tower::Service;

mod access_log;
pub mod client;
mod client_identity;
mod client_protocol_version;
mod config;
mod error;
mod finality;
pub mod grpc;
pub mod ledger_history;
mod metrics;
pub mod monotonic_read;
pub mod read_mask_defaults;
mod reader;
mod response;
mod service;
#[cfg(test)]
mod stub_store;
pub mod subscription;

pub use access_log::{ACCESS_LOG_TARGET, MakeAccessLog, RequestSummary};
pub use client::Client;
pub use client_identity::X_SUI_RPC_REQUEST_ID;
pub use client_protocol_version::{X_SUI_CLIENT_PROTOCOL_VERSION, client_protocol_version};
pub use config::Config;
pub use error::{
    CheckpointNotFoundError, EpochNotFoundError, ErrorDetails, ErrorReason, ObjectNotFoundError,
    ObjectRemoval, Result, RpcError,
};
pub use finality::X_SUI_FINALITY_LEVEL;
pub use metrics::{
    GrpcMethodAllowlist, RpcMetrics, RpcMetricsMakeCallbackHandler,
    grpc_method_paths_from_file_descriptor_sets,
};
pub use reader::AtCheckpointLowerBound;
pub use reader::AtCheckpointUpperBound;
pub use reader::NotReadyCause;
pub use reader::NotServedHereCause;
pub use reader::TransactionNotFoundError;
pub use reader::not_ready;
pub use reader::not_served_here;
pub use sui_rpc::proto;

#[derive(Clone)]
pub struct ServerVersion {
    pub bin: &'static str,
    pub version: &'static str,
}

impl ServerVersion {
    pub fn new(bin: &'static str, version: &'static str) -> Self {
        Self { bin, version }
    }
}

impl std::fmt::Display for ServerVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.bin)?;
        f.write_str("/")?;
        f.write_str(self.version)
    }
}

#[derive(Clone)]
pub(crate) struct SubscriptionServiceState {
    pub(crate) handle: SubscriptionServiceHandle,
    pub(crate) render_cache: Arc<grpc::v2::subscription_render_cache::SubscriptionRenderCache>,
}

#[derive(Clone)]
pub struct RpcService {
    reader: StateReader,
    /// Optional live-state reader (including uncommitted outputs in `WritebackCache::dirty`) used
    /// for `x-sui-finality-level: executed` requests, `ExecuteTransaction`, and validator
    /// subscriptions. Default `reader` reads committed state only.
    live_reader: Option<StateReader>,
    /// Whether this service clone is serving a live (`executed`) view.
    use_live_state: bool,
    executor: Option<Arc<dyn TransactionExecutor>>,
    proposer_selector: Option<Arc<dyn ProposerSelector>>,
    subscription_service: Option<SubscriptionServiceState>,
    chain_id: sui_types::digests::ChainIdentifier,
    server_version: Option<ServerVersion>,
    metrics: Option<Arc<RpcMetrics>>,
    pub(crate) list_metrics: Option<Arc<metrics::ListApiMetrics>>,
    config: Config,
    extra_routes: axum::Router,
    extra_service_names: Vec<&'static str>,
    extra_file_descriptor_sets: Vec<&'static [u8]>,
    /// Set by [`RpcService::with_validator_role`].
    validator_role: bool,
    client_id_source: sui_types::traffic_control::ClientIdSource,
    /// Set by [`RpcService::with_monotonic_reads`].
    height_changes: Option<monotonic_read::HeightChanges>,
    /// Set by [`RpcService::with_monotonic_reads`]: the router honors `x-sui-min-checkpoint`,
    /// and its wait layer stamps the answers to requests that carry it.
    honors_min_checkpoint: bool,
    /// Set by [`RpcService::with_metrics`]. The monotonic-read metrics are registered in it only
    /// when the router honors `x-sui-min-checkpoint`, so a server that ignores the header does not
    /// export a heights gauge that never updates.
    metrics_registry: Option<prometheus::Registry>,
}

impl RpcService {
    pub fn new(reader: Arc<dyn RpcStateReader>) -> Self {
        let chain_id = reader.get_chain_identifier().unwrap();
        Self {
            reader: StateReader::new(reader),
            live_reader: None,
            use_live_state: false,
            executor: None,
            proposer_selector: None,
            subscription_service: None,
            chain_id,
            server_version: None,
            metrics: None,
            list_metrics: None,
            config: Config::default(),
            extra_routes: axum::Router::new(),
            extra_service_names: Vec::new(),
            extra_file_descriptor_sets: Vec::new(),
            validator_role: false,
            client_id_source: Default::default(),
            height_changes: None,
            honors_min_checkpoint: false,
            metrics_registry: None,
        }
    }

    /// Registers the live-state reader used for `x-sui-finality-level: executed` requests,
    /// `ExecuteTransaction`, and validator subscriptions. Without this, all reads use `reader`.
    pub fn with_live_reader(&mut self, reader: Arc<dyn RpcStateReader>) {
        self.live_reader = Some(StateReader::new_live(reader));
    }

    /// Returns a clone whose `reader` serves live (dirty + committed) state and whose
    /// `use_live_state` flag is set.
    pub(crate) fn with_live_reader_active(&self) -> Self {
        let mut service = self.clone();
        if let Some(live_reader) = &self.live_reader {
            service.reader = live_reader.clone();
        }
        service.use_live_state = true;
        service
    }

    /// Selects the reader view for `request`: borrows `self` (committed) for `certified` requests,
    /// and swaps to [`Self::with_live_reader_active`] when `request` asked for `executed` finality.
    pub(crate) fn for_request<T>(&self, request: &tonic::Request<T>) -> std::borrow::Cow<'_, Self> {
        if request.extensions().get::<finality::FinalityLevel>()
            == Some(&finality::FinalityLevel::Executed)
        {
            std::borrow::Cow::Owned(self.with_live_reader_active())
        } else {
            std::borrow::Cow::Borrowed(self)
        }
    }

    pub fn with_server_version(&mut self, server_version: ServerVersion) -> &mut Self {
        self.server_version = Some(server_version);
        self
    }

    pub fn with_config(&mut self, config: Config) {
        self.config = config;
    }

    pub fn with_executor(&mut self, executor: Arc<dyn TransactionExecutor + Send + Sync>) {
        self.executor = Some(executor);
    }

    pub fn with_proposer_selector(&mut self, proposer_selector: Arc<dyn ProposerSelector>) {
        self.proposer_selector = Some(proposer_selector);
    }

    pub fn with_subscription_service(
        &mut self,
        subscription_service_handle: SubscriptionServiceHandle,
    ) {
        self.subscription_service = Some(SubscriptionServiceState {
            handle: subscription_service_handle,
            render_cache: Arc::new(
                grpc::v2::subscription_render_cache::SubscriptionRenderCache::new(),
            ),
        });
    }

    /// Serves from a validator. Its live state includes checkpoints whose
    /// transactions are still executing, and it keeps no rpc indexes and no
    /// replaced object versions, so each request is served only at the
    /// finality levels and for the methods the `finality` module describes.
    pub fn with_validator_role(&mut self) {
        self.validator_role = true;
    }

    /// Honors `x-sui-min-checkpoint`: each opted-in request waits until the height its method
    /// reads from reaches the request's floor, or is refused (see [`monotonic_read`]). The heights
    /// are refreshed each time `changes` reports that one of their sources moved. Requires
    /// [`RpcService::with_subscription_service`], whose position is the Streams group's height.
    /// Without this, the header is ignored.
    pub fn with_monotonic_reads(&mut self, changes: monotonic_read::HeightChanges) {
        self.height_changes = Some(changes);
        self.honors_min_checkpoint = true;
    }

    pub fn with_metrics(&mut self, registry: &prometheus::Registry) {
        self.metrics = Some(Arc::new(RpcMetrics::new(registry)));
        self.list_metrics = Some(Arc::new(metrics::ListApiMetrics::new(registry)));
        self.metrics_registry = Some(registry.clone());
    }

    /// Selects how the access log resolves each request's client IP; see [`ClientIdSource`].
    ///
    /// [`ClientIdSource`]: sui_types::traffic_control::ClientIdSource
    pub fn with_client_id_source(
        &mut self,
        client_id_source: sui_types::traffic_control::ClientIdSource,
    ) {
        self.client_id_source = client_id_source;
    }

    pub fn with_custom_service<S>(&mut self, svc: S)
    where
        S: Service<
                axum::extract::Request,
                Response: axum::response::IntoResponse,
                Error = Infallible,
            > + NamedService
            + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
        S::Error: Into<grpc::BoxError> + Send,
    {
        self.extra_service_names.push(S::NAME);
        self.extra_routes = std::mem::take(&mut self.extra_routes)
            .route_service(&format!("/{}/{{*rest}}", S::NAME), svc);
    }

    pub fn with_file_descriptor_set(&mut self, encoded_fds: &'static [u8]) {
        self.extra_file_descriptor_sets.push(encoded_fds);
    }

    pub fn chain_id(&self) -> sui_types::digests::ChainIdentifier {
        self.chain_id
    }

    pub fn server_version(&self) -> Option<&ServerVersion> {
        self.server_version.as_ref()
    }

    pub async fn into_router(mut self) -> axum::Router {
        let metrics = self.metrics.clone();
        let client_id_source = self.client_id_source.clone();
        let extra_routes = std::mem::take(&mut self.extra_routes);
        let extra_service_names = std::mem::take(&mut self.extra_service_names);

        // The task refreshing the heights stops once the router's wait layer, which holds their
        // receivers, is dropped.
        let monotonic_reads = self.height_changes.take().map(|changes| {
            let metrics = self
                .metrics_registry
                .as_ref()
                .map(|registry| Arc::new(monotonic_read::MonotonicReadMetrics::new(registry)));
            let heights = monotonic_read::spawn_fullnode_heights_task(
                self.reader.inner().clone(),
                changes,
                self.subscription_service
                    .as_ref()
                    .expect("monotonic reads need the subscription service")
                    .handle
                    .delivered_height
                    .clone(),
                metrics.clone(),
            );
            monotonic_read::MonotonicReadLayer::new(
                heights,
                Arc::new(monotonic_read::FullnodeStore(self.reader.inner().clone())),
                self.reader.inner().indexes().is_some(),
                self.config.monotonic_read_wait_timeout(),
                self.config.monotonic_read_max_lag_checkpoints(),
                metrics,
            )
        });

        // Single source of truth for every encoded FileDescriptorSet that
        // backs a gRPC service mounted below. Consumed by the reflection
        // services, the metrics allowlist, and the request-log layer so they
        // cannot drift out of sync.
        let built_in_file_descriptor_sets: [&[u8]; 5] = [
            sui_rpc::proto::google::protobuf::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::google::rpc::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2alpha::FILE_DESCRIPTOR_SET,
            tonic_health::pb::FILE_DESCRIPTOR_SET,
        ];
        let file_descriptor_sets: Vec<&[u8]> = built_in_file_descriptor_sets
            .into_iter()
            .chain(std::mem::take(&mut self.extra_file_descriptor_sets))
            .collect();

        // Allowlist of `/Service/Method` paths used by the metrics middleware
        // to bound prometheus label cardinality.
        let grpc_method_allowlist = Arc::new(
            metrics::grpc_method_paths_from_file_descriptor_sets(&file_descriptor_sets)
                .expect("registered FileDescriptorSet bytes must be valid protobuf"),
        );

        let request_log =
            mysten_network::request_log::GrpcRequestLogLayer::from_encoded_file_descriptor_sets(
                file_descriptor_sets.iter().copied(),
            )
            .unwrap_or_else(|e| {
                // Extra sets registered by embedders may not merge cleanly (e.g. missing
                // imports). Reflection and metrics tolerate that, so don't fail startup —
                // capture just won't decode those extra services.
                tracing::warn!(
                    "request-log descriptor pool falling back to built-in file descriptor sets: {e}"
                );
                mysten_network::request_log::GrpcRequestLogLayer::from_encoded_file_descriptor_sets(
                    built_in_file_descriptor_sets,
                )
                .expect("built-in FileDescriptorSet bytes must be valid protobuf")
            });

        let router = {
            let ledger_service =
                sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerServiceServer::new(
                    self.clone(),
                )
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);
            let proof_service_v2alpha =
                sui_rpc::proto::sui::rpc::v2alpha::proof_service_server::ProofServiceServer::new(
                    self.clone(),
                )
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);
            let transaction_execution_service = sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionServiceServer::new(self.clone())
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);
            let state_service =
                sui_rpc::proto::sui::rpc::v2::state_service_server::StateServiceServer::new(
                    self.clone(),
                )
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);
            let signature_verification_service = sui_rpc::proto::sui::rpc::v2::signature_verification_service_server::SignatureVerificationServiceServer::new(self.clone())
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);
            let move_package_service = sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageServiceServer::new(self.clone())
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);
            let name_service =
                sui_rpc::proto::sui::rpc::v2::name_service_server::NameServiceServer::new(
                    self.clone(),
                )
                .send_compressed(tonic::codec::CompressionEncoding::Zstd);

            let (health_reporter, health_service) = tonic_health::server::health_reporter();

            let mut reflection_v1_builder = tonic_reflection::server::Builder::configure();
            let mut reflection_v1alpha_builder = tonic_reflection::server::Builder::configure();
            for fds in &file_descriptor_sets {
                reflection_v1_builder =
                    reflection_v1_builder.register_encoded_file_descriptor_set(fds);
                reflection_v1alpha_builder =
                    reflection_v1alpha_builder.register_encoded_file_descriptor_set(fds);
            }

            let reflection_v1 = reflection_v1_builder.build_v1().unwrap();
            let reflection_v1alpha = reflection_v1alpha_builder.build_v1alpha().unwrap();

            fn service_name<S: tonic::server::NamedService>(_service: &S) -> &'static str {
                S::NAME
            }

            for service_name in [
                service_name(&ledger_service),
                service_name(&signature_verification_service),
                service_name(&move_package_service),
                service_name(&name_service),
                service_name(&reflection_v1),
                service_name(&reflection_v1alpha),
            ] {
                health_reporter
                    .set_service_status(service_name, tonic_health::ServingStatus::Serving)
                    .await;
            }

            // Validators execute no client transactions, so they do not mount
            // `TransactionExecutionService`.
            let transaction_execution_service =
                (!self.validator_role).then_some(transaction_execution_service);
            if let Some(service) = &transaction_execution_service {
                health_reporter
                    .set_service_status(service_name(service), tonic_health::ServingStatus::Serving)
                    .await;
            }

            // Services a node never serves refuse every call with `NOT_SERVED_HERE`:
            // `StateService` and `ProofService` without rpc indexes. They stay mounted so that
            // calls get that refusal, and report `NotServing` so that per-service health checks
            // route them to other nodes.
            let status = if self.reader.inner().indexes().is_some() {
                tonic_health::ServingStatus::Serving
            } else {
                tonic_health::ServingStatus::NotServing
            };
            for service_name in [
                service_name(&state_service),
                service_name(&proof_service_v2alpha),
            ] {
                health_reporter
                    .set_service_status(service_name, status)
                    .await;
            }

            let mut services = grpc::Services::new()
                .timeout(self.config.grpc_timeout())
                .monotonic_reads(monotonic_reads)
                // V2
                .add_service(ledger_service)
                .add_service(state_service)
                .add_service(signature_verification_service)
                .add_service(move_package_service)
                .add_service(name_service)
                // V2alpha
                .add_service(proof_service_v2alpha)
                // Reflection
                .add_service(reflection_v1)
                .add_service(reflection_v1alpha);

            if let Some(service) = transaction_execution_service {
                services = services.add_service(service);
            }

            if self.subscription_service.is_some() {
                let subscription_service =
                    grpc::v2::subscription_service::SubscriptionServiceServer::new(self.clone())
                        .send_compressed(tonic::codec::CompressionEncoding::Zstd);
                health_reporter
                    .set_service_status(
                        service_name(&subscription_service),
                        tonic_health::ServingStatus::Serving,
                    )
                    .await;

                services = services.add_service(subscription_service);
            }

            for name in &extra_service_names {
                health_reporter
                    .set_service_status(*name, tonic_health::ServingStatus::Serving)
                    .await;
            }

            services
                .merge_router(extra_routes)
                .add_service(health_service)
                .into_router(request_log, client_id_source)
        };

        let health_endpoint = axum::Router::new()
            .route("/health", axum::routing::get(service::health::health))
            .with_state(self.clone());

        let validator_requests = self
            .validator_role
            .then(|| finality::ValidatorRequestLayer::new(grpc_method_allowlist.clone()));
        router
            .merge(health_endpoint)
            .layer(axum::middleware::map_response_with_state(
                self,
                response::append_info_headers,
            ))
            .pipe(|router| {
                // Outside `append_info_headers`, so it can drop the checkpoint
                // height that layer adds.
                if let Some(layer) = validator_requests {
                    router.layer(layer)
                } else {
                    router
                }
            })
            .pipe(|router| {
                if let Some(metrics) = metrics {
                    router.layer(CallbackLayer::new(
                        metrics::RpcMetricsMakeCallbackHandler::with_grpc_method_allowlist(
                            metrics,
                            grpc_method_allowlist,
                        ),
                    ))
                } else {
                    router
                }
            })
    }

    pub async fn start_service(self, socket_address: std::net::SocketAddr) {
        let listener = tokio::net::TcpListener::bind(socket_address).await.unwrap();
        axum::serve(listener, self.into_router().await)
            .await
            .unwrap();
    }
}

#[derive(Debug, Copy, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Ascending,
    Descending,
}

impl Direction {
    pub fn is_descending(self) -> bool {
        matches!(self, Self::Descending)
    }
}

#[cfg(test)]
mod tests {
    /// The request-log layer's descriptor pool is built from these sets at server startup with an
    /// `expect`, so they must always merge into one valid pool.
    #[test]
    fn request_log_pool_builds_from_registered_file_descriptor_sets() {
        mysten_network::request_log::GrpcRequestLogLayer::from_encoded_file_descriptor_sets([
            sui_rpc::proto::google::protobuf::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::google::rpc::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2alpha::FILE_DESCRIPTOR_SET,
            tonic_health::pb::FILE_DESCRIPTOR_SET,
        ])
        .unwrap();
    }

    /// `grpc.health.v1` status of `service` on `router`.
    async fn health_status(
        router: &axum::Router,
        service: &str,
    ) -> tonic_health::pb::health_check_response::ServingStatus {
        use prost::Message;
        use tower::ServiceExt;

        let message = tonic_health::pb::HealthCheckRequest {
            service: service.to_owned(),
        }
        .encode_to_vec();
        let mut body = vec![0u8];
        body.extend_from_slice(&(message.len() as u32).to_be_bytes());
        body.extend_from_slice(&message);
        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri("/grpc.health.v1.Health/Check")
            .version(http::Version::HTTP_2)
            .header(http::header::CONTENT_TYPE, "application/grpc")
            .body(axum::body::Body::from(body))
            .unwrap();

        let response = router.clone().oneshot(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        // One length-prefixed message: a compression flag byte, then a 4-byte length.
        let response = tonic_health::pb::HealthCheckResponse::decode(&body[5..]).unwrap();
        response.status()
    }

    /// Without rpc indexes, the services that need them report `NOT_SERVING` while the rest of the
    /// server reports `SERVING`.
    #[tokio::test]
    async fn services_that_need_indexes_report_not_serving_without_them() {
        use tonic_health::pb::health_check_response::ServingStatus;

        let router = crate::stub_store::StubStore::new()
            .into_service()
            .into_router()
            .await;

        assert_eq!(
            health_status(&router, "sui.rpc.v2.StateService").await,
            ServingStatus::NotServing
        );
        assert_eq!(
            health_status(&router, "sui.rpc.v2alpha.ProofService").await,
            ServingStatus::NotServing
        );
        assert_eq!(
            health_status(&router, "sui.rpc.v2.LedgerService").await,
            ServingStatus::Serving
        );
    }
}
