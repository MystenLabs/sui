// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! One `debug` line per gRPC request under the [`ACCESS_LOG_TARGET`] target, saying who called
//! which method, how it ended and how much it sent. Off unless the target is enabled, e.g.
//! `RUST_LOG=info,grpc_access=debug`.
//!
//! The line is written when the response body ends, fails, or is dropped (a client that cancels a
//! stream), so it covers streaming responses through their last message. A trailers-only response
//! (a status in the response headers, how a handler's `Err` is sent) is final and its empty body
//! may never be polled, so it is logged when the headers arrive. Non-gRPC requests (such as
//! `/health`) are not logged.

use std::time::Instant;

use http::HeaderMap;
use http::HeaderName;
use http::request;
use http::response;
use sui_http::middleware::callback::MakeCallbackHandler;
use sui_http::middleware::callback::RequestHandler;
use sui_http::middleware::callback::ResponseHandler;
use tonic::Code;

use crate::client_identity::ClientIdentity;

/// The tracing target of the access line.
pub const ACCESS_LOG_TARGET: &str = "grpc_access";

const GRPC_STATUS: HeaderName = HeaderName::from_static("grpc-status");

/// Request parameters a handler reports for the access line, by inserting this into its
/// response's extensions (see [`RequestSummary::attach`]). Unset fields are left off the line.
#[derive(Clone, Copy, Debug, Default)]
pub struct RequestSummary {
    /// The checkpoint a request names by sequence number.
    pub checkpoint: Option<u64>,
    /// Whether a request names its checkpoint by digest.
    pub by_digest: bool,
    /// The number of keys a batch request names.
    pub batch_size: Option<usize>,
    /// The requested inclusive start checkpoint of a list request.
    pub start_checkpoint: Option<u64>,
    /// The requested exclusive end checkpoint of a list request.
    pub end_checkpoint: Option<u64>,
}

impl RequestSummary {
    pub fn attach<T>(self, mut response: tonic::Response<T>) -> tonic::Response<T> {
        response.extensions_mut().insert(self);
        response
    }
}

/// Builds one [`AccessLog`] per request, for `sui_http`'s `CallbackLayer`.
///
/// Must sit inside [`crate::ClientIdentityLayer`], whose identity it logs.
#[derive(Clone, Copy, Debug, Default)]
pub struct MakeAccessLog;

impl MakeCallbackHandler for MakeAccessLog {
    type RequestHandler = AccessLogRequest;
    type ResponseHandler = AccessLog;

    fn make_handler(&self, request: &request::Parts) -> (AccessLogRequest, AccessLog) {
        let entry = (tracing::enabled!(target: ACCESS_LOG_TARGET, tracing::Level::DEBUG)
            && is_grpc(&request.headers))
        .then(|| {
            Box::new(Entry {
                uri: request.uri.clone(),
                start: Instant::now(),
                identity: request
                    .extensions
                    .get::<ClientIdentity>()
                    .cloned()
                    .unwrap_or_default(),
                summary: None,
                code: None,
                messages_sent: 0,
                bytes_sent: 0,
            })
        });
        (AccessLogRequest, AccessLog { entry })
    }
}

fn is_grpc(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .is_some_and(|content_type| content_type.as_bytes().starts_with(b"application/grpc"))
}

pub struct AccessLogRequest;

impl RequestHandler for AccessLogRequest {}

/// Collects one request's access line and writes it when the response ends.
pub struct AccessLog {
    /// `None` when the line is disabled or already written.
    entry: Option<Box<Entry>>,
}

struct Entry {
    /// The request URI; its path is the gRPC method.
    uri: http::Uri,
    start: Instant,
    identity: ClientIdentity,
    summary: Option<RequestSummary>,
    /// The gRPC status code, from the response headers of a trailers-only response or from the
    /// trailers.
    code: Option<Code>,
    /// Response body data frames sent.
    messages_sent: u64,
    /// Response body bytes sent, after compression.
    bytes_sent: u64,
}

impl Entry {
    fn record_code(&mut self, headers: &HeaderMap) {
        if let Some(status) = headers.get(GRPC_STATUS) {
            self.code = Some(Code::from_bytes(status.as_bytes()));
        }
    }

    fn log(&self, ended: &'static str) {
        let identity = &self.identity;
        let summary = self.summary.unwrap_or_default();
        tracing::debug!(
            target: ACCESS_LOG_TARGET,
            method = self.uri.path(),
            code = self.code.map(tracing::field::debug),
            ended,
            elapsed_ms = self.start.elapsed().as_millis() as u64,
            messages_sent = self.messages_sent,
            bytes_sent = self.bytes_sent,
            client_ip = identity.client_ip_field(),
            peer = identity.peer.map(tracing::field::display),
            forwarded_for = identity.forwarded_for.as_deref(),
            upstream_request_id = identity.upstream_request_id.as_deref(),
            checkpoint = summary.checkpoint,
            by_digest = summary.by_digest.then_some(true),
            batch_size = summary.batch_size,
            start_checkpoint = summary.start_checkpoint,
            end_checkpoint = summary.end_checkpoint,
            "grpc request",
        );
    }
}

impl AccessLog {
    fn finish(&mut self, ended: &'static str) {
        if let Some(entry) = self.entry.take() {
            entry.log(ended);
        }
    }
}

impl ResponseHandler for AccessLog {
    fn on_response(&mut self, response: &response::Parts) {
        if let Some(entry) = &mut self.entry {
            entry.summary = response.extensions.get::<RequestSummary>().copied();
            if response.headers.contains_key(GRPC_STATUS) {
                entry.record_code(&response.headers);
                self.finish("trailers_only");
            }
        }
    }

    fn on_service_error<E>(&mut self, _error: &E)
    where
        E: std::fmt::Display + 'static,
    {
        self.finish("service_error");
    }

    fn on_body_chunk<B>(&mut self, chunk: &B)
    where
        B: bytes::Buf,
    {
        if let Some(entry) = &mut self.entry {
            entry.messages_sent += 1;
            entry.bytes_sent += chunk.remaining() as u64;
        }
    }

    fn on_end_of_stream(&mut self, trailers: Option<&HeaderMap>) {
        if let (Some(entry), Some(trailers)) = (&mut self.entry, trailers) {
            entry.record_code(trailers);
        }
        self.finish("end_of_stream");
    }

    fn on_body_error<E>(&mut self, _error: &E)
    where
        E: std::fmt::Display + 'static,
    {
        self.finish("body_error");
    }
}

impl Drop for AccessLog {
    fn drop(&mut self) {
        self.finish("dropped");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The log lines `f` writes at `debug` and above.
    fn capture(f: impl FnOnce()) -> Vec<String> {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = captured.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn grpc_request(identity: Option<ClientIdentity>) -> request::Parts {
        let (mut parts, ()) = http::Request::builder()
            .uri("/sui.rpc.v2.LedgerService/GetCheckpoint")
            .header(http::header::CONTENT_TYPE, "application/grpc")
            .body(())
            .unwrap()
            .into_parts();
        if let Some(identity) = identity {
            parts.extensions.insert(identity);
        }
        parts
    }

    #[test]
    fn logs_one_line_with_identity_summary_and_trailer_status() {
        let lines = capture(|| {
            let identity = ClientIdentity {
                client_ip: Some("1.1.1.1".parse().unwrap()),
                peer: Some("10.0.0.1:5000".parse().unwrap()),
                forwarded_for: Some("1.1.1.1, 34.1.1.1".to_owned()),
                upstream_request_id: Some("graphql-request-7".to_owned()),
            };
            let (_, mut log) = MakeAccessLog.make_handler(&grpc_request(Some(identity)));

            let (mut response, ()) = http::Response::new(()).into_parts();
            response.extensions.insert(RequestSummary {
                checkpoint: Some(42),
                ..Default::default()
            });
            log.on_response(&response);
            log.on_body_chunk(&bytes::Bytes::from_static(b"12345"));
            log.on_body_chunk(&bytes::Bytes::from_static(b"678"));
            let mut trailers = HeaderMap::new();
            trailers.insert(GRPC_STATUS, "5".parse().unwrap());
            log.on_end_of_stream(Some(&trailers));
            drop(log);
        });

        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        for field in [
            "grpc_access",
            "method=\"/sui.rpc.v2.LedgerService/GetCheckpoint\"",
            "code=NotFound",
            "ended=\"end_of_stream\"",
            "messages_sent=2",
            "bytes_sent=8",
            "client_ip=1.1.1.1",
            "peer=10.0.0.1:5000",
            "forwarded_for=\"1.1.1.1, 34.1.1.1\"",
            "upstream_request_id=\"graphql-request-7\"",
            "checkpoint=42",
        ] {
            assert!(line.contains(field), "missing {field} in {line}");
        }
        assert!(!line.contains("batch_size"), "{line}");
    }

    #[test]
    fn trailers_only_response_is_logged_without_polling_the_body() {
        let lines = capture(|| {
            let (_, mut log) = MakeAccessLog.make_handler(&grpc_request(None));
            let (mut response, ()) = http::Response::new(()).into_parts();
            response.headers.insert(GRPC_STATUS, "4".parse().unwrap());
            log.on_response(&response);
            drop(log);
        });

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("code=DeadlineExceeded"), "{}", lines[0]);
        assert!(lines[0].contains("ended=\"trailers_only\""), "{}", lines[0]);
    }

    #[test]
    fn cancelled_stream_is_logged_when_dropped() {
        let lines = capture(|| {
            let (_, mut log) = MakeAccessLog.make_handler(&grpc_request(None));
            log.on_response(&http::Response::new(()).into_parts().0);
            log.on_body_chunk(&bytes::Bytes::from_static(b"1"));
            drop(log);
        });

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("ended=\"dropped\""), "{}", lines[0]);
        assert!(!lines[0].contains("code="), "{}", lines[0]);
        assert!(!lines[0].contains("client_ip="), "{}", lines[0]);
    }

    #[test]
    fn non_grpc_request_is_not_logged() {
        let lines = capture(|| {
            let (parts, ()) = http::Request::builder()
                .uri("/health")
                .body(())
                .unwrap()
                .into_parts();
            let (_, mut log) = MakeAccessLog.make_handler(&parts);
            log.on_response(&http::Response::new(()).into_parts().0);
            log.on_end_of_stream(None);
        });

        assert!(lines.is_empty(), "{lines:?}");
    }
}
