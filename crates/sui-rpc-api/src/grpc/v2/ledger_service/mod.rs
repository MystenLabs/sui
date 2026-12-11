// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::RequestSummary;
use crate::RpcService;
use crate::monotonic_read::AdmittedFloor;

use sui_rpc::proto::sui::rpc::v2::BatchGetObjectsRequest;
use sui_rpc::proto::sui::rpc::v2::BatchGetObjectsResponse;
use sui_rpc::proto::sui::rpc::v2::BatchGetTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::BatchGetTransactionsResponse;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointResponse;
use sui_rpc::proto::sui::rpc::v2::GetEpochRequest;
use sui_rpc::proto::sui::rpc::v2::GetEpochResponse;
use sui_rpc::proto::sui::rpc::v2::GetObjectRequest;
use sui_rpc::proto::sui::rpc::v2::GetObjectResponse;
use sui_rpc::proto::sui::rpc::v2::GetProtocolConfigRequest;
use sui_rpc::proto::sui::rpc::v2::GetProtocolConfigResponse;
use sui_rpc::proto::sui::rpc::v2::GetServiceInfoRequest;
use sui_rpc::proto::sui::rpc::v2::GetServiceInfoResponse;
use sui_rpc::proto::sui::rpc::v2::GetTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::GetTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::ListCheckpointsRequest;
use sui_rpc::proto::sui::rpc::v2::ListCheckpointsResponse;
use sui_rpc::proto::sui::rpc::v2::ListEventsRequest;
use sui_rpc::proto::sui::rpc::v2::ListEventsResponse;
use sui_rpc::proto::sui::rpc::v2::ListObjectVersionsRequest;
use sui_rpc::proto::sui::rpc::v2::ListObjectVersionsResponse;
use sui_rpc::proto::sui::rpc::v2::ListTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::ListTransactionsResponse;
use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService;
use tonic::codegen::BoxStream;

mod bitmap_scan;
pub(crate) mod chunked_scan;
mod event_scan;
pub(crate) mod get_checkpoint;
mod get_epoch;
mod get_object;
mod get_protocol_config;
mod get_service_info;
pub(crate) mod get_transaction;
mod ledger_read;
mod list_checkpoints;
mod list_events;
mod list_object_versions;
mod list_transactions;
mod object_set;
mod query_end;
mod stream;
pub use get_epoch::{protocol_config_from_parts, protocol_config_to_proto, set_epoch_end_fields};
pub use get_object::ObjectSelector;
pub use get_object::validate_get_object_requests;

pub(crate) use stream::{ListingStream, serve_list_stream};

/// What the wait layer admitted `request` at, if it did (see [`AdmittedFloor`]).
fn admitted_floor<T>(request: &tonic::Request<T>) -> Option<AdmittedFloor> {
    request.extensions().get::<AdmittedFloor>().copied()
}

#[tonic::async_trait]
impl LedgerService for RpcService {
    async fn get_service_info(
        &self,
        _request: tonic::Request<GetServiceInfoRequest>,
    ) -> Result<tonic::Response<GetServiceInfoResponse>, tonic::Status> {
        get_service_info::get_service_info(self)
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn get_object(
        &self,
        request: tonic::Request<GetObjectRequest>,
    ) -> Result<tonic::Response<GetObjectResponse>, tonic::Status> {
        let service = self.for_request(&request);
        let admitted_floor = admitted_floor(&request);
        get_object::get_object(&service, request.into_inner(), admitted_floor)
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn batch_get_objects(
        &self,
        request: tonic::Request<BatchGetObjectsRequest>,
    ) -> Result<tonic::Response<BatchGetObjectsResponse>, tonic::Status> {
        let summary = RequestSummary::batch(request.get_ref().requests.len());
        let service = self.for_request(&request).into_owned();
        let admitted_floor = admitted_floor(&request);
        tokio::task::spawn_blocking(move || {
            get_object::batch_get_objects(&service, request.into_inner(), admitted_floor)
        })
        .await
        .map_err(|e| tonic::Status::internal(format!("batch_get_objects task failed: {e}")))?
        .map(|response| summary.attach(tonic::Response::new(response)))
        .map_err(Into::into)
    }

    async fn list_object_versions(
        &self,
        request: tonic::Request<ListObjectVersionsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListObjectVersionsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let summary = RequestSummary::list(request.start_checkpoint, request.end_checkpoint);
        serve_list_stream(
            "list_object_versions",
            self.config.ledger_history().list_object_versions().timeout,
            list_object_versions::list_object_versions(self.clone(), request),
        )
        .await
        .map(|response| summary.attach(response))
    }

    async fn get_transaction(
        &self,
        request: tonic::Request<GetTransactionRequest>,
    ) -> Result<tonic::Response<GetTransactionResponse>, tonic::Status> {
        get_transaction::get_transaction(self, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn batch_get_transactions(
        &self,
        request: tonic::Request<BatchGetTransactionsRequest>,
    ) -> Result<tonic::Response<BatchGetTransactionsResponse>, tonic::Status> {
        let summary = RequestSummary::batch(request.get_ref().digests.len());
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            get_transaction::batch_get_transactions(&service, request.into_inner())
        })
        .await
        .map_err(|e| tonic::Status::internal(format!("batch_get_transactions task failed: {e}")))?
        .map(|response| summary.attach(tonic::Response::new(response)))
        .map_err(Into::into)
    }

    async fn get_checkpoint(
        &self,
        request: tonic::Request<GetCheckpointRequest>,
    ) -> Result<tonic::Response<GetCheckpointResponse>, tonic::Status> {
        let summary = RequestSummary::get_checkpoint(request.get_ref());
        get_checkpoint::get_checkpoint(self, request.into_inner())
            .map(|response| summary.attach(tonic::Response::new(response)))
            .map_err(Into::into)
    }

    async fn get_epoch(
        &self,
        request: tonic::Request<GetEpochRequest>,
    ) -> Result<tonic::Response<GetEpochResponse>, tonic::Status> {
        let service = self.for_request(&request);
        get_epoch::get_epoch(&service, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn get_protocol_config(
        &self,
        request: tonic::Request<GetProtocolConfigRequest>,
    ) -> Result<tonic::Response<GetProtocolConfigResponse>, tonic::Status> {
        let service = self.for_request(&request);
        get_protocol_config::get_protocol_config(&service, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn list_checkpoints(
        &self,
        request: tonic::Request<ListCheckpointsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListCheckpointsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let summary = RequestSummary::list(request.start_checkpoint, request.end_checkpoint);
        serve_list_stream(
            "list_checkpoints",
            self.config.ledger_history().list_checkpoints().timeout,
            list_checkpoints::list_checkpoints(self.clone(), request),
        )
        .await
        .map(|response| summary.attach(response))
    }

    async fn list_transactions(
        &self,
        request: tonic::Request<ListTransactionsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListTransactionsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let summary = RequestSummary::list(request.start_checkpoint, request.end_checkpoint);
        serve_list_stream(
            "list_transactions",
            self.config.ledger_history().list_transactions().timeout,
            list_transactions::list_transactions(self.clone(), request),
        )
        .await
        .map(|response| summary.attach(response))
    }

    async fn list_events(
        &self,
        request: tonic::Request<ListEventsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListEventsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let summary = RequestSummary::list(request.start_checkpoint, request.end_checkpoint);
        serve_list_stream(
            "list_events",
            self.config.ledger_history().list_events().timeout,
            list_events::list_events(self.clone(), request),
        )
        .await
        .map(|response| summary.attach(response))
    }
}
