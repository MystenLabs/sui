// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `TransactionExecutionService` on kv-rpc.
//!
//! Both methods refuse every request with `Unimplemented` (`NOT_SERVED_HERE`, cause
//! `disabled_by_config`), as kv-rpc refuses its disabled alpha features.

use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionService;
use sui_rpc_api::NotServedHereCause;
use sui_rpc_api::not_served_here;

use crate::KvRpcServer;

#[tonic::async_trait]
impl TransactionExecutionService for KvRpcServer {
    async fn execute_transaction(
        &self,
        _request: tonic::Request<ExecuteTransactionRequest>,
    ) -> Result<tonic::Response<ExecuteTransactionResponse>, tonic::Status> {
        Err(not_served_here(
            NotServedHereCause::DisabledByConfig,
            "ExecuteTransaction is not enabled on this instance",
        )
        .into())
    }

    async fn simulate_transaction(
        &self,
        _request: tonic::Request<SimulateTransactionRequest>,
    ) -> Result<tonic::Response<SimulateTransactionResponse>, tonic::Status> {
        Err(not_served_here(
            NotServedHereCause::DisabledByConfig,
            "SimulateTransaction is not enabled on this instance",
        )
        .into())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use prometheus::Registry;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_rpc::proto::google::rpc::ErrorInfo;
    use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
    use sui_rpc_api::ErrorReason;

    use super::*;
    use crate::AlphaFeatures;
    use crate::ServerConfig;
    use crate::StagesConfig;
    use crate::X_SUI_MIN_CHECKPOINT;
    use crate::tests::local_address;
    use crate::v2::test_utils::start_kv_rpc;

    const EXECUTE_PATH: &str = "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction";
    const SIMULATE_PATH: &str = "/sui.rpc.v2.TransactionExecutionService/SimulateTransaction";

    /// Asserts `status` is `Unimplemented` with exactly one `NOT_SERVED_HERE` `ErrorInfo`, whose
    /// only metadata is cause `disabled_by_config`.
    fn assert_disabled_by_config(status: &tonic::Status) {
        assert_eq!(status.code(), tonic::Code::Unimplemented, "{status:?}");
        let details =
            <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(status.details())
                .expect("status details decode as google.rpc.Status");
        let error_infos: Vec<ErrorInfo> = details
            .details
            .iter()
            .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
            .collect();
        let [error_info] = error_infos.as_slice() else {
            panic!("expected exactly one ErrorInfo in {status:?}");
        };
        assert_eq!(
            error_info.reason,
            ErrorReason::NotServedHere.as_str_name(),
            "{status:?}"
        );
        assert_eq!(error_info.domain, ErrorReason::DOMAIN, "{status:?}");
        assert_eq!(
            error_info.metadata,
            [("cause".to_owned(), "disabled_by_config".to_owned())].into(),
            "{status:?}"
        );
    }

    /// Every `(path, status)` series of the `rpc_requests` counter in `registry`.
    fn rpc_requests(registry: &Registry) -> BTreeMap<(String, String), u64> {
        registry
            .gather()
            .iter()
            .filter(|family| family.name() == "rpc_requests")
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let label = |name: &str| {
                    metric
                        .get_label()
                        .iter()
                        .find(|pair| pair.name() == name)
                        .unwrap_or_else(|| panic!("rpc_requests series without {name}"))
                        .value()
                        .to_owned()
                };
                (
                    (label("path"), label("status")),
                    metric.get_counter().value() as u64,
                )
            })
            .collect()
    }

    fn series(path: &str, status: &str) -> (String, String) {
        (path.to_owned(), status.to_owned())
    }

    /// Both methods refuse, even on an instance that serves every alpha feature.
    #[tokio::test]
    async fn both_methods_refuse_as_disabled_by_config() {
        let mock = MockBigtableServer::new();
        let (addr, _mock_server) = mock.start().await.expect("start mock BigTable");
        let server = start_kv_rpc(addr, StagesConfig::default(), AlphaFeatures::all()).await;

        let status = TransactionExecutionService::execute_transaction(
            &server,
            server.admitted_request(ExecuteTransactionRequest::default()),
        )
        .await
        .unwrap_err();
        assert_disabled_by_config(&status);

        let status = TransactionExecutionService::simulate_transaction(
            &server,
            server.admitted_request(SimulateTransactionRequest::default()),
        )
        .await
        .unwrap_err();
        assert_disabled_by_config(&status);
    }

    /// The primary and the plaintext listener both serve both methods, behind the metrics and
    /// admission layers.
    #[tokio::test]
    async fn both_listeners_serve_the_refusals() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock BigTable");
        let server =
            start_kv_rpc(bigtable, StagesConfig::default(), AlphaFeatures::default()).await;
        let registry = Registry::new();
        let primary = local_address();
        let plaintext = local_address();
        let _service = server
            .start_service(
                primary,
                ServerConfig {
                    metrics_registry: Some(registry.clone()),
                    plaintext_address: Some(plaintext),
                    ..Default::default()
                },
            )
            .await
            .expect("start kv-rpc listeners");

        for address in [primary, plaintext] {
            let mut client =
                TransactionExecutionServiceClient::connect(format!("http://{address}"))
                    .await
                    .unwrap_or_else(|e| panic!("connect to {address}: {e}"));

            let status = client
                .execute_transaction(ExecuteTransactionRequest::default())
                .await
                .unwrap_err();
            assert_disabled_by_config(&status);

            let status = client
                .simulate_transaction(SimulateTransactionRequest::default())
                .await
                .unwrap_err();
            assert_disabled_by_config(&status);

            // The replica serves checkpoint 10, so admission holds a request for checkpoint 11
            // until its timeout and then answers `Unavailable`, which the handler never does.
            let mut request = tonic::Request::new(ExecuteTransactionRequest::default());
            request
                .metadata_mut()
                .insert(X_SUI_MIN_CHECKPOINT, "11".parse().unwrap());
            let status = client.execute_transaction(request).await.unwrap_err();
            assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
        }

        assert_eq!(
            rpc_requests(&registry),
            BTreeMap::from([
                (series(EXECUTE_PATH, "unimplemented"), 2),
                (series(EXECUTE_PATH, "unavailable"), 2),
                (series(SIMULATE_PATH, "unimplemented"), 2),
            ])
        );
    }
}
