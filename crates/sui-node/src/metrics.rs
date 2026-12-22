// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;
use std::time::Duration;

use http::HeaderMap;
use mysten_network::metrics::MetricsCallbackProvider;
use prometheus::{
    HistogramVec, IntCounterVec, IntGauge, IntGaugeVec, Registry,
    register_histogram_vec_with_registry, register_int_counter_vec_with_registry,
    register_int_gauge_vec_with_registry, register_int_gauge_with_registry,
};
use sui_network::api::KNOWN_VALIDATOR_GRPC_PATHS;
use sui_network::client_identity::{ClientVersionLabeler, client_type_label};
use sui_network::tonic::Code;

pub struct SuiNodeMetrics {
    pub jwk_requests: IntCounterVec,
    pub jwk_request_errors: IntCounterVec,

    pub total_jwks: IntCounterVec,
    pub invalid_jwks: IntCounterVec,
    pub unique_jwks: IntCounterVec,

    pub current_protocol_version: IntGauge,
    pub binary_max_protocol_version: IntGauge,
    pub configured_max_protocol_version: IntGauge,

    pub p2p_pq_auth_keys: IntGauge,
    pub p2p_pq_auth_keys_skipped: IntGauge,
    pub p2p_pq_own_key_mismatch: IntGauge,
    pub p2p_pq_own_next_key_mismatch: IntGauge,
}

impl SuiNodeMetrics {
    pub fn new(registry: &Registry) -> Self {
        Self {
            jwk_requests: register_int_counter_vec_with_registry!(
                "jwk_requests",
                "Total number of JWK requests",
                &["provider"],
                registry,
            )
            .unwrap(),
            jwk_request_errors: register_int_counter_vec_with_registry!(
                "jwk_request_errors",
                "Total number of JWK request errors",
                &["provider"],
                registry,
            )
            .unwrap(),
            total_jwks: register_int_counter_vec_with_registry!(
                "total_jwks",
                "Total number of JWKs",
                &["provider"],
                registry,
            )
            .unwrap(),
            invalid_jwks: register_int_counter_vec_with_registry!(
                "invalid_jwks",
                "Total number of invalid JWKs",
                &["provider"],
                registry,
            )
            .unwrap(),
            unique_jwks: register_int_counter_vec_with_registry!(
                "unique_jwks",
                "Total number of unique JWKs",
                &["provider"],
                registry,
            )
            .unwrap(),
            current_protocol_version: register_int_gauge_with_registry!(
                "sui_current_protocol_version",
                "Current protocol version in this epoch",
                registry,
            )
            .unwrap(),
            binary_max_protocol_version: register_int_gauge_with_registry!(
                "sui_binary_max_protocol_version",
                "Max protocol version supported by this binary",
                registry,
            )
            .unwrap(),
            configured_max_protocol_version: register_int_gauge_with_registry!(
                "sui_configured_max_protocol_version",
                "Max protocol version configured in the node config",
                registry,
            )
            .unwrap(),
            p2p_pq_auth_keys: register_int_gauge_with_registry!(
                "p2p_pq_auth_keys",
                "Number of validators with a post-quantum key on record in the p2p network. 0 while p2p_pq_auth is off, or if the p2p config sets authentication to peer-id-key",
                registry,
            )
            .unwrap(),
            p2p_pq_own_key_mismatch: register_int_gauge_with_registry!(
                "p2p_pq_own_key_mismatch",
                "1 if this validator has a post-quantum Network key on record and that key is not its pq-network-key or next-pq-network-key, or its p2p config makes it use its Ed25519 key only",
                registry,
            )
            .unwrap(),
            p2p_pq_own_next_key_mismatch: register_int_gauge_with_registry!(
                "p2p_pq_own_next_key_mismatch",
                "1 if a post-quantum Network key takes effect for this validator in the next epoch and that key is not its pq-network-key or next-pq-network-key, or its p2p config makes it use its Ed25519 key only",
                registry,
            )
            .unwrap(),
            p2p_pq_auth_keys_skipped: register_int_gauge_with_registry!(
                "p2p_pq_auth_keys_skipped",
                "Number of validators with a post-quantum key that this binary cannot parse or the p2p network could not use. Without another key they connect on their Ed25519 key alone. 0 while p2p_pq_auth is off",
                registry,
            )
            .unwrap(),
        }
    }
}

#[derive(Clone)]
pub struct GrpcMetrics {
    inflight_grpc: IntGaugeVec,
    grpc_requests: IntCounterVec,
    grpc_request_latency: HistogramVec,
    grpc_requests_by_client: IntCounterVec,
    client_version_labeler: Arc<ClientVersionLabeler>,
}

const LATENCY_SEC_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.01, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5., 10., 20., 30., 60., 90.,
];

impl GrpcMetrics {
    pub fn new(registry: &Registry) -> Self {
        Self {
            inflight_grpc: register_int_gauge_vec_with_registry!(
                "inflight_grpc",
                "Total in-flight GRPC requests per route",
                &["path"],
                registry,
            )
            .unwrap(),
            grpc_requests: register_int_counter_vec_with_registry!(
                "grpc_requests",
                "Total GRPC requests per route",
                &["path", "status"],
                registry,
            )
            .unwrap(),
            grpc_request_latency: register_histogram_vec_with_registry!(
                "grpc_request_latency",
                "Latency of GRPC requests per route",
                &["path"],
                LATENCY_SEC_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            // All three labels take values from bounded sets (see `sanitize_path` and
            // `sui_network::client_identity`), which caps this metric at about 800 series.
            // Requests rejected by the server's load shedding or concurrency limit are not
            // counted, because those layers run before the metrics layer.
            grpc_requests_by_client: register_int_counter_vec_with_registry!(
                "grpc_requests_by_client",
                "Total GRPC requests per route, client type and client major.minor version, from the client-sdk-type and client-sdk-version headers",
                &["path", "client_type", "client_version"],
                registry,
            )
            .unwrap(),
            client_version_labeler: Arc::new(ClientVersionLabeler::new(env!("CARGO_PKG_VERSION"))),
        }
    }
}

const UNKNOWN_PATH: &str = "UNKNOWN";

fn sanitize_path(path: &str) -> &str {
    if KNOWN_VALIDATOR_GRPC_PATHS.contains(path) {
        path
    } else {
        UNKNOWN_PATH
    }
}

impl MetricsCallbackProvider for GrpcMetrics {
    fn on_request(&self, _path: String) {}

    fn on_request_headers(&self, path: &str, headers: &HeaderMap) {
        let path = sanitize_path(path);
        let client_type = client_type_label(headers);
        let client_version = self.client_version_labeler.label(headers);
        self.grpc_requests_by_client
            .with_label_values(&[path, client_type, client_version])
            .inc();
    }

    fn on_response(&self, path: String, latency: Duration, _status: u16, grpc_status_code: Code) {
        let path = sanitize_path(&path);
        self.grpc_requests
            .with_label_values(&[path, format!("{grpc_status_code:?}").as_str()])
            .inc();
        self.grpc_request_latency
            .with_label_values(&[path])
            .observe(latency.as_secs_f64());
    }

    fn on_start(&self, path: &str) {
        let path = sanitize_path(path);
        self.inflight_grpc.with_label_values(&[path]).inc();
    }

    fn on_drop(&self, path: &str) {
        let path = sanitize_path(path);
        self.inflight_grpc.with_label_values(&[path]).dec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysten_metrics::start_prometheus_server;
    use prometheus::{IntCounter, Registry};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[tokio::test]
    pub async fn test_metrics_endpoint_with_multiple_registries_add_remove() {
        let port: u16 = 8081;
        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), port);

        let registry_service = start_prometheus_server(socket);

        tokio::task::yield_now().await;

        // now add a few registries to the service along side with metrics
        let registry_1 = Registry::new_custom(Some("narwhal".to_string()), None).unwrap();
        let counter_1 = IntCounter::new("counter_1", "a sample counter 1").unwrap();
        registry_1.register(Box::new(counter_1)).unwrap();

        let registry_2 = Registry::new_custom(Some("sui".to_string()), None).unwrap();
        let counter_2 = IntCounter::new("counter_2", "a sample counter 2").unwrap();
        registry_2.register(Box::new(counter_2.clone())).unwrap();

        let registry_1_id = registry_service.add(registry_1);
        let _registry_2_id = registry_service.add(registry_2);

        // request the endpoint
        let result = get_metrics(port).await;

        assert!(result.contains(
            "# HELP sui_counter_2 a sample counter 2
# TYPE sui_counter_2 counter
sui_counter_2 0"
        ));

        assert!(result.contains(
            "# HELP narwhal_counter_1 a sample counter 1
# TYPE narwhal_counter_1 counter
narwhal_counter_1 0"
        ));

        // Now remove registry 1
        assert!(registry_service.remove(registry_1_id));

        // AND increase metric 2
        counter_2.inc();

        // Now pull again metrics
        // request the endpoint
        let result = get_metrics(port).await;

        // Registry 1 metrics should not be present anymore
        assert!(!result.contains(
            "# HELP narwhal_counter_1 a sample counter 1
# TYPE narwhal_counter_1 counter
narwhal_counter_1 0"
        ));

        // Registry 2 metric should have increased by 1
        assert!(result.contains(
            "# HELP sui_counter_2 a sample counter 2
# TYPE sui_counter_2 counter
sui_counter_2 1"
        ));
    }

    async fn get_metrics(port: u16) -> String {
        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://127.0.0.1:{}/metrics", port))
            .send()
            .await
            .unwrap();
        response.text().await.unwrap()
    }

    #[test]
    fn test_grpc_metrics_unknown_path() {
        let registry = Registry::new();
        let metrics = GrpcMetrics::new(&registry);

        for i in 0..1000 {
            let path = format!("/nonexistent.Service/Method{i}");
            metrics.on_start(&path);
            metrics.on_response(path.clone(), Duration::from_millis(1), 200, Code::Ok);
            metrics.on_drop(&path);
        }

        let metric_families = registry.gather();
        let inflight = metric_families
            .iter()
            .find(|mf| mf.name() == "inflight_grpc")
            .unwrap();
        assert_eq!(
            inflight.get_metric().len(),
            1,
            "all unknown paths should collapse into a single time series"
        );
    }

    #[tokio::test]
    async fn test_grpc_requests_by_client_labels() {
        use sui_network::client_identity::{ClientIdentity, ClientType, LABEL_NONE, LABEL_OTHER};
        use sui_network::tonic::metadata::MetadataMap;

        let registry = Registry::new();
        let metrics = GrpcMetrics::new(&registry);
        let path = "/sui.validator.Validator/SubmitTransaction";

        let mut metadata = MetadataMap::new();
        ClientIdentity::new(ClientType::Fullnode, Some(env!("CARGO_PKG_VERSION")))
            .insert_into(&mut metadata);
        let headers = metadata.into_headers();
        metrics.on_request_headers(path, &headers);
        metrics.on_request_headers(path, &headers);

        let mut bogus = HeaderMap::new();
        bogus.insert("client-sdk-type", "attacker-chosen".parse().unwrap());
        bogus.insert("client-sdk-version", "99.99.99".parse().unwrap());
        metrics.on_request_headers("/not/a/real/path", &bogus);
        metrics.on_request_headers(path, &HeaderMap::new());

        let count = |path: &str, client_type: &str, version: &str| {
            metrics
                .grpc_requests_by_client
                .with_label_values(&[path, client_type, version])
                .get()
        };
        let major_minor = concat!(
            env!("CARGO_PKG_VERSION_MAJOR"),
            ".",
            env!("CARGO_PKG_VERSION_MINOR")
        );
        assert_eq!(count(path, "fullnode", major_minor), 2);
        assert_eq!(count(UNKNOWN_PATH, LABEL_OTHER, LABEL_OTHER), 1);
        assert_eq!(count(path, LABEL_NONE, LABEL_NONE), 1);
    }
}
