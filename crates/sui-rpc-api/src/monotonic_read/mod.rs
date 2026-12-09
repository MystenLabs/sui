// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Monotonic reads across load-balanced replicas.
//!
//! A client sends the highest checkpoint it has seen in [`X_SUI_MIN_CHECKPOINT`], its floor. The
//! server holds an opted-in request until the height the method reads from reaches the floor,
//! and refuses it with a retryable `UNAVAILABLE` when it does not get there in time, so the client
//! retries with backoff, on any replica, instead of being answered from older data than it has
//! already seen.
//!
//! - The method table ([`method_entry`]) maps every gRPC method the fullnode mounts to its
//!   [`MethodGroup`], which names the height its requests wait for.
//! - [`GroupHeights`] holds a `watch` receiver of each group's [`GroupHeight`]. On the fullnode a
//!   task refreshes every group's height but Streams' from the node's stores whenever the
//!   executed checkpoint or the rpc indexes advance ([`HeightChanges`]), and at no other time.
//!   The subscription service publishes Streams' as it delivers each checkpoint.
//! - [`MonotonicReadLayer`] admits or refuses each request before its body is decoded, so it sees
//!   only the method path and the headers, never read masks or selectors. It hands the handler
//!   the floor it admitted a request at and the History height then (`AdmittedFloor`), for
//!   answers that depend on data the method's group height does not cover. Once the handler
//!   returns, it stamps answers with `x-sui-checkpoint-height`, a checkpoint that bounds what
//!   the answer read, whether or not the request carried a floor; the floor decides only
//!   whether a request waits or is refused. The [`MonotonicReadLayer`] documentation gives which
//!   answers carry a stamp, the checkpoint each carries, and why it bounds the answer.
//!
//! A stamp bounds the ledger records and the state an answer holds. Display output is not part of
//! them: every handler renders an object's Display with the newest template at render time, in
//! unary answers, in each page and in each item of a stream alike, so a template edited during a
//! stream or between pages shows on the items rendered after the edit.

mod heights;
mod layer;
mod methods;

pub(crate) use heights::{FullnodeStore, spawn_fullnode_heights_task};
pub use heights::{GroupHeight, GroupHeights, HeightChanges};
#[cfg(test)]
pub(crate) use layer::TestStore;
pub use layer::{MonotonicReadLayer, MonotonicReadMetrics};
pub use methods::{MethodEntry, MethodGroup, method_entry};

use std::time::Duration;

use http::HeaderMap;

use crate::ErrorDetails;
use crate::RpcError;
use crate::ledger_history::query_options::above_latest_available_info;

/// Request header carrying the highest checkpoint the client has seen, as decimal ASCII. A server
/// that honors it answers only once it can serve data up to at least that checkpoint.
pub const X_SUI_MIN_CHECKPOINT: &str = "x-sui-min-checkpoint";

/// How long a wait layer held a request for its floor: from finding the height below the floor
/// until the height reached it or the wait ran out. The fullnode's [`MonotonicReadLayer`] and
/// kv-rpc's admission layer put it in the extensions of the response to every request they held,
/// whether they then served or refused it; a response to a request that was not held carries
/// none. A request whose deadline ends it while it is held, or while its handler runs after the
/// wait, gets its response from the timeout layer above, which carries none either.
/// [`crate::RpcMetricsMakeCallbackHandler`] reads it to split each request's latency into this
/// wait and the time spent serving the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonotonicReadWait(pub Duration);

/// What the fullnode's [`MonotonicReadLayer`] admitted a request at, in the request's
/// extensions. The layer admits a request once its method group's height reaches the floor; a
/// handler whose answers can depend on data that trails that height checks them against
/// `history`. Servers without the layer (validators, sui-fork, Simulacrum) never set it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdmittedFloor {
    pub floor: u64,
    /// The History height when the layer admitted the request: the highest checkpoint every rpc
    /// index had committed, capped at the executed checkpoint, or the executed checkpoint on a
    /// server without rpc indexes. Published heights never run ahead of the stores, so every rpc
    /// index has committed at least this checkpoint while the handler runs.
    pub history: GroupHeight,
}

/// The highest checkpoint any item of a listing stream comes from, in the extensions of the
/// response that carries the stream. A listing's handler fixes it from its indexes before it
/// returns the stream, and reads nothing above it, so it bounds items read after the response
/// headers are sent. The fullnode's [`MonotonicReadLayer`] stamps it, or the request's floor if
/// that is higher, on the answer to a listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListingHeight(pub u64);

/// The floor `headers` asks for, or `None` when the request does not opt in. `INVALID_ARGUMENT`
/// for a value that is not a checkpoint number, or for a header sent more than once.
pub fn min_checkpoint_from_headers(headers: &HeaderMap) -> Result<Option<u64>, RpcError> {
    let mut values = headers.get_all(X_SUI_MIN_CHECKPOINT).iter();
    let Some(value) = values.next() else {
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
    // The values may name different floors, and the server cannot tell which one the client
    // has seen.
    if values.next().is_some() {
        return Err(invalid("header is sent more than once".to_owned()));
    }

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
/// client saw that checkpoint elsewhere, so the fleet reaches it: the client retries the same
/// request with backoff, on any replica. `height` is the replica's height for the method, `None`
/// if it has none.
pub fn floor_not_reached(min_checkpoint: u64, height: Option<u64>) -> RpcError {
    let first_unavailable = height.map_or(0, |height| height.saturating_add(1));
    RpcError::new(
        tonic::Code::Unavailable,
        format!(
            "{X_SUI_MIN_CHECKPOINT} is {min_checkpoint}, and this replica serves only checkpoints \
             below {first_unavailable}; retry with backoff"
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

/// Asserts `status` is [`floor_not_reached`] for `min_checkpoint` on a replica whose first
/// unavailable checkpoint is `first_unavailable`.
#[cfg(test)]
pub(crate) fn assert_floor_not_reached(
    status: &crate::proto::google::rpc::Status,
    min_checkpoint: u64,
    first_unavailable: u64,
) {
    use crate::ErrorReason;
    use crate::proto::google::rpc::ErrorInfo;

    assert_eq!(status.code, tonic::Code::Unavailable as i32, "{status:?}");
    let error_infos: Vec<ErrorInfo> = status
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

        let mut repeated = HeaderMap::new();
        repeated.append(X_SUI_MIN_CHECKPOINT, "5".parse().unwrap());
        repeated.append(X_SUI_MIN_CHECKPOINT, "10".parse().unwrap());
        assert_eq!(
            min_checkpoint_from_headers(&repeated).unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }
}
