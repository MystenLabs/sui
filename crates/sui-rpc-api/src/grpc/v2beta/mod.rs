// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The unstable `sui.rpc.v2beta` services: checkpoints streamed as bounded-size parts.

pub(crate) mod checkpoint_parts;
mod subscribe_checkpoint_parts;
#[cfg(test)]
pub(crate) mod tests;

use sui_rpc::proto::sui::rpc::v2beta::GetCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::GetCheckpointPartsResponse;
use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsResponse;
use sui_rpc::proto::sui::rpc::v2beta::ledger_service_server::LedgerService;
use tonic::codegen::BoxStream;

use crate::RpcService;
use crate::grpc::v2::ledger_service::get_checkpoint_parts;
use crate::grpc::v2::ledger_service::list_checkpoint_parts;
use crate::grpc::v2::ledger_service::serve_list_stream;

#[tonic::async_trait]
impl LedgerService for RpcService {
    async fn get_checkpoint_parts(
        &self,
        request: tonic::Request<GetCheckpointPartsRequest>,
    ) -> Result<tonic::Response<BoxStream<GetCheckpointPartsResponse>>, tonic::Status> {
        serve_list_stream(
            "get_checkpoint_parts",
            self.config.ledger_history().list_checkpoint_parts().timeout,
            get_checkpoint_parts(self.clone(), request.into_inner()),
        )
        .await
    }

    async fn list_checkpoint_parts(
        &self,
        request: tonic::Request<ListCheckpointPartsRequest>,
    ) -> Result<tonic::Response<BoxStream<ListCheckpointPartsResponse>>, tonic::Status> {
        serve_list_stream(
            "list_checkpoint_parts",
            self.config.ledger_history().list_checkpoint_parts().timeout,
            list_checkpoint_parts(self.clone(), request.into_inner()),
        )
        .await
    }
}
