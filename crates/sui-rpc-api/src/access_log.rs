// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! One `debug` line per gRPC request under the [`ACCESS_LOG_TARGET`] target, saying who called
//! which method, how it ended and how much it sent. Off unless the target is enabled, e.g.
//! `RUST_LOG=info,grpc_access=debug`.
//!
//! The line is written when the response body ends, fails, or is dropped (a client that cancels a
//! stream), so it covers streaming responses through their last message. A response whose status
//! is in its headers (a trailers-only gRPC response, how a handler's `Err` is sent, or a plain
//! HTTP error such as an unknown path) is final and its empty body may never be polled, so it is
//! logged when the headers arrive. Non-gRPC requests (such as `/health`) are not logged.
//!
//! Request parameters come from the [`RequestSummary`] a handler attaches to a successful
//! response, so lines for failed requests carry none: a `tonic::Status` has no extensions.

use std::time::Instant;

use http::HeaderMap;
use http::request;
use http::response;
use sui_http::middleware::callback::MakeCallbackHandler;
use sui_http::middleware::callback::ResponseHandler;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId;
use sui_types::traffic_control::ClientIdSource;
use tonic::Code;

use crate::client_identity::ClientIdentity;
use crate::metrics::GRPC_STATUS;
use crate::metrics::is_grpc_content_type;

/// The tracing target of the access line.
pub const ACCESS_LOG_TARGET: &str = "grpc_access";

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
    /// A `GetCheckpoint` request, which names its checkpoint by sequence number or digest, or
    /// asks for the latest one.
    pub fn get_checkpoint(request: &GetCheckpointRequest) -> Self {
        match &request.checkpoint_id {
            Some(CheckpointId::SequenceNumber(sequence_number)) => Self {
                checkpoint: Some(*sequence_number),
                ..Default::default()
            },
            Some(CheckpointId::Digest(_)) => Self {
                by_digest: true,
                ..Default::default()
            },
            _ => Self::default(),
        }
    }

    /// A batch request naming `batch_size` keys.
    pub fn batch(batch_size: usize) -> Self {
        Self {
            batch_size: Some(batch_size),
            ..Default::default()
        }
    }

    /// A list request over the checkpoints from `start_checkpoint` to `end_checkpoint`, as
    /// requested.
    pub fn list(start_checkpoint: Option<u64>, end_checkpoint: Option<u64>) -> Self {
        Self {
            start_checkpoint,
            end_checkpoint,
            ..Default::default()
        }
    }

    /// Attaches this summary to `response` for its access line, when that line is enabled.
    pub fn attach<T>(self, mut response: tonic::Response<T>) -> tonic::Response<T> {
        if access_log_enabled() {
            response.extensions_mut().insert(self);
        }
        response
    }
}

fn access_log_enabled() -> bool {
    tracing::event_enabled!(target: ACCESS_LOG_TARGET, tracing::Level::DEBUG)
}

/// Builds one [`AccessLog`] per request, for `sui_http`'s `CallbackLayer`. `client_id_source`
/// selects how the logged client IP is resolved; see [`ClientIdSource`].
#[derive(Clone, Debug, Default)]
pub struct MakeAccessLog {
    client_id_source: ClientIdSource,
}

impl MakeAccessLog {
    pub fn new(client_id_source: ClientIdSource) -> Self {
        Self { client_id_source }
    }
}

impl MakeCallbackHandler for MakeAccessLog {
    type RequestHandler = ();
    type ResponseHandler = AccessLog;

    fn make_handler(&self, request: &request::Parts) -> ((), AccessLog) {
        let entry = (access_log_enabled()
            && request
                .headers
                .get(http::header::CONTENT_TYPE)
                .is_some_and(is_grpc_content_type))
        .then(|| {
            Box::new(Entry {
                uri: request.uri.clone(),
                start: Instant::now(),
                identity: ClientIdentity::resolve(
                    &self.client_id_source,
                    &request.headers,
                    &request.extensions,
                ),
                summary: RequestSummary::default(),
                code: None,
                http_status: None,
                frames_sent: 0,
                bytes_sent: 0,
            })
        });
        ((), AccessLog { entry })
    }
}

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
    summary: RequestSummary,
    /// The gRPC status code, from the response headers of a trailers-only response or from the
    /// trailers.
    code: Option<Code>,
    /// The HTTP status of a response that is not a gRPC response (no `grpc-status`, and not
    /// `200 OK`), such as `404 Not Found` for an unknown path.
    http_status: Option<http::StatusCode>,
    /// Response body data frames sent. A frame may hold several gRPC messages.
    frames_sent: u64,
    /// Response body bytes sent, after compression.
    bytes_sent: u64,
}

impl Entry {
    /// Records the status in `headers` (response headers or trailers), returning whether there was
    /// one.
    fn record_code(&mut self, headers: &HeaderMap) -> bool {
        let Some(status) = headers.get(GRPC_STATUS) else {
            return false;
        };
        self.code = Some(Code::from_bytes(status.as_bytes()));
        true
    }

    fn log(&self, ended: &'static str) {
        let identity = &self.identity;
        let summary = &self.summary;
        tracing::debug!(
            target: ACCESS_LOG_TARGET,
            method = self.uri.path(),
            code = self.code.map(tracing::field::debug),
            http_status = self.http_status.map(|status| status.as_u16()),
            ended,
            elapsed_ms = self.start.elapsed().as_millis() as u64,
            frames_sent = self.frames_sent,
            bytes_sent = self.bytes_sent,
            client_ip = identity.client_ip.map(tracing::field::display),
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
            if let Some(summary) = response.extensions.get::<RequestSummary>() {
                entry.summary = *summary;
            }
            if entry.record_code(&response.headers) {
                self.finish("trailers_only");
            } else if response.status != http::StatusCode::OK {
                entry.http_status = Some(response.status);
                self.finish("http_error");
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
            entry.frames_sent += 1;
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

    fn grpc_request() -> request::Parts {
        let (mut parts, ()) = http::Request::builder()
            .uri("/sui.rpc.v2.LedgerService/GetCheckpoint")
            .header(http::header::CONTENT_TYPE, "application/grpc")
            .header("x-forwarded-for", "6.6.6.6, 1.1.1.1, 34.1.1.1")
            .header(crate::X_SUI_RPC_REQUEST_ID, "graphql-request-7")
            .body(())
            .unwrap()
            .into_parts();
        parts
            .extensions
            .insert(sui_http::ConnectInfo::<std::net::SocketAddr> {
                local_addr: "127.0.0.1:9000".parse().unwrap(),
                remote_addr: "10.0.0.1:5000".parse().unwrap(),
            });
        parts
    }

    #[test]
    fn logs_one_line_with_identity_summary_and_trailer_status() {
        let lines = capture(|| {
            let (_, mut log) =
                MakeAccessLog::new(ClientIdSource::XForwardedFor(2)).make_handler(&grpc_request());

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
            "frames_sent=2",
            "bytes_sent=8",
            "client_ip=1.1.1.1",
            "peer=10.0.0.1:5000",
            "forwarded_for=\"6.6.6.6, 1.1.1.1, 34.1.1.1\"",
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
            let (_, mut log) = MakeAccessLog::default().make_handler(&grpc_request());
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
            let (_, mut log) = MakeAccessLog::default().make_handler(&grpc_request());
            log.on_response(&http::Response::new(()).into_parts().0);
            log.on_body_chunk(&bytes::Bytes::from_static(b"1"));
            drop(log);
        });

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("ended=\"dropped\""), "{}", lines[0]);
        assert!(!lines[0].contains("code="), "{}", lines[0]);
        // `socket-addr` logs the peer as the client.
        assert!(lines[0].contains("client_ip=10.0.0.1"), "{}", lines[0]);
    }

    #[test]
    fn plain_http_error_is_logged_with_its_status() {
        let lines = capture(|| {
            let (_, mut log) = MakeAccessLog::default().make_handler(&grpc_request());
            let (mut response, ()) = http::Response::new(()).into_parts();
            response.status = http::StatusCode::NOT_FOUND;
            log.on_response(&response);
            drop(log);
        });

        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("http_status=404"), "{}", lines[0]);
        assert!(lines[0].contains("ended=\"http_error\""), "{}", lines[0]);
    }

    #[test]
    fn non_grpc_request_is_not_logged() {
        let lines = capture(|| {
            let (parts, ()) = http::Request::builder()
                .uri("/health")
                .body(())
                .unwrap()
                .into_parts();
            let (_, mut log) = MakeAccessLog::default().make_handler(&parts);
            log.on_response(&http::Response::new(()).into_parts().0);
            log.on_end_of_stream(None);
        });

        assert!(lines.is_empty(), "{lines:?}");
    }
}
