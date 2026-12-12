// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use axum::{
    extract::{FromRequestParts, State},
    http::{HeaderMap, request::Parts},
    response::{IntoResponse, Response},
};
use sui_sdk_types::Digest;

use crate::RpcService;
use crate::monotonic_read::{MethodGroup, method_entry};
use sui_rpc::headers::{
    X_SUI_CHAIN, X_SUI_CHAIN_ID, X_SUI_CHECKPOINT_HEIGHT, X_SUI_EPOCH,
    X_SUI_LOWEST_AVAILABLE_CHECKPOINT, X_SUI_LOWEST_AVAILABLE_CHECKPOINT_OBJECTS, X_SUI_TIMESTAMP,
    X_SUI_TIMESTAMP_MS,
};

/// Which of the latest checkpoint's headers [`append_info_headers`] writes on the response to a
/// request. On a server that honors `x-sui-min-checkpoint`, the monotonic-read wait layer owns the
/// height of every response to a method in the method table, with or without the header: it
/// stamps unary answers and listing streams itself, and a subscription, whose items are read
/// after its headers are sent, gets no height. Every other response gets the latest checkpoint's
/// height.
pub enum LatestCheckpointHeaders {
    /// The height, epoch and timestamps.
    All,
    /// The epoch and timestamps, without the height.
    WithoutHeight,
    /// None: the wait layer writes them.
    None,
}

impl FromRequestParts<RpcService> for LatestCheckpointHeaders {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &RpcService,
    ) -> Result<Self, Self::Rejection> {
        if !state.honors_min_checkpoint {
            return Ok(Self::All);
        }
        Ok(match method_entry(parts.uri.path()) {
            Some(entry) if entry.group == MethodGroup::Streams => Self::WithoutHeight,
            Some(_) => Self::None,
            None => Self::All,
        })
    }
}

/// Adds the chain, server and retention headers to every response, and the height, epoch and
/// timestamps of the latest checkpoint (min(executed checkpoint, live indexes)) as
/// [`LatestCheckpointHeaders`] says.
pub async fn append_info_headers(
    State(state): State<RpcService>,
    latest_checkpoint_headers: LatestCheckpointHeaders,
    response: Response,
) -> impl IntoResponse {
    let mut headers = HeaderMap::new();

    if let Ok(chain_id) = Digest::new(state.chain_id().as_bytes().to_owned())
        .to_string()
        .try_into()
    {
        headers.insert(X_SUI_CHAIN_ID, chain_id);
    }

    if let Ok(chain) = state.chain_id().chain().as_str().try_into() {
        headers.insert(X_SUI_CHAIN, chain);
    }

    let skip_without_height = matches!(
        latest_checkpoint_headers,
        LatestCheckpointHeaders::WithoutHeight
    ) && (response.status() != axum::http::StatusCode::OK
        || response
            .headers()
            .get("grpc-status")
            .is_some_and(|code| code.as_bytes() != b"0"));
    if !matches!(latest_checkpoint_headers, LatestCheckpointHeaders::None)
        && !skip_without_height
        && let Ok(latest_checkpoint) = state.reader.inner().get_latest_checkpoint()
    {
        let (epoch, timestamp_ms) = (latest_checkpoint.epoch(), latest_checkpoint.timestamp_ms);
        match latest_checkpoint_headers {
            LatestCheckpointHeaders::All => insert_checkpoint_headers(
                &mut headers,
                latest_checkpoint.sequence_number,
                Some((epoch, timestamp_ms)),
            ),
            _ => insert_epoch_and_timestamp_headers(&mut headers, epoch, timestamp_ms),
        }
    }

    if let Ok(lowest_available_checkpoint) = state.reader.get_lowest_available_checkpoint() {
        headers.insert(
            X_SUI_LOWEST_AVAILABLE_CHECKPOINT,
            lowest_available_checkpoint.into(),
        );

        // Still set the deprecated header
        headers.insert(
            X_SUI_LOWEST_AVAILABLE_CHECKPOINT_OBJECTS,
            lowest_available_checkpoint.into(),
        );
    }

    if let Some(server_version) = state
        .server_version()
        .and_then(|version| version.to_string().try_into().ok())
    {
        headers.insert(axum::http::header::SERVER, server_version);
    }

    (headers, response)
}

/// Writes `checkpoint` to `x-sui-checkpoint-height` in `headers`, and, when known, its epoch and
/// timestamp in milliseconds (`epoch_and_timestamp_ms`) to `x-sui-epoch`, `x-sui-timestamp-ms` and
/// `x-sui-timestamp`.
pub(crate) fn insert_checkpoint_headers(
    headers: &mut HeaderMap,
    checkpoint: u64,
    epoch_and_timestamp_ms: Option<(u64, u64)>,
) {
    headers.insert(X_SUI_CHECKPOINT_HEIGHT, checkpoint.into());
    if let Some((epoch, timestamp_ms)) = epoch_and_timestamp_ms {
        insert_epoch_and_timestamp_headers(headers, epoch, timestamp_ms);
    }
}

/// Writes `epoch` to `x-sui-epoch`, and `timestamp_ms` to `x-sui-timestamp-ms` and
/// `x-sui-timestamp`.
fn insert_epoch_and_timestamp_headers(headers: &mut HeaderMap, epoch: u64, timestamp_ms: u64) {
    headers.insert(X_SUI_EPOCH, epoch.into());
    headers.insert(X_SUI_TIMESTAMP_MS, timestamp_ms.into());
    headers.insert(
        X_SUI_TIMESTAMP,
        crate::proto::timestamp_ms_to_proto(timestamp_ms)
            .to_string()
            .try_into()
            .expect("timestamp is a valid HeaderValue"),
    );
}
