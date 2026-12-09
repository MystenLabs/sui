// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;
use std::time::Duration;

use futures::TryStreamExt;
use tokio::time::Instant;
use tonic::codegen::BoxStream;

use crate::RpcError;
use crate::grpc::deadline::with_deadline;
use crate::monotonic_read::ListingHeight;

/// A listing's items, and the highest checkpoint the listing reads from (see [`ListingHeight`]).
pub(crate) struct ListingStream<T> {
    pub(crate) items: futures::stream::BoxStream<'static, Result<T, RpcError>>,
    pub(crate) height: u64,
}

/// Serves the listing `listing` builds, within `timeout`, with its [`ListingHeight`] in the
/// response's extensions.
pub(crate) async fn serve_list_stream<T, Fut>(
    operation: &'static str,
    timeout: Duration,
    listing: Fut,
) -> Result<tonic::Response<BoxStream<T>>, tonic::Status>
where
    T: Send + 'static,
    Fut: Future<Output = Result<ListingStream<T>, RpcError>> + Send,
{
    let deadline = Instant::now() + timeout;

    let listing = tokio::time::timeout_at(deadline, listing)
        .await
        .map_err(|_| {
            tracing::warn!(operation, "construction phase timed out");
            tonic::Status::deadline_exceeded(format!("{operation} request deadline exceeded"))
        })?
        .map_err(tonic::Status::from)?;
    let items = listing.items.map_err(tonic::Status::from);

    let mut response = tonic::Response::new(with_deadline(items, deadline, operation));
    response
        .extensions_mut()
        .insert(ListingHeight(listing.height));
    Ok(response)
}
