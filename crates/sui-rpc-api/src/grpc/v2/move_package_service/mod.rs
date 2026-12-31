// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{ErrorReason, Result, RpcError, RpcService};
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageService;
use sui_rpc::proto::sui::rpc::v2::{
    GetDatatypeRequest, GetDatatypeResponse, GetFunctionRequest, GetFunctionResponse,
    GetPackageRequest, GetPackageResponse, ListPackageVersionsRequest, ListPackageVersionsResponse,
    ListSystemPackagesRequest, ListSystemPackagesResponse,
};
use sui_types::{base_types::ObjectID, move_package::MovePackage, object::Object};

pub mod conversions;
mod get_datatype;
mod get_function;
mod get_package;
mod list_package_versions;
mod list_system_packages;

pub use get_datatype::get_datatype_response;
pub use get_function::get_function_response;
pub use get_package::get_package_response;
pub use list_package_versions::{
    AllPackageVersionsQuery, PackageVersionCursor, PackageVersionsQuery, check_checkpoint_range,
    pages_by_token, unknown_package_response, validate_request,
};

#[tonic::async_trait]
impl MovePackageService for RpcService {
    async fn get_package(
        &self,
        request: tonic::Request<GetPackageRequest>,
    ) -> Result<tonic::Response<GetPackageResponse>, tonic::Status> {
        let service = self.for_request(&request);
        get_package::get_package(&service, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn get_datatype(
        &self,
        request: tonic::Request<GetDatatypeRequest>,
    ) -> Result<tonic::Response<GetDatatypeResponse>, tonic::Status> {
        let service = self.for_request(&request);
        get_datatype::get_datatype(&service, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn get_function(
        &self,
        request: tonic::Request<GetFunctionRequest>,
    ) -> Result<tonic::Response<GetFunctionResponse>, tonic::Status> {
        let service = self.for_request(&request);
        get_function::get_function(&service, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn list_package_versions(
        &self,
        request: tonic::Request<ListPackageVersionsRequest>,
    ) -> Result<tonic::Response<ListPackageVersionsResponse>, tonic::Status> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            list_package_versions::list_package_versions(&service, request.into_inner())
        })
        .await
        .map_err(|e| tonic::Status::internal(format!("list_package_versions task failed: {e}")))?
        .map(tonic::Response::new)
        .map_err(Into::into)
    }

    async fn list_system_packages(
        &self,
        request: tonic::Request<ListSystemPackagesRequest>,
    ) -> Result<tonic::Response<ListSystemPackagesResponse>, tonic::Status> {
        list_system_packages::list_system_packages(self, request.into_inner())
            .map(tonic::Response::new)
            .map_err(Into::into)
    }
}

/// Parse and validate the package ID, then fetch the package.
pub(crate) fn load_package(service: &RpcService, package_id_str: &str) -> Result<MovePackage> {
    load_package_by_id(service, parse_package_id(package_id_str)?)
}

/// Parse and validate a package ID string.
pub(crate) fn parse_package_id(package_id_str: &str) -> Result<ObjectID> {
    package_id_str.parse::<ObjectID>().map_err(|e| {
        FieldViolation::new("package_id")
            .with_description(format!("invalid package_id: {e}"))
            .with_reason(ErrorReason::FieldInvalid)
            .into()
    })
}

/// Fetch an object by ID and convert it into a package.
fn load_package_by_id(service: &RpcService, package_id: ObjectID) -> Result<MovePackage> {
    let object = service
        .reader
        .inner()
        .get_object(&package_id)
        .ok_or_else(RpcError::not_found)?;
    object_as_package(object)
}

/// Fetch the package stored under `package_id` at exactly `version`, or `None` if this node does
/// not store that version. System packages are upgraded in place, so all their versions share one
/// ID and only the version tells them apart.
pub(crate) fn load_package_by_id_and_version(
    service: &RpcService,
    package_id: ObjectID,
    version: u64,
) -> Result<Option<MovePackage>> {
    service
        .reader
        .inner()
        .get_object_by_key(&package_id, version.into())
        .map(object_as_package)
        .transpose()
}

fn object_as_package(object: Object) -> Result<MovePackage> {
    object
        .into_inner()
        .data
        .try_into_package()
        .ok_or_else(|| RpcError::new(tonic::Code::InvalidArgument, "object is not a package"))
}
