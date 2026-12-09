// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Who sent a request: the client IP, the TCP peer, and the caller's request id, resolved once per
//! request by [`ClientIdentityLayer`] and read by handlers and log lines through
//! [`ClientIdentity::of`].

use std::net::IpAddr;
use std::net::SocketAddr;
use std::task::Context;
use std::task::Poll;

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

/// Longest `x-forwarded-for` value kept for logging; longer values are cut at a character
/// boundary.
const MAX_FORWARDED_FOR_BYTES: usize = 256;

/// Longest `x-sui-rpc-request-id` value kept for logging.
const MAX_REQUEST_ID_BYTES: usize = 128;

/// Who sent one request, as far as this server can tell.
#[derive(Clone, Debug, Default)]
pub struct ClientIdentity {
    /// The client IP selected by the configured [`ClientIdSource`]: the TCP peer for
    /// `socket-addr`, or an `x-forwarded-for` entry. `None` when the configured source cannot
    /// supply one (a missing, short or unparseable header, or `x-forwarded-for: 0`).
    pub client_ip: Option<IpAddr>,
    /// The TCP peer of the connection, which is a proxy when one sits in front of this server.
    pub peer: Option<SocketAddr>,
    /// The `x-forwarded-for` header as received, lines joined by `", "`, capped at
    /// [`MAX_FORWARDED_FOR_BYTES`].
    pub forwarded_for: Option<String>,
    /// The caller's `x-sui-rpc-request-id`, capped at [`MAX_REQUEST_ID_BYTES`]. Any client can
    /// set it, so it identifies a request only when `peer` is a known caller such as a GraphQL
    /// pod.
    pub upstream_request_id: Option<String>,
}

impl ClientIdentity {
    /// The identity [`ClientIdentityLayer`] resolved for `request`, or an empty one on a server
    /// without that layer.
    pub fn of<T>(request: &tonic::Request<T>) -> Self {
        request
            .extensions()
            .get::<Self>()
            .cloned()
            .unwrap_or_default()
    }

    /// `client_ip` as a log field, absent from the line when unknown.
    pub fn client_ip_field(&self) -> Option<tracing::field::DisplayValue<IpAddr>> {
        self.client_ip.map(tracing::field::display)
    }

    fn resolve(
        source: &ClientIdSource,
        headers: &HeaderMap,
        extensions: &http::Extensions,
    ) -> Self {
        let peer = peer_addr(extensions);
        let forwarded_for = forwarded_for_for_logging(headers);
        let client_ip = match source {
            ClientIdSource::SocketAddr => peer.map(|peer| peer.ip()),
            ClientIdSource::XForwardedFor(num_hops) => forwarded_for_client_ip(headers, *num_hops),
        };
        let upstream_request_id = headers
            .get(X_SUI_RPC_REQUEST_ID)
            .and_then(|value| value.to_str().ok())
            .map(|id| id[..id.floor_char_boundary(MAX_REQUEST_ID_BYTES)].to_owned());
        Self {
            client_ip,
            peer,
            forwarded_for,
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

fn forwarded_for_client_ip(headers: &HeaderMap, num_hops: usize) -> Option<IpAddr> {
    let mut values = headers.get_all(X_FORWARDED_FOR).iter();
    let first = values.next()?.to_str().ok()?;
    let Some(second) = values.next() else {
        return client_ip_from_forwarded_for(&[first], num_hops).ok();
    };
    let lines = [Ok(first), second.to_str()]
        .into_iter()
        .chain(values.map(|value| value.to_str()))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    client_ip_from_forwarded_for(&lines, num_hops).ok()
}

fn forwarded_for_for_logging(headers: &HeaderMap) -> Option<String> {
    let mut joined: Option<String> = None;
    for value in headers.get_all(X_FORWARDED_FOR) {
        let line = String::from_utf8_lossy(value.as_bytes());
        match &mut joined {
            None => joined = Some(line.into_owned()),
            Some(joined) => {
                joined.push_str(", ");
                joined.push_str(&line);
            }
        }
        if joined
            .as_ref()
            .is_some_and(|j| j.len() >= MAX_FORWARDED_FOR_BYTES)
        {
            break;
        }
    }
    joined.map(|mut joined| {
        joined.truncate(joined.floor_char_boundary(MAX_FORWARDED_FOR_BYTES));
        joined
    })
}

/// Resolves each request's [`ClientIdentity`] into its extensions.
///
/// Must sit outside every layer and handler that reads the identity, including the access log
/// ([`crate::MakeAccessLog`]).
#[derive(Clone, Debug, Default)]
pub struct ClientIdentityLayer {
    source: ClientIdSource,
}

impl ClientIdentityLayer {
    pub fn new(source: ClientIdSource) -> Self {
        Self { source }
    }
}

impl<S> tower::Layer<S> for ClientIdentityLayer {
    type Service = ClientIdentityService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ClientIdentityService {
            inner,
            source: self.source.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClientIdentityService<S> {
    inner: S,
    source: ClientIdSource,
}

impl<S, B> tower::Service<http::Request<B>> for ClientIdentityService<S>
where
    S: tower::Service<http::Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<B>) -> Self::Future {
        let identity =
            ClientIdentity::resolve(&self.source, request.headers(), request.extensions());
        request.extensions_mut().insert(identity);
        self.inner.call(request)
    }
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
    fn logged_forwarded_for_is_capped() {
        let long = ["1.1.1.1"; 100].join(", ");
        let identity = resolve(ClientIdSource::SocketAddr, &[&*long, &*long], None);
        assert_eq!(
            identity.forwarded_for.unwrap().len(),
            MAX_FORWARDED_FOR_BYTES
        );
    }
}
