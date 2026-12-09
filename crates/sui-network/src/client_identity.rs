// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! This module identifies the software that sends requests to the validator gRPC service.
//!
//! Clients send `client-sdk-type` and `client-sdk-version` request headers. The header names match
//! the ones that the Sui SDKs send to the GraphQL service. The server turns the header values into
//! Prometheus labels. The label functions here bound the set of possible label values, because any
//! client can put any value in these headers.

use http::HeaderMap;
use tonic::metadata::{AsciiMetadataValue, MetadataMap};

pub const CLIENT_SDK_TYPE_HEADER: &str = "client-sdk-type";
pub const CLIENT_SDK_VERSION_HEADER: &str = "client-sdk-version";

/// This label value is used when the request does not carry the header.
pub const LABEL_NONE: &str = "none";
/// This label value is used when the header value is not an accepted value.
pub const LABEL_OTHER: &str = "other";

/// These client type values are accepted verbatim as a metric label. The SDK values are copied
/// from `SDK_TYPE_WHITELIST` in `sui-indexer-alt-graphql/src/extensions/logging.rs`. Nothing
/// enforces that the two lists match, so a new SDK must be added to both.
const CLIENT_TYPE_ALLOWLIST: &[&str] = &[
    ClientType::Fullnode.as_str(),
    ClientType::Validator.as_str(),
    ClientType::SuiCore.as_str(),
    "rust",
    "typescript",
    "python",
];

/// This constant is the number of minor versions older than the server's version that are
/// accepted as a label.
/// Operators upgrade full nodes on their own schedule, so the window covers several releases.
const MAX_MINOR_VERSIONS_BEHIND: u64 = 6;
/// This constant is the number of minor versions newer than the server's version that are
/// accepted as a label.
/// A client can run a newer release than the validator during a rollout.
const MAX_MINOR_VERSIONS_AHEAD: u64 = 2;

/// A client type names the kind of Sui software that sends requests to a validator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientType {
    /// The client is a `sui-node` that runs as a full node.
    Fullnode,
    /// The client is a `sui-node` that runs as a validator.
    Validator,
    /// The client is any other program that uses the `sui-core` validator client. This type is
    /// the default, so callers outside `sui-node` are identified without any change on their side.
    SuiCore,
}

impl ClientType {
    pub const fn as_str(&self) -> &'static str {
        match self {
            ClientType::Fullnode => "fullnode",
            ClientType::Validator => "validator",
            ClientType::SuiCore => "sui-core",
        }
    }
}

/// A validator client attaches this identity to every request.
#[derive(Clone, Debug)]
pub struct ClientIdentity {
    client_type: AsciiMetadataValue,
    version: Option<AsciiMetadataValue>,
}

impl ClientIdentity {
    /// `version` is the release version of the client binary, e.g. `1.86.0`. Only its
    /// `major.minor` part is sent, because servers label requests with `major.minor` and the patch
    /// level is not disclosed. A version that cannot be parsed is not sent.
    pub fn new(client_type: ClientType, version: Option<&str>) -> Self {
        Self {
            client_type: AsciiMetadataValue::from_static(client_type.as_str()),
            version: version
                .and_then(parse_major_minor)
                .and_then(|(major, minor)| format!("{major}.{minor}").parse().ok()),
        }
    }

    pub fn insert_into(&self, metadata: &mut MetadataMap) {
        metadata.insert(CLIENT_SDK_TYPE_HEADER, self.client_type.clone());
        if let Some(version) = &self.version {
            metadata.insert(CLIENT_SDK_VERSION_HEADER, version.clone());
        }
    }
}

impl tonic::service::Interceptor for ClientIdentity {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        self.insert_into(request.metadata_mut());
        Ok(request)
    }
}

impl Default for ClientIdentity {
    fn default() -> Self {
        Self::new(ClientType::SuiCore, None)
    }
}

/// Converts the `client-sdk-type` header of a request into a label value from a fixed set.
pub fn client_type_label(headers: &HeaderMap) -> &'static str {
    let Some(value) = headers.get(CLIENT_SDK_TYPE_HEADER) else {
        return LABEL_NONE;
    };
    let Ok(value) = value.to_str() else {
        return LABEL_OTHER;
    };
    CLIENT_TYPE_ALLOWLIST
        .iter()
        .find(|allowed| **allowed == value)
        .copied()
        .unwrap_or(LABEL_OTHER)
}

/// A labeler converts the `client-sdk-version` header of a request into a `major.minor` label
/// value.
///
/// A version is accepted only when its major version equals the server's major version and its
/// minor version lies within a window around the server's minor version. All other values become
/// `other`. The window moves with each server release, so the number of label values stays bounded
/// without a configured allowlist. SDK versions use a different numbering scheme and therefore
/// usually become `other`.
pub struct ClientVersionLabeler {
    server_major: u64,
    lowest_minor: u64,
    /// This vector holds the label value for each accepted minor version, starting at
    /// `lowest_minor`. The labels are built once so that labelling a request does not allocate.
    labels: Vec<String>,
}

impl ClientVersionLabeler {
    /// `server_version` is the release version of the server binary, e.g. `1.86.0`. If it cannot
    /// be parsed, every client version is labelled `other`.
    pub fn new(server_version: &str) -> Self {
        let Some((server_major, server_minor)) = parse_major_minor(server_version) else {
            return Self {
                server_major: 0,
                lowest_minor: 0,
                labels: Vec::new(),
            };
        };
        let lowest_minor = server_minor.saturating_sub(MAX_MINOR_VERSIONS_BEHIND);
        let highest_minor = server_minor.saturating_add(MAX_MINOR_VERSIONS_AHEAD);
        Self {
            server_major,
            lowest_minor,
            labels: (lowest_minor..=highest_minor)
                .map(|minor| format!("{server_major}.{minor}"))
                .collect(),
        }
    }

    pub fn label(&self, headers: &HeaderMap) -> &str {
        let Some(value) = headers.get(CLIENT_SDK_VERSION_HEADER) else {
            return LABEL_NONE;
        };
        let Some((major, minor)) = value.to_str().ok().and_then(parse_major_minor) else {
            return LABEL_OTHER;
        };
        if major != self.server_major {
            return LABEL_OTHER;
        }
        minor
            .checked_sub(self.lowest_minor)
            .and_then(|offset| usize::try_from(offset).ok())
            .and_then(|offset| self.labels.get(offset))
            .map_or(LABEL_OTHER, String::as_str)
    }
}

/// Parses the leading `major.minor` of a version such as `1.86`, `1.86.0` or `1.86.0-abcdef`.
/// Each component must be a plain decimal number without a sign or leading zeros.
fn parse_major_minor(version: &str) -> Option<(u64, u64)> {
    let release = version
        .split_once('-')
        .map_or(version, |(release, _)| release);
    let mut parts = release.split('.');
    let major = parse_version_component(parts.next()?)?;
    let minor = parse_version_component(parts.next()?)?;
    Some((major, minor))
}

fn parse_version_component(component: &str) -> Option<u64> {
    let is_canonical = !component.is_empty()
        && component.bytes().all(|b| b.is_ascii_digit())
        && (component == "0" || !component.starts_with('0'));
    if is_canonical {
        component.parse().ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(client_type: Option<&str>, version: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(t) = client_type {
            headers.insert(CLIENT_SDK_TYPE_HEADER, t.parse().unwrap());
        }
        if let Some(v) = version {
            headers.insert(CLIENT_SDK_VERSION_HEADER, v.parse().unwrap());
        }
        headers
    }

    #[test]
    fn client_type_label_is_bounded() {
        assert_eq!(client_type_label(&headers(None, None)), LABEL_NONE);
        assert_eq!(
            client_type_label(&headers(Some("fullnode"), None)),
            "fullnode"
        );
        assert_eq!(
            client_type_label(&headers(Some("sui-core"), None)),
            "sui-core"
        );
        for allowed in CLIENT_TYPE_ALLOWLIST {
            assert_eq!(client_type_label(&headers(Some(allowed), None)), *allowed);
        }
        assert_eq!(
            CLIENT_TYPE_ALLOWLIST,
            &[
                "fullnode",
                "validator",
                "sui-core",
                "rust",
                "typescript",
                "python"
            ]
        );
        assert_eq!(
            client_type_label(&headers(Some("Fullnode"), None)),
            LABEL_OTHER
        );
        assert_eq!(
            client_type_label(&headers(Some("random-bot-12345"), None)),
            LABEL_OTHER
        );
    }

    #[test]
    fn client_version_label_is_bounded() {
        let labeler = ClientVersionLabeler::new("1.86.0");
        let label = |v: Option<&str>| labeler.label(&headers(None, v)).to_string();
        assert_eq!(label(None), LABEL_NONE);
        assert_eq!(label(Some("1.86.0")), "1.86");
        assert_eq!(label(Some("1.86.2-abcdef0")), "1.86");
        assert_eq!(label(Some("1.80.1")), "1.80");
        assert_eq!(label(Some("1.79.0")), LABEL_OTHER);
        assert_eq!(label(Some("1.88.0")), "1.88");
        assert_eq!(label(Some("1.89.0")), LABEL_OTHER);
        assert_eq!(label(Some("2.86.0")), LABEL_OTHER);
        assert_eq!(label(Some("garbage")), LABEL_OTHER);
        assert_eq!(label(Some("1.999999999999999999999")), LABEL_OTHER);
        assert_eq!(label(Some("+1.86.0")), LABEL_OTHER);
        assert_eq!(label(Some("1.086.0")), LABEL_OTHER);
        assert_eq!(label(Some("1-86")), LABEL_OTHER);
        assert_eq!(label(Some("1.86")), "1.86");
    }

    #[test]
    fn version_window_starts_at_zero_for_low_server_minor() {
        let labeler = ClientVersionLabeler::new("2.3.0");
        let label = |v: &str| labeler.label(&headers(None, Some(v))).to_string();
        assert_eq!(label("2.0.0"), "2.0");
        assert_eq!(label("2.3.1"), "2.3");
        assert_eq!(label("2.5.0"), "2.5");
        assert_eq!(label("2.6.0"), LABEL_OTHER);
        assert_eq!(label("1.99.0"), LABEL_OTHER);
    }

    #[test]
    fn server_version_with_git_revision_is_parsed() {
        let headers = headers(None, Some("1.86.1"));
        assert_eq!(
            ClientVersionLabeler::new("1.86.0-abcdef0").label(&headers),
            "1.86"
        );
        assert_eq!(
            ClientVersionLabeler::new("unknown").label(&headers),
            LABEL_OTHER
        );
    }

    #[test]
    fn identity_inserts_headers() {
        let mut metadata = MetadataMap::new();
        ClientIdentity::new(ClientType::Fullnode, Some("1.86.0")).insert_into(&mut metadata);
        assert_eq!(metadata.get(CLIENT_SDK_TYPE_HEADER).unwrap(), "fullnode");
        assert_eq!(metadata.get(CLIENT_SDK_VERSION_HEADER).unwrap(), "1.86");

        let mut metadata = MetadataMap::new();
        ClientIdentity::new(ClientType::Fullnode, Some("not-a-version")).insert_into(&mut metadata);
        assert!(metadata.get(CLIENT_SDK_VERSION_HEADER).is_none());

        let mut metadata = MetadataMap::new();
        ClientIdentity::default().insert_into(&mut metadata);
        assert_eq!(metadata.get(CLIENT_SDK_TYPE_HEADER).unwrap(), "sui-core");
        assert!(metadata.get(CLIENT_SDK_VERSION_HEADER).is_none());
    }

    #[test]
    fn interceptor_attaches_identity() {
        use tonic::service::Interceptor;

        let mut identity = ClientIdentity::new(ClientType::Validator, Some("1.86.0"));
        let request = identity.call(tonic::Request::new(())).unwrap();
        assert_eq!(
            request.metadata().get(CLIENT_SDK_TYPE_HEADER).unwrap(),
            "validator"
        );
        assert_eq!(
            request.metadata().get(CLIENT_SDK_VERSION_HEADER).unwrap(),
            "1.86"
        );
    }
}
