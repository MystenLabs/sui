// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Monotonic reads across load-balanced replicas.
//!
//! A client sends the highest checkpoint it has seen in [`X_SUI_MIN_CHECKPOINT`], its floor. The
//! server holds an opted-in request until the height the method reads from reaches the floor,
//! and refuses it with a retryable `UNAVAILABLE` when it does not get there in time, so the client
//! retries on another replica instead of being answered from older data than it has already seen.
//!
//! - The method table ([`method_entry`]) maps every gRPC method the fullnode mounts to its
//!   [`MethodGroup`], which names the height its requests wait for.
//! - [`PublishedHeights`] holds each group's current [`GroupHeight`]. On the fullnode a task
//!   refreshes them from the node's stores whenever the executed checkpoint or the rpc indexes
//!   advance ([`HeightChanges`]), and at no other time.
//! - [`MonotonicReadLayer`] admits or refuses each request before its body is decoded, so it sees
//!   only the method path and the headers, never read masks or selectors.

mod heights;
mod layer;
mod methods;

pub(crate) use heights::spawn_fullnode_heights_task;
pub use heights::{
    GroupHeight, GroupHeights, HeightChanges, HeightPublisher, PublishedHeights,
    published_heights,
};
pub use layer::{MonotonicReadLayer, MonotonicReadMetrics};
pub use methods::{MethodEntry, MethodGroup, method_entry};

use http::HeaderMap;

use crate::ErrorDetails;
use crate::RpcError;
use crate::ledger_history::query_options::above_latest_available_info;

/// Request header carrying the highest checkpoint the client has seen, as decimal ASCII. A server
/// that honors it answers only once it can serve data up to at least that checkpoint.
pub const X_SUI_MIN_CHECKPOINT: &str = "x-sui-min-checkpoint";

/// The floor `headers` asks for, or `None` when the request does not opt in. `INVALID_ARGUMENT`
/// for a value that is not a checkpoint number.
pub fn min_checkpoint_from_headers(headers: &HeaderMap) -> Result<Option<u64>, RpcError> {
    let Some(value) = headers.get(X_SUI_MIN_CHECKPOINT) else {
        return Ok(None);
    };

    // A header is not a request-body field, so this carries no `BadRequest` detail, whose
    // `field` must name a protobuf field path.
    let invalid = |detail: String| {
        RpcError::new(
            tonic::Code::InvalidArgument,
            format!("{X_SUI_MIN_CHECKPOINT}: {detail}"),
        )
    };

    let value = value
        .to_str()
        .map_err(|e| invalid(format!("header is not valid ASCII: {e}")))?;

    value
        .parse()
        .map(Some)
        .map_err(|e| invalid(format!("invalid checkpoint {value:?}: {e}")))
}

/// The refusal for a request whose floor `min_checkpoint` this replica did not reach in time, or
/// is too far below to wait for: `UNAVAILABLE` with an `ABOVE_LATEST_AVAILABLE`
/// [`ErrorInfo`](crate::proto::google::rpc::ErrorInfo) whose `bound` is `min_checkpoint`. The
/// client saw that checkpoint elsewhere, so another replica has it and the client may retry at
/// once. `height` is the replica's height for the method, `None` if it has none.
pub fn floor_not_reached(min_checkpoint: u64, height: Option<u64>) -> RpcError {
    let first_unavailable = height.map_or(0, |height| height.saturating_add(1));
    RpcError::new(
        tonic::Code::Unavailable,
        format!(
            "{X_SUI_MIN_CHECKPOINT} is {min_checkpoint}, and this replica serves only checkpoints \
             below {first_unavailable}; retry, preferably on another replica"
        ),
    )
    .with_details(
        ErrorDetails::new().with_error_info(above_latest_available_info(
            "min_checkpoint",
            min_checkpoint,
            first_unavailable,
        )),
    )
}

/// Asserts `error` is [`floor_not_reached`] for `min_checkpoint` on a replica whose first
/// unavailable checkpoint is `first_unavailable`.
#[cfg(test)]
pub(crate) fn assert_floor_not_reached(
    status: &tonic::Status,
    min_checkpoint: u64,
    first_unavailable: u64,
) {
    use crate::ErrorReason;
    use crate::proto::google::rpc::ErrorInfo;
    use prost::Message;

    assert_eq!(status.code(), tonic::Code::Unavailable, "{status:?}");
    let details = crate::proto::google::rpc::Status::decode(status.details()).unwrap();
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
        ErrorReason::AboveLatestAvailable.as_str_name()
    );
    assert_eq!(error_info.domain, ErrorReason::DOMAIN);
    assert_eq!(
        error_info.metadata,
        [
            ("bound".to_owned(), "min_checkpoint".to_owned()),
            ("requestedCheckpoint".to_owned(), min_checkpoint.to_string()),
            (
                "firstUnavailableCheckpoint".to_owned(),
                first_unavailable.to_string()
            ),
        ]
        .into()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_is_a_checkpoint_number() {
        let parse = |value: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(value) = value {
                headers.insert(X_SUI_MIN_CHECKPOINT, value.parse().unwrap());
            }
            min_checkpoint_from_headers(&headers)
        };
        assert_eq!(parse(None).unwrap(), None);
        assert_eq!(parse(Some("0")).unwrap(), Some(0));
        assert_eq!(parse(Some("1234")).unwrap(), Some(1234));
        for invalid in ["", "-1", "1.5", "latest"] {
            assert_eq!(
                parse(Some(invalid)).unwrap_err().code(),
                tonic::Code::InvalidArgument
            );
        }
    }
}
