// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Who sent a request, as far as this server can tell: the client IP, the TCP peer, and the
//! caller's request id. Resolved by the access log for each request it logs.

use std::net::IpAddr;
use std::net::SocketAddr;

use http::HeaderMap;
use http::HeaderName;
use sui_types::traffic_control::ClientIdSource;
use sui_types::traffic_control::client_ip_from_forwarded_for;
use tonic::transport::server::TcpConnectInfo;
use tonic::transport::server::TlsConnectInfo;

/// Request header carrying the caller's own id for the request, so a service that calls this one
/// on behalf of its clients (e.g. GraphQL) can match this server's log lines to its own.
pub const X_SUI_RPC_REQUEST_ID: &str = "x-sui-rpc-request-id";

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

/// Longest `x-forwarded-for` value kept for logging. Longer values keep their end, which holds the
/// entries the operator's proxies appended.
const MAX_FORWARDED_FOR_BYTES: usize = 256;

/// Longest `x-sui-rpc-request-id` value kept for logging.
const MAX_REQUEST_ID_BYTES: usize = 128;

pub(crate) struct ClientIdentity {
    /// The client IP selected by the configured [`ClientIdSource`]: the TCP peer for
    /// `socket-addr`, or an `x-forwarded-for` entry. `None` when the configured source cannot
    /// supply one (a missing, short or unparseable header, or `x-forwarded-for: 0`).
    pub(crate) client_ip: Option<IpAddr>,
    /// The TCP peer of the connection, which is a proxy when one sits in front of this server.
    pub(crate) peer: Option<SocketAddr>,
    /// The `x-forwarded-for` header as received, lines joined by `", "`, keeping the last
    /// [`MAX_FORWARDED_FOR_BYTES`] bytes.
    pub(crate) forwarded_for: Option<String>,
    /// The caller's `x-sui-rpc-request-id`, capped at [`MAX_REQUEST_ID_BYTES`]. Any client can
    /// set it, so it identifies a request only when `peer` is a known caller such as a GraphQL
    /// pod.
    pub(crate) upstream_request_id: Option<String>,
}

impl ClientIdentity {
    pub(crate) fn resolve(
        source: &ClientIdSource,
        headers: &HeaderMap,
        extensions: &http::Extensions,
    ) -> Self {
        let peer = peer_addr(extensions);
        let client_ip = match source {
            ClientIdSource::SocketAddr => peer.map(|peer| peer.ip()),
            ClientIdSource::XForwardedFor(num_hops) => {
                let lines: Vec<&[u8]> = headers
                    .get_all(X_FORWARDED_FOR)
                    .iter()
                    .map(|line| line.as_bytes())
                    .collect();
                client_ip_from_forwarded_for(&lines, *num_hops).ok()
            }
        };
        let upstream_request_id = headers
            .get(X_SUI_RPC_REQUEST_ID)
            .and_then(|value| value.to_str().ok())
            .map(|id| id[..id.floor_char_boundary(MAX_REQUEST_ID_BYTES)].to_owned());
        Self {
            client_ip,
            peer,
            forwarded_for: forwarded_for_for_logging(headers),
            upstream_request_id,
        }
    }
}

/// The TCP peer address, from the connection info `sui_http` (fullnode) or tonic (kv-rpc) attach
/// to each request.
fn peer_addr(extensions: &http::Extensions) -> Option<SocketAddr> {
    if let Some(info) = extensions.get::<sui_http::ConnectInfo>() {
        return Some(info.remote_addr);
    }
    if let Some(info) = extensions.get::<TcpConnectInfo>() {
        return info.remote_addr();
    }
    extensions
        .get::<TlsConnectInfo<TcpConnectInfo>>()
        .and_then(|info| info.get_ref().remote_addr())
}

fn forwarded_for_for_logging(headers: &HeaderMap) -> Option<String> {
    let mut lines = headers.get_all(X_FORWARDED_FOR).iter();
    let mut joined = lines.next()?.as_bytes().to_vec();
    for line in lines {
        joined.extend_from_slice(b", ");
        joined.extend_from_slice(line.as_bytes());
    }
    let start = joined.len().saturating_sub(MAX_FORWARDED_FOR_BYTES);
    Some(String::from_utf8_lossy(&joined[start..]).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(
        source: ClientIdSource,
        forwarded_for: &[&str],
        peer: Option<&str>,
    ) -> ClientIdentity {
        let mut headers = HeaderMap::new();
        for line in forwarded_for {
            headers.append(X_FORWARDED_FOR, line.parse().unwrap());
        }
        let mut extensions = http::Extensions::new();
        if let Some(peer) = peer {
            extensions.insert(sui_http::ConnectInfo::<SocketAddr> {
                local_addr: "127.0.0.1:9000".parse().unwrap(),
                remote_addr: peer.parse().unwrap(),
            });
        }
        ClientIdentity::resolve(&source, &headers, &extensions)
    }

    #[test]
    fn socket_addr_source_uses_the_peer() {
        let identity = resolve(
            ClientIdSource::SocketAddr,
            &["6.6.6.6"],
            Some("10.0.0.1:5000"),
        );
        assert_eq!(identity.client_ip, Some("10.0.0.1".parse().unwrap()));
        assert_eq!(identity.forwarded_for.as_deref(), Some("6.6.6.6"));
    }

    #[test]
    fn forwarded_for_source_does_not_fall_back_to_the_peer() {
        let peer = Some("10.0.0.1:5000");
        let source = ClientIdSource::XForwardedFor(2);

        let identity = resolve(source.clone(), &["6.6.6.6, 1.1.1.1", "34.1.1.1"], peer);
        assert_eq!(identity.client_ip, Some("1.1.1.1".parse().unwrap()));
        assert_eq!(identity.peer, Some("10.0.0.1:5000".parse().unwrap()));
        assert_eq!(
            identity.forwarded_for.as_deref(),
            Some("6.6.6.6, 1.1.1.1, 34.1.1.1")
        );

        assert_eq!(resolve(source.clone(), &[], peer).client_ip, None);
        assert_eq!(resolve(source.clone(), &["1.1.1.1"], peer).client_ip, None);
        assert_eq!(
            resolve(ClientIdSource::XForwardedFor(0), &["1.1.1.1"], peer).client_ip,
            None
        );
    }

    #[test]
    fn logged_forwarded_for_keeps_the_proxy_appended_end() {
        let padding = ["6.6.6.6"; 100].join(", ");
        let identity = resolve(
            ClientIdSource::SocketAddr,
            &[&*padding, "1.1.1.1, 34.1.1.1"],
            None,
        );
        let logged = identity.forwarded_for.unwrap();
        assert_eq!(logged.len(), MAX_FORWARDED_FOR_BYTES);
        assert!(logged.ends_with("1.1.1.1, 34.1.1.1"), "{logged}");
    }
}
