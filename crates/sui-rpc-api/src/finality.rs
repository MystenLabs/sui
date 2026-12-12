// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Finality levels for RPC reads and subscriptions.
//!
//! A request names the least settled data it accepts in the [`X_SUI_FINALITY_LEVEL`] header; a
//! request without the header accepts only `certified` data.
//!
//! - `certified` (default): reads checkpoint-committed state via `CommittedCache` and stamps
//!   answers with the committed checkpoint height (`H_commit`), across fullnodes, consensus
//!   observers, and validators alike.
//! - `executed`: reads live state (including uncommitted execution outputs) and omits the
//!   checkpoint-height stamp. Required for validator locally built subscriptions, which stream
//!   checkpoints and transactions before certification.

use http::HeaderMap;
use tonic::Code;

use crate::RpcError;

/// Request header naming the least settled data a request accepts: `executed` or `certified`.
pub const X_SUI_FINALITY_LEVEL: &str = "x-sui-finality-level";

/// How settled data must be for a request to accept it, from least to most settled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FinalityLevel {
    /// Executed locally, before its checkpoint is certified.
    Executed,
    /// In a checkpoint certified by a quorum of validators and committed to the store.
    Certified,
}

impl FinalityLevel {
    pub(crate) fn header_value(self) -> &'static str {
        match self {
            Self::Executed => "executed",
            Self::Certified => "certified",
        }
    }

    /// The level `headers` asks for: `Certified` when absent, `INVALID_ARGUMENT` when unknown or
    /// repeated.
    pub(crate) fn from_headers(headers: &HeaderMap) -> Result<Self, RpcError> {
        let mut values = headers.get_all(X_SUI_FINALITY_LEVEL).iter();
        let Some(value) = values.next() else {
            return Ok(Self::Certified);
        };
        if values.next().is_some() {
            return Err(RpcError::new(
                Code::InvalidArgument,
                format!("{X_SUI_FINALITY_LEVEL} may appear at most once"),
            ));
        }
        [Self::Executed, Self::Certified]
            .into_iter()
            .find(|level| value.as_bytes() == level.header_value().as_bytes())
            .ok_or_else(|| {
                RpcError::new(
                    Code::InvalidArgument,
                    format!(
                        "{X_SUI_FINALITY_LEVEL}: unknown level {value:?}; expected executed or \
                         certified"
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(levels: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for level in levels {
            headers.append(X_SUI_FINALITY_LEVEL, level.parse().unwrap());
        }
        headers
    }

    #[test]
    fn header_names_the_least_settled_level_accepted() {
        let parse = |levels: &[&str]| FinalityLevel::from_headers(&headers(levels));
        assert_eq!(parse(&[]).unwrap(), FinalityLevel::Certified);
        assert_eq!(parse(&["executed"]).unwrap(), FinalityLevel::Executed);
        assert_eq!(parse(&["certified"]).unwrap(), FinalityLevel::Certified);
        for invalid in [
            &[""][..],
            &["Certified"],
            &["ordered"],
            &["executed", "executed"],
            &["certified", "executed"],
        ] {
            assert_eq!(
                parse(invalid).unwrap_err().code(),
                tonic::Code::InvalidArgument,
                "{invalid:?}"
            );
        }
    }
}
