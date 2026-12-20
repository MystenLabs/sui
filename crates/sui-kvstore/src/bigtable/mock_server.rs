// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Narrow mock BigTable server for tests that need deterministic write behavior.
//!
//! Supported surface:
//! - `MutateRows`: optional row-key expectations, per-entry injected failures,
//!   pause gates, and successful `SetCell` persistence with latest-timestamp
//!   semantics.
//! - `ReadRows`: explicit row-key lookups with an optional row limit. Supports
//!   the column filters this crate builds (`None`, `CellsPerColumnLimitFilter(1)`,
//!   `ColumnQualifierRegexFilter`, `TimestampRangeFilter`, and `Chain`s of those plus an optional
//!   `FamilyNameRegexFilter`). A `Chain` may also hold one `Condition` filter,
//!   placed before any column qualifier or timestamp range filter, whose
//!   predicate is the CAS helper shape (`Chain` of family regex, column
//!   qualifier regex, optional cells-per-column limit, and optional value
//!   range) with a `PassAllFilter(true)` true branch and no false branch. Rows
//!   failing a `Condition` predicate, and rows the column qualifier or
//!   timestamp range filter leaves with no cells, are dropped before
//!   `rows_limit` is applied, mirroring BigTable where the limit counts emitted
//!   rows. Records each call for
//!   assertions, can emit rows in reverse request order, can stream a response
//!   one row per message, pause before headers or after a row, and serve
//!   row-range scans in either direction (reversed scans are range-only).
//! - `CheckAndMutateRow`: `PassAllFilter(true)` and the CAS helper shape used
//!   by this crate (`Chain` of family regex, column qualifier regex, optional
//!   value range, and optional cells-per-column limit).
//! - `PingAndWarm`: succeeds unless `ping_should_fail` (answer with an error)
//!   or `ping_should_stall` (never answer) is set.
//! - Fault injection: per-connection stalls, where `ReadRows` and `PingAndWarm`
//!   calls from a stalled peer never get response headers; per-connection
//!   failures, where those calls fail at once with `Unavailable`; and one-shot
//!   `ReadRows` interruptions that stall or fail a response after a number of
//!   complete rows plus the first chunk of the next row.
//!
//! Anything outside that subset should return `UNIMPLEMENTED` so tests do not
//! accidentally rely on BigTable behavior this mock does not model.
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Result;
use bytes::Bytes;
use futures::TryStreamExt;
use prost::Message;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tokio_stream::Stream;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::transport::Server;

use crate::bigtable::proto::bigtable::v2::CheckAndMutateRowRequest;
use crate::bigtable::proto::bigtable::v2::CheckAndMutateRowResponse;
use crate::bigtable::proto::bigtable::v2::ExecuteQueryRequest;
use crate::bigtable::proto::bigtable::v2::ExecuteQueryResponse;
use crate::bigtable::proto::bigtable::v2::GenerateInitialChangeStreamPartitionsRequest;
use crate::bigtable::proto::bigtable::v2::GenerateInitialChangeStreamPartitionsResponse;
use crate::bigtable::proto::bigtable::v2::MutateRowRequest;
use crate::bigtable::proto::bigtable::v2::MutateRowResponse;
use crate::bigtable::proto::bigtable::v2::MutateRowsRequest;
use crate::bigtable::proto::bigtable::v2::MutateRowsResponse;
use crate::bigtable::proto::bigtable::v2::PingAndWarmRequest;
use crate::bigtable::proto::bigtable::v2::PingAndWarmResponse;
use crate::bigtable::proto::bigtable::v2::PrepareQueryRequest;
use crate::bigtable::proto::bigtable::v2::PrepareQueryResponse;
use crate::bigtable::proto::bigtable::v2::RateLimitInfo;
use crate::bigtable::proto::bigtable::v2::ReadChangeStreamRequest;
use crate::bigtable::proto::bigtable::v2::ReadChangeStreamResponse;
use crate::bigtable::proto::bigtable::v2::ReadModifyWriteRowRequest;
use crate::bigtable::proto::bigtable::v2::ReadModifyWriteRowResponse;
use crate::bigtable::proto::bigtable::v2::ReadRowsRequest;
use crate::bigtable::proto::bigtable::v2::ReadRowsResponse;
use crate::bigtable::proto::bigtable::v2::SampleRowKeysRequest;
use crate::bigtable::proto::bigtable::v2::SampleRowKeysResponse;
use crate::bigtable::proto::bigtable::v2::TimestampRange;
use crate::bigtable::proto::bigtable::v2::bigtable_server::Bigtable;
use crate::bigtable::proto::bigtable::v2::bigtable_server::BigtableServer;
use crate::bigtable::proto::bigtable::v2::mutate_rows_response::Entry;
use crate::bigtable::proto::bigtable::v2::mutation;
use crate::bigtable::proto::bigtable::v2::read_rows_response::CellChunk;
use crate::bigtable::proto::bigtable::v2::read_rows_response::cell_chunk::RowStatus;
use crate::bigtable::proto::bigtable::v2::row_filter;
use crate::bigtable::proto::bigtable::v2::row_filter::Filter;
use crate::bigtable::proto::bigtable::v2::value_range::EndValue;
use crate::bigtable::proto::bigtable::v2::value_range::StartValue;
use crate::bigtable::proto::bigtable::v2::{RowRange, row_range};
use crate::bigtable::proto::rpc::Status as RpcStatus;

/// Expected call: which row keys should arrive, and which entry indices should fail.
#[derive(Clone)]
pub struct ExpectedCall {
    /// Expected row keys in order. Panics if the actual call doesn't match.
    pub row_keys: Vec<&'static [u8]>,
    /// Map of entry index -> gRPC status code (non-zero = failure).
    pub failures: HashMap<usize, i32>,
}

/// A single recorded `ReadRows` call: the resolved table name (suffix after
/// `/tables/`), the row keys selected by the request, the column
/// qualifiers its filter restricts the read to (sorted; `None` when the
/// filter has no column qualifier restriction), and the shape of the request:
/// its row ranges, `rows_limit` and direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadRowsCall {
    pub table: String,
    pub row_keys: Vec<Bytes>,
    pub column_qualifiers: Option<Vec<Bytes>>,
    pub row_ranges: Vec<RowRange>,
    pub rows_limit: i64,
    pub reversed: bool,
    /// Whether the read asked for cell values to be emptied (`StripValueTransformer`).
    pub values_stripped: bool,
    /// The column qualifiers (sorted) whose values an `Interleave` branch emptied, leaving the
    /// other columns' values in place.
    pub values_stripped_in: Vec<Bytes>,
    /// The `[start, end)` cell timestamps, in microseconds, a `TimestampRangeFilter` kept; an end
    /// of 0 leaves the range unbounded above.
    pub timestamp_range_micros: Option<(i64, i64)>,
}

/// Order in which `ReadRows` emits matching rows relative to the request's
/// `row_keys`. `ReverseRequestOrder` lets tests prove callers reconstruct a
/// stable order rather than leaning on backend arrival order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReadRowsResponseOrder {
    #[default]
    RequestOrder,
    ReverseRequestOrder,
}

/// Fault for one `ReadRows` response: after `after_rows` complete rows and the
/// first chunk of the next row (if any), apply `fault`.
#[derive(Clone, Debug)]
pub struct ReadRowsInterruption {
    pub after_rows: usize,
    pub fault: ReadRowsFault,
}

#[derive(Clone, Debug)]
pub enum ReadRowsFault {
    /// Keep the response stream open without sending anything more.
    Stall,
    /// End the response stream with this status.
    Fail(Status),
    /// End with a successful gRPC status but no commit for the partial row.
    Incomplete,
}

struct Cell {
    value: Bytes,
    timestamp_micros: i64,
}

/// In-memory row: (family, column_qualifier) -> latest cell version.
type Row = HashMap<(String, Bytes), Cell>;

enum GateMatcher {
    Any,
    TimestampMicros(i64),
}

struct MutateRowsGateRegistration {
    matcher: GateMatcher,
    skip_matches: usize,
    gate: Arc<MutateRowsGateInner>,
}

impl MutateRowsGateRegistration {
    fn matches(&self, request: &MutateRowsRequest) -> bool {
        match self.matcher {
            GateMatcher::Any => true,
            GateMatcher::TimestampMicros(timestamp_micros) => request.entries.iter().any(|entry| {
                entry.mutations.iter().any(|mutation| {
                    matches!(
                        &mutation.mutation,
                        Some(mutation::Mutation::SetCell(cell))
                            if cell.timestamp_micros == timestamp_micros
                    )
                })
            }),
        }
    }
}

struct MutateRowsGateInner {
    arrived: AtomicBool,
    released: AtomicBool,
    arrived_notify: Notify,
    released_notify: Notify,
}

impl MutateRowsGateInner {
    fn new() -> Self {
        Self {
            arrived: AtomicBool::new(false),
            released: AtomicBool::new(false),
            arrived_notify: Notify::new(),
            released_notify: Notify::new(),
        }
    }

    fn mark_arrived(&self) {
        self.arrived.store(true, Ordering::SeqCst);
        self.arrived_notify.notify_waiters();
    }

    async fn wait_until_released(&self) {
        loop {
            let notified = self.released_notify.notified();
            if self.released.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
pub struct MutateRowsGate {
    inner: Arc<MutateRowsGateInner>,
}

impl MutateRowsGate {
    pub async fn wait_for_arrival(&self) {
        tokio::time::timeout(tokio::time::Duration::from_secs(5), async {
            loop {
                let notified = self.inner.arrived_notify.notified();
                if self.inner.arrived.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for MutateRows gate arrival");
    }

    pub fn release(&self) {
        self.inner.released.store(true, Ordering::SeqCst);
        self.inner.released_notify.notify_waiters();
    }
}

/// Controls one response after the mock has selected its cells. Each notification
/// has a single waiter, so arrival and cancellation are observable even if they
/// precede the corresponding wait.
pub struct ReadRowsGate {
    arrived: Arc<Notify>,
    release: oneshot::Sender<Result<(), Status>>,
    dropped: Arc<Notify>,
}

impl ReadRowsGate {
    pub async fn wait_for_arrival(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.arrived.notified())
            .await
            .expect("timed out waiting for ReadRows gate arrival");
    }

    pub async fn wait_for_drop(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.dropped.notified())
            .await
            .expect("the server still holds the paused ReadRows");
    }

    pub fn release(self) {
        self.release.send(Ok(())).expect("ReadRows was cancelled");
    }

    pub fn fail(self, status: Status) {
        self.release
            .send(Err(status))
            .expect("ReadRows was cancelled");
    }
}

struct ReadRowsPause {
    after_rows: Option<usize>,
    arrived: Arc<Notify>,
    release: oneshot::Receiver<Result<(), Status>>,
    dropped: Arc<Notify>,
}

impl ReadRowsPause {
    async fn wait(&mut self) -> Result<(), Status> {
        self.arrived.notify_one();
        (&mut self.release)
            .await
            .unwrap_or_else(|_| Err(Status::cancelled("ReadRows gate dropped")))
    }
}

impl Drop for ReadRowsPause {
    fn drop(&mut self) {
        self.dropped.notify_one();
    }
}

/// Shared state for the mock server.
#[derive(Default)]
struct MockState {
    expectations: Vec<ExpectedCall>,
    mutate_rows_gates: VecDeque<MutateRowsGateRegistration>,
    mutate_rows_rate_limit_info: Option<RateLimitInfo>,
    /// In-memory row storage keyed by (table_name_suffix, row_key).
    /// Table name suffix is the part after the /tables/ prefix.
    rows: HashMap<(String, Bytes), Row>,
    /// Every `ReadRows` call in arrival order, for test assertions.
    read_rows_calls: Vec<ReadRowsCall>,
    read_rows_requests: Vec<ReadRowsRequest>,
    read_rows_bytes: Arc<AtomicUsize>,
    read_rows_pauses: VecDeque<ReadRowsPause>,
    /// Order in which `ReadRows` emits matching rows.
    read_rows_response_order: ReadRowsResponseOrder,
    /// Delay before each row of a `ReadRows` response; when nonzero, rows
    /// are sent one message each, so tests can model backend latency.
    read_rows_latency: std::time::Duration,
    /// Remote addresses whose `ReadRows` and `PingAndWarm` calls never respond.
    stalled_peers: HashSet<SocketAddr>,
    /// Remote addresses whose `ReadRows` and `PingAndWarm` calls fail with `Unavailable`.
    failing_peers: HashSet<SocketAddr>,
    /// Remote address of every `PingAndWarm` call, in arrival order.
    ping_peers: Vec<SocketAddr>,
    /// Faults for upcoming `ReadRows` calls, one per call, in order.
    read_rows_interruptions: VecDeque<ReadRowsInterruption>,
}

/// Mock BigTable server with injectable failures and call recording.
#[derive(Clone)]
pub struct MockBigtableServer {
    state: Arc<Mutex<MockState>>,
    /// When true, PingAndWarm returns an error.
    pub ping_should_fail: Arc<AtomicBool>,
    /// When true, PingAndWarm never responds.
    pub ping_should_stall: Arc<AtomicBool>,
    /// Total number of requests received across all RPCs.
    pub request_count: Arc<AtomicUsize>,
    /// Total number of MutateRows requests received.
    pub mutate_rows_count: Arc<AtomicUsize>,
    /// Counter of CheckAndMutateRow calls to fail with `Status::unavailable`
    /// before serving normally. Decremented on each consumed failure.
    check_and_mutate_failures: Arc<AtomicUsize>,
}

impl MockBigtableServer {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(MockState::default())),
            ping_should_fail: Arc::new(AtomicBool::new(false)),
            ping_should_stall: Arc::new(AtomicBool::new(false)),
            request_count: Arc::new(AtomicUsize::new(0)),
            mutate_rows_count: Arc::new(AtomicUsize::new(0)),
            check_and_mutate_failures: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub async fn set_mutate_rows_rate_limit_info(&self, info: Option<RateLimitInfo>) {
        self.state.lock().await.mutate_rows_rate_limit_info = info;
    }

    /// Fail the next `n` CheckAndMutateRow calls with `Status::unavailable`.
    /// Subsequent calls (or any call after the budget is exhausted) succeed
    /// normally.
    pub fn fail_next_n_check_and_mutate(&self, n: usize) {
        self.check_and_mutate_failures.store(n, Ordering::Relaxed);
    }

    pub async fn pause_next_mutate_rows(&self) -> MutateRowsGate {
        self.pause_next_mutate_rows_matching(GateMatcher::Any).await
    }

    pub async fn pause_next_mutate_rows_with_timestamp(
        &self,
        timestamp_micros: i64,
    ) -> MutateRowsGate {
        self.pause_nth_mutate_rows_with_timestamp(0, timestamp_micros)
            .await
    }

    pub async fn pause_nth_mutate_rows_with_timestamp(
        &self,
        skip_matches: usize,
        timestamp_micros: i64,
    ) -> MutateRowsGate {
        self.pause_mutate_rows_matching(
            GateMatcher::TimestampMicros(timestamp_micros),
            skip_matches,
        )
        .await
    }

    async fn pause_next_mutate_rows_matching(&self, matcher: GateMatcher) -> MutateRowsGate {
        self.pause_mutate_rows_matching(matcher, 0).await
    }

    async fn pause_mutate_rows_matching(
        &self,
        matcher: GateMatcher,
        skip_matches: usize,
    ) -> MutateRowsGate {
        let gate = Arc::new(MutateRowsGateInner::new());
        self.state
            .lock()
            .await
            .mutate_rows_gates
            .push_back(MutateRowsGateRegistration {
                matcher,
                skip_matches,
                gate: gate.clone(),
            });
        MutateRowsGate { inner: gate }
    }

    /// Add an expectation for the next MutateRows call.
    /// The server will panic if the actual row keys don't match.
    pub async fn expect(&self, expected: ExpectedCall) {
        self.state.lock().await.expectations.push(expected);
    }

    /// Read a cell value from the in-memory store (for test assertions).
    pub async fn get_cell(
        &self,
        table: &str,
        row_key: &[u8],
        family: &str,
        column: &[u8],
    ) -> Option<Bytes> {
        let state = self.state.lock().await;
        let row = state
            .rows
            .get(&(table.to_string(), Bytes::copy_from_slice(row_key)))?;
        row.get(&(family.to_string(), Bytes::copy_from_slice(column)))
            .map(|cell| cell.value.clone())
    }

    /// Insert a row into the in-memory store directly, bypassing the mutation
    /// proto path. Cells are stored under the shared column family
    /// [`crate::tables::FAMILY`] with each provided column name as the qualifier.
    /// Later inserts for the same (table, row, column) overwrite the value.
    pub async fn insert_row(
        &self,
        table: &str,
        row_key: impl Into<Bytes>,
        cells: impl IntoIterator<Item = (&'static str, Bytes)>,
    ) {
        self.insert_row_at(table, row_key, cells, 0).await
    }

    /// [`Self::insert_row`], with every cell timestamped `timestamp_micros`.
    pub async fn insert_row_at(
        &self,
        table: &str,
        row_key: impl Into<Bytes>,
        cells: impl IntoIterator<Item = (&'static str, Bytes)>,
        timestamp_micros: i64,
    ) {
        let mut state = self.state.lock().await;
        let row = state
            .rows
            .entry((table.to_string(), row_key.into()))
            .or_default();
        for (column, value) in cells {
            row.insert(
                (
                    crate::tables::FAMILY.to_string(),
                    Bytes::from_static(column.as_bytes()),
                ),
                Cell {
                    value,
                    timestamp_micros,
                },
            );
        }
    }

    /// Snapshot of every recorded `ReadRows` call in arrival order.
    pub async fn read_rows_calls(&self) -> Vec<ReadRowsCall> {
        self.state.lock().await.read_rows_calls.clone()
    }

    /// Requests as received, before filtering, range expansion or truncation.
    pub async fn read_rows_requests(&self) -> Vec<ReadRowsRequest> {
        self.state.lock().await.read_rows_requests.clone()
    }

    /// Encoded protobuf bytes emitted by the response streams, excluding gRPC framing.
    pub async fn read_rows_bytes(&self) -> usize {
        self.state
            .lock()
            .await
            .read_rows_bytes
            .load(Ordering::Relaxed)
    }

    /// Clear the recorded `ReadRows` calls (e.g. to isolate a phase of a test).
    pub async fn clear_read_rows_calls(&self) {
        let mut state = self.state.lock().await;
        state.read_rows_calls.clear();
        state.read_rows_requests.clear();
        state.read_rows_bytes = Arc::default();
    }

    /// `None` pauses before response headers. `Some(n)` pauses after exactly
    /// `n` complete rows, including before the first message for `Some(0)`.
    pub async fn pause_next_read_rows(&self, after_rows: Option<usize>) -> ReadRowsGate {
        let (release, receiver) = oneshot::channel();
        let gate = ReadRowsGate {
            arrived: Arc::default(),
            release,
            dropped: Arc::default(),
        };
        self.state
            .lock()
            .await
            .read_rows_pauses
            .push_back(ReadRowsPause {
                after_rows,
                arrived: gate.arrived.clone(),
                release: receiver,
                dropped: gate.dropped.clone(),
            });
        gate
    }

    /// Control the order in which `ReadRows` emits matching rows relative to
    /// the request's `row_keys`.
    pub async fn set_read_rows_response_order(&self, order: ReadRowsResponseOrder) {
        self.state.lock().await.read_rows_response_order = order;
    }

    /// Stream every subsequent `ReadRows` response one row per message, each
    /// sent `latency` after the previous one, so tests can model a backend
    /// that returns rows over time. The delay is a tokio sleep, so it follows
    /// a paused test clock.
    pub async fn set_read_rows_latency(&self, latency: std::time::Duration) {
        self.state.lock().await.read_rows_latency = latency;
    }

    /// Never respond to `ReadRows` or `PingAndWarm` calls arriving from `peer`:
    /// the handler waits forever before sending response headers.
    pub async fn stall_peer(&self, peer: SocketAddr) {
        self.state.lock().await.stalled_peers.insert(peer);
    }

    /// Answer calls from `peer` again. Calls already stalled stay stalled.
    pub async fn unstall_peer(&self, peer: SocketAddr) {
        self.state.lock().await.stalled_peers.remove(&peer);
    }

    /// Fail `ReadRows` and `PingAndWarm` calls from `peer` at once with `Unavailable`.
    pub async fn fail_peer(&self, peer: SocketAddr) {
        self.state.lock().await.failing_peers.insert(peer);
    }

    /// Remote address of every `PingAndWarm` call so far, in arrival order.
    pub async fn ping_peers(&self) -> Vec<SocketAddr> {
        self.state.lock().await.ping_peers.clone()
    }

    /// Queue `interruption` for a later `ReadRows` call: each call the mock accepts takes the
    /// oldest queued interruption, if any. A call rejected first, by a stalled or failing peer or
    /// as an unsupported request, leaves the queue alone.
    pub async fn interrupt_next_read_rows(&self, interruption: ReadRowsInterruption) {
        self.state
            .lock()
            .await
            .read_rows_interruptions
            .push_back(interruption);
    }

    /// Apply the faults injected for the peer that sent `request`: never answer if it is
    /// stalled, fail with `Unavailable` if it is failing.
    async fn apply_peer_faults<T>(&self, request: &Request<T>) -> Result<(), Status> {
        let Some(peer) = request.remote_addr() else {
            return Ok(());
        };
        let (stalled, failing) = {
            let state = self.state.lock().await;
            (
                state.stalled_peers.contains(&peer),
                state.failing_peers.contains(&peer),
            )
        };
        if stalled {
            std::future::pending::<()>().await;
        }
        if failing {
            return Err(Status::unavailable("injected peer failure"));
        }
        Ok(())
    }

    /// Start the mock server on a random available port.
    /// Returns the socket address the server is listening on.
    pub async fn start(&self) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mock = self.clone();

        let handle = tokio::spawn(async move {
            // Responses streamed as several small messages (see
            // `set_read_rows_latency`) would otherwise stall on Nagle's
            // algorithm and delayed ACKs, arriving in bursts.
            let incoming = tokio_stream::StreamExt::map(
                tokio_stream::wrappers::TcpListenerStream::new(listener),
                |stream| {
                    let stream = stream?;
                    stream.set_nodelay(true)?;
                    Ok::<_, std::io::Error>(stream)
                },
            );
            Server::builder()
                .add_service(BigtableServer::new(mock))
                .serve_with_incoming(incoming)
                .await
                .ok();
        });

        // Small delay to ensure server is ready
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        Ok((addr, handle))
    }
}

impl Default for MockBigtableServer {
    fn default() -> Self {
        Self::new()
    }
}

/// The CAS helpers wrap literal column names as `^<literal>$`. Strip the anchors so
/// the mock can match the column qualifier against stored cell keys verbatim.
fn strip_regex_anchors(qualifier: &Bytes) -> &[u8] {
    let bytes = qualifier.as_ref();
    let stripped = bytes.strip_prefix(b"^").unwrap_or(bytes);
    stripped.strip_suffix(b"$").unwrap_or(stripped)
}

/// Extract the alternation of literal qualifiers from a column-qualifier regex
/// of the exact shape this crate builds: `^col$` or `^(a|b|c)$`. Returns the
/// literal qualifier bytes, or `None` if the pattern isn't in that shape.
fn extract_qualifier_alternation(pattern: &[u8]) -> Option<Vec<Vec<u8>>> {
    let inner = pattern.strip_prefix(b"^")?.strip_suffix(b"$")?;
    let inner = match inner.strip_prefix(b"(") {
        Some(rest) => rest.strip_suffix(b")")?,
        None => inner,
    };
    Some(inner.split(|&b| b == b'|').map(|s| s.to_vec()).collect())
}

/// The parsed form of a `ReadRows` row filter: an optional restriction on
/// emitted column qualifiers (`None` means every qualifier passes), an
/// optional row-selecting `Condition` predicate, whether emitted cell
/// values are emptied, the qualifiers whose values alone are emptied, and the
/// cell timestamps kept.
#[derive(Default)]
struct ReadFilter {
    allowed_qualifiers: Option<HashSet<Vec<u8>>>,
    condition: Option<RowPredicate>,
    strip_values: bool,
    stripped_qualifiers: HashSet<Vec<u8>>,
    timestamp_range: Option<TimestampRange>,
}

impl ReadFilter {
    /// Whether the read emits `cell` of the column `qualifier`.
    fn keeps(&self, qualifier: &[u8], cell: &Cell) -> bool {
        self.allowed_qualifiers
            .as_ref()
            .is_none_or(|allowed| allowed.contains(qualifier))
            && self.timestamp_range.as_ref().is_none_or(|range| {
                // A zero end leaves the range unbounded above, as in BigTable.
                cell.timestamp_micros >= range.start_timestamp_micros
                    && (range.end_timestamp_micros == 0
                        || cell.timestamp_micros < range.end_timestamp_micros)
            })
    }
}

/// Parse a `ReadRows` row filter. Only the filter shapes this crate builds are
/// supported: `None`, `CellsPerColumnLimitFilter(1)`,
/// `ColumnQualifierRegexFilter`, `StripValueTransformer(true)`,
/// `TimestampRangeFilter`, an `Interleave` of those (see [`parse_interleave`]),
/// and a `Chain`, possibly nested, of those plus an optional
/// `FamilyNameRegexFilter` matching [`crate::tables::FAMILY`] and at most one
/// `Condition` (see [`parse_read_condition`]).
///
/// The mock evaluates a `Condition` predicate against the full stored row.
/// BigTable feeds each `Chain` element the output of the previous one, so a
/// `Condition` after a column qualifier or timestamp range filter would only
/// see the surviving cells; that ordering is rejected rather than modeled.
/// The mock stores one cell per column, so a timestamp range keeps or drops
/// that cell.
fn parse_read_filter(filter: Option<Filter>) -> Result<ReadFilter, Status> {
    let mut parsed = ReadFilter::default();
    if let Some(filter) = filter {
        parse_chain_element(filter, &mut parsed)?;
    }
    Ok(parsed)
}

/// Parse `filter`, applied to the cells the filters before it in a `Chain` kept, into `parsed`. A
/// filter outside a `Chain` is a `Chain` of one, and a nested `Chain` is parsed element by
/// element.
fn parse_chain_element(filter: Filter, parsed: &mut ReadFilter) -> Result<(), Status> {
    fn qualifiers_from_regex(pattern: &Bytes) -> Result<HashSet<Vec<u8>>, Status> {
        extract_qualifier_alternation(pattern.as_ref())
            .map(|quals| quals.into_iter().collect())
            .ok_or_else(|| {
                Status::unimplemented(
                    "mock ReadRows only supports `^col$` / `^(a|b|c)$` column qualifier regexes",
                )
            })
    }
    match filter {
        Filter::CellsPerColumnLimitFilter(1) => {}
        Filter::StripValueTransformer(true) => parsed.strip_values = true,
        Filter::Interleave(interleave) => parse_interleave(interleave, parsed)?,
        Filter::Chain(chain) => {
            for element in chain.filters {
                if let Some(element) = element.filter {
                    parse_chain_element(element, parsed)?;
                }
            }
        }
        Filter::ColumnQualifierRegexFilter(pattern) => {
            // A Chain element filters the cells the elements before it kept.
            let qualifiers = qualifiers_from_regex(&pattern)?;
            parsed.allowed_qualifiers = Some(match parsed.allowed_qualifiers.take() {
                Some(allowed) => &allowed & &qualifiers,
                None => qualifiers,
            });
        }
        Filter::TimestampRangeFilter(range) => {
            if parsed.timestamp_range.is_some() {
                return Err(Status::unimplemented(
                    "mock ReadRows supports at most one TimestampRangeFilter",
                ));
            }
            parsed.timestamp_range = Some(range);
        }
        Filter::FamilyNameRegexFilter(family) => {
            let family = Bytes::from(family.into_bytes());
            if strip_regex_anchors(&family) != crate::tables::FAMILY.as_bytes() {
                return Err(Status::unimplemented(
                    "mock ReadRows only supports the `sui` column family",
                ));
            }
        }
        Filter::Condition(condition) => {
            if parsed.condition.is_some() {
                return Err(Status::unimplemented(
                    "mock ReadRows supports at most one Condition per Chain",
                ));
            }
            if parsed.allowed_qualifiers.is_some() || parsed.timestamp_range.is_some() {
                return Err(Status::unimplemented(
                    "mock ReadRows does not support a Condition after a column qualifier or \
                     timestamp range filter",
                ));
            }
            parsed.condition = Some(parse_read_condition(*condition)?);
        }
        _ => {
            return Err(Status::unimplemented(
                "mock ReadRows only supports column-qualifier / cells-per-column / strip-value / \
                 timestamp-range / interleave / chain filters",
            ));
        }
    }
    Ok(())
}

/// Parse an `Interleave` whose branches each select columns, optionally emptying their values,
/// into `parsed`: the row keeps the union of the branches' columns, and the values of those
/// selected by a stripping branch are emptied. The branches must select disjoint columns, so
/// no cell is emitted twice.
fn parse_interleave(
    interleave: row_filter::Interleave,
    parsed: &mut ReadFilter,
) -> Result<(), Status> {
    if parsed.allowed_qualifiers.is_some() {
        return Err(Status::unimplemented(
            "mock ReadRows does not support an Interleave after a column qualifier filter",
        ));
    }
    let mut allowed = HashSet::new();
    for branch in interleave.filters {
        let branch = parse_read_filter(branch.filter)?;
        let (Some(qualifiers), None, true, None) = (
            branch.allowed_qualifiers,
            branch.condition,
            branch.stripped_qualifiers.is_empty(),
            branch.timestamp_range,
        ) else {
            return Err(Status::unimplemented(
                "mock ReadRows Interleave branches must each select columns, with no Condition \
                 or timestamp range",
            ));
        };
        if !allowed.is_disjoint(&qualifiers) {
            return Err(Status::unimplemented(
                "mock ReadRows Interleave branches must select disjoint columns",
            ));
        }
        if branch.strip_values {
            parsed
                .stripped_qualifiers
                .extend(qualifiers.iter().cloned());
        }
        allowed.extend(qualifiers);
    }
    parsed.allowed_qualifiers = Some(allowed);
    Ok(())
}

/// Parse a `ReadRows` `Condition` filter whose predicate is the CAS helper
/// shape into a [`RowPredicate`]. The true branch must pass all cells and no
/// false branch is supported — anything else is unsupported.
fn parse_read_condition(condition: row_filter::Condition) -> Result<RowPredicate, Status> {
    let row_filter::Condition {
        predicate_filter,
        true_filter,
        false_filter,
    } = condition;
    if false_filter.is_some() {
        return Err(Status::unimplemented(
            "mock ReadRows Condition does not support a false_filter",
        ));
    }
    match true_filter.as_ref().and_then(|f| f.filter.as_ref()) {
        Some(Filter::PassAllFilter(true)) => {}
        _ => {
            return Err(Status::unimplemented(
                "mock ReadRows Condition only supports PassAllFilter(true) as the true_filter",
            ));
        }
    }
    match predicate_filter.map(|f| f.filter) {
        Some(Some(Filter::Chain(chain))) => parse_predicate_chain(chain),
        _ => Err(Status::unimplemented(
            "mock ReadRows Condition only supports a CAS-style Chain predicate",
        )),
    }
}

fn row_key_in_range(row_key: &Bytes, range: &RowRange) -> bool {
    (match &range.start_key {
        Some(row_range::StartKey::StartKeyClosed(start)) => row_key >= start,
        Some(row_range::StartKey::StartKeyOpen(start)) => row_key > start,
        None => true,
    }) && match &range.end_key {
        Some(row_range::EndKey::EndKeyClosed(end)) => end.is_empty() || row_key <= end,
        Some(row_range::EndKey::EndKeyOpen(end)) => end.is_empty() || row_key < end,
        None => true,
    }
}

/// Whether `range` starts past its end, which BigTable rejects with `INVALID_ARGUMENT`. An empty
/// end key leaves the range unbounded above, as in BigTable.
fn row_range_is_inverted(range: &RowRange) -> bool {
    let start = match &range.start_key {
        Some(row_range::StartKey::StartKeyClosed(start))
        | Some(row_range::StartKey::StartKeyOpen(start)) => start,
        None => return false,
    };
    match &range.end_key {
        Some(row_range::EndKey::EndKeyClosed(end)) | Some(row_range::EndKey::EndKeyOpen(end)) => {
            !end.is_empty() && start > end
        }
        None => false,
    }
}

/// Evaluate a ValueRangeFilter against a raw cell value. Unbounded sides are treated
/// as open-ended. Handles both closed and open range endpoints.
fn value_in_range(value: &Bytes, vr: &crate::bigtable::proto::bigtable::v2::ValueRange) -> bool {
    let lo_ok = match &vr.start_value {
        Some(StartValue::StartValueClosed(s)) => value.as_ref() >= s.as_ref(),
        Some(StartValue::StartValueOpen(s)) => value.as_ref() > s.as_ref(),
        None => true,
    };
    let hi_ok = match &vr.end_value {
        Some(EndValue::EndValueClosed(e)) => value.as_ref() <= e.as_ref(),
        Some(EndValue::EndValueOpen(e)) => value.as_ref() < e.as_ref(),
        None => true,
    };
    lo_ok && hi_ok
}

/// A parsed CAS-style predicate chain: optional family, required column
/// qualifier, optional value range. Both `CheckAndMutateRow` and `ReadRows`
/// `Condition` filters use this shape.
struct RowPredicate {
    family: Option<String>,
    column: Vec<u8>,
    value_range: Option<crate::bigtable::proto::bigtable::v2::ValueRange>,
}

/// Parse the CAS predicate chain into a [`RowPredicate`]. The CAS helpers in
/// this crate build a `Chain` with at least a FamilyNameRegex +
/// ColumnQualifierRegex, optionally followed by a ValueRangeFilter (ignoring a
/// no-op CellsPerColumnLimitFilter if present). Anything else is unsupported.
fn parse_predicate_chain(
    chain: crate::bigtable::proto::bigtable::v2::row_filter::Chain,
) -> Result<RowPredicate, Status> {
    let mut family: Option<String> = None;
    let mut column: Option<Bytes> = None;
    let mut value_range: Option<crate::bigtable::proto::bigtable::v2::ValueRange> = None;
    for f in chain.filters {
        match f.filter {
            Some(Filter::FamilyNameRegexFilter(s)) => family = Some(s),
            Some(Filter::ColumnQualifierRegexFilter(q)) => column = Some(q),
            Some(Filter::ValueRangeFilter(vr)) => value_range = Some(vr),
            Some(Filter::CellsPerColumnLimitFilter(1)) => {}
            Some(Filter::CellsPerColumnLimitFilter(_)) => {
                return Err(Status::unimplemented(
                    "mock CAS predicate only supports CellsPerColumnLimitFilter(1)",
                ));
            }
            _ => {
                return Err(Status::unimplemented(
                    "mock only supports Chain of Family/ColumnQualifier/ValueRange",
                ));
            }
        }
    }
    let Some(column) = column else {
        return Err(Status::unimplemented(
            "mock CAS predicate chain requires a ColumnQualifierRegex",
        ));
    };
    // The production helpers emit `^<literal>$`; strip anchors for exact match.
    Ok(RowPredicate {
        family,
        column: strip_regex_anchors(&column).to_vec(),
        value_range,
    })
}

/// Whether any cell in `row` satisfies the parsed predicate.
fn row_satisfies(row: &Row, predicate: &RowPredicate) -> bool {
    row.iter().any(|((fam, col), cell)| {
        predicate.family.as_deref().is_none_or(|f| fam == f)
            && col.as_ref() == predicate.column.as_slice()
            && predicate
                .value_range
                .as_ref()
                .is_none_or(|vr| value_in_range(&cell.value, vr))
    })
}

/// Stream type for streaming responses.
type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Stream type for other streaming methods (not implemented).
type UnimplementedStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

#[tonic::async_trait]
impl Bigtable for MockBigtableServer {
    type ReadRowsStream = BoxStream<ReadRowsResponse>;
    type SampleRowKeysStream = UnimplementedStream<SampleRowKeysResponse>;
    type MutateRowsStream = BoxStream<MutateRowsResponse>;
    type GenerateInitialChangeStreamPartitionsStream =
        UnimplementedStream<GenerateInitialChangeStreamPartitionsResponse>;
    type ReadChangeStreamStream = UnimplementedStream<ReadChangeStreamResponse>;
    type ExecuteQueryStream = UnimplementedStream<ExecuteQueryResponse>;

    async fn mutate_rows(
        &self,
        request: Request<MutateRowsRequest>,
    ) -> Result<Response<Self::MutateRowsStream>, Status> {
        self.request_count.fetch_add(1, Ordering::Relaxed);
        self.mutate_rows_count.fetch_add(1, Ordering::Relaxed);
        let req = request.into_inner();

        let gate = {
            let mut state = self.state.lock().await;
            let mut gate = None;
            let mut remove_idx = None;
            for (idx, registered) in state.mutate_rows_gates.iter_mut().enumerate() {
                if registered.matches(&req) {
                    if registered.skip_matches > 0 {
                        registered.skip_matches -= 1;
                    } else {
                        gate = Some(registered.gate.clone());
                        remove_idx = Some(idx);
                    }
                    break;
                }
            }
            if let Some(idx) = remove_idx {
                state.mutate_rows_gates.remove(idx);
            }
            gate
        };
        if let Some(gate) = gate {
            gate.mark_arrived();
            gate.wait_until_released().await;
        }

        let mut state = self.state.lock().await;

        let table = req
            .table_name
            .rsplit_once("/tables/")
            .map(|(_, t)| t.to_string())
            .unwrap_or_default();

        // If callers registered expectations, enforce them (used by tests that
        // inject failures). Otherwise, accept and persist every mutation — the
        // default permissive behavior that bitmap-handler tests rely on to
        // read back what was written.
        let expected = if state.expectations.is_empty() {
            None
        } else {
            let expected = state.expectations.remove(0);
            let actual_keys: Vec<&[u8]> = req.entries.iter().map(|e| e.row_key.as_ref()).collect();
            assert_eq!(
                actual_keys, expected.row_keys,
                "MutateRows row keys mismatch"
            );
            Some(expected)
        };

        let entries: Vec<Entry> = (0..req.entries.len())
            .map(|idx| {
                let code = expected
                    .as_ref()
                    .and_then(|e| e.failures.get(&idx).copied())
                    .unwrap_or(0);
                Entry {
                    index: idx as i64,
                    status: Some(RpcStatus {
                        code,
                        message: if code != 0 {
                            "Injected failure".to_string()
                        } else {
                            String::new()
                        },
                        details: vec![],
                    }),
                }
            })
            .collect();

        // Persist successful mutations to the in-memory store so tests can
        // read them back. Any entry whose injected status was non-zero (a
        // failure) is skipped.
        for (idx, entry) in req.entries.iter().enumerate() {
            let code = expected
                .as_ref()
                .and_then(|e| e.failures.get(&idx).copied())
                .unwrap_or(0);
            if code != 0 {
                continue;
            }
            let row = state
                .rows
                .entry((table.clone(), entry.row_key.clone()))
                .or_default();
            for m in &entry.mutations {
                if let Some(mutation::Mutation::SetCell(set_cell)) = &m.mutation {
                    let key = (
                        set_cell.family_name.clone(),
                        set_cell.column_qualifier.clone(),
                    );
                    let should_write = set_cell.timestamp_micros < 0
                        || row
                            .get(&key)
                            .is_none_or(|cell| cell.timestamp_micros <= set_cell.timestamp_micros);
                    if should_write {
                        row.insert(
                            key,
                            Cell {
                                value: set_cell.value.clone(),
                                timestamp_micros: set_cell.timestamp_micros,
                            },
                        );
                    }
                }
            }
        }

        let response = MutateRowsResponse {
            entries,
            rate_limit_info: state.mutate_rows_rate_limit_info,
        };

        // Return as a single-item stream
        let stream = tokio_stream::once(Ok(response));
        Ok(Response::new(Box::pin(stream)))
    }

    async fn read_rows(
        &self,
        request: Request<ReadRowsRequest>,
    ) -> Result<Response<Self::ReadRowsStream>, Status> {
        self.request_count.fetch_add(1, Ordering::Relaxed);
        self.apply_peer_faults(&request).await?;
        let req = request.into_inner();
        let mut state = self.state.lock().await;

        state.read_rows_requests.push(req.clone());
        let table = req
            .table_name
            .rsplit_once("/tables/")
            .map(|(_, t)| t.to_string())
            .unwrap_or_default();

        if req.rows_limit < 0 {
            return Err(Status::unimplemented(
                "mock ReadRows does not support negative rows_limit",
            ));
        }
        // Parse the row filter into an optional set of allowed qualifiers, an
        // optional row-selecting predicate, and whether to empty values. Only
        // the filter shapes this crate builds are supported (see
        // `BigTableClient::column_filter` / `keys_only_filter` /
        // `build_multi_get_request` / `range_scan_stream`).
        let read_filter = parse_read_filter(req.filter.and_then(|f| f.filter))?;
        let Some(row_set) = req.rows else {
            return Err(Status::unimplemented(
                "mock ReadRows requires row_keys or row_ranges",
            ));
        };
        if !row_set.row_keys.is_empty() && !row_set.row_ranges.is_empty() {
            return Err(Status::unimplemented(
                "mock ReadRows does not support mixing row_keys and row_ranges",
            ));
        }
        if req.reversed && !row_set.row_keys.is_empty() {
            return Err(Status::unimplemented(
                "mock ReadRows supports reversed scans only for row ranges",
            ));
        }
        if row_set.row_ranges.iter().any(row_range_is_inverted) {
            return Err(Status::invalid_argument(
                "row range start key must not be past its end key",
            ));
        }

        let ranges = row_set.row_ranges;
        let mut requested_keys = row_set.row_keys;
        if !ranges.is_empty() {
            requested_keys = state
                .rows
                .keys()
                .filter(|(t, key)| {
                    t == &table && ranges.iter().any(|range| row_key_in_range(key, range))
                })
                .map(|(_, row_key)| row_key.clone())
                .collect();
            requested_keys.sort_unstable();
            if req.reversed {
                requested_keys.reverse();
            }
        }

        // Rows are selected server-side before `rows_limit` is applied, mirroring BigTable where
        // the limit counts rows actually emitted after filtering: a row is dropped if it fails
        // the `Condition` predicate or if the column qualifier and timestamp range filters leave
        // it with no cells. Missing rows stay in the recorded request unless a `Condition` is
        // present.
        requested_keys.retain(|key| {
            let Some(row) = state.rows.get(&(table.clone(), key.clone())) else {
                return read_filter.condition.is_none();
            };
            read_filter
                .condition
                .as_ref()
                .is_none_or(|predicate| row_satisfies(row, predicate))
                && row
                    .iter()
                    .any(|((_, qualifier), cell)| read_filter.keeps(qualifier, cell))
        });
        if req.rows_limit != 0 {
            requested_keys.truncate(req.rows_limit as usize);
        }
        state.read_rows_calls.push(ReadRowsCall {
            table: table.clone(),
            row_keys: requested_keys.clone(),
            column_qualifiers: read_filter.allowed_qualifiers.as_ref().map(|allowed| {
                let mut qualifiers: Vec<Bytes> = allowed
                    .iter()
                    .map(|qualifier| Bytes::copy_from_slice(qualifier))
                    .collect();
                qualifiers.sort_unstable();
                qualifiers
            }),
            row_ranges: ranges.clone(),
            rows_limit: req.rows_limit,
            reversed: req.reversed,
            values_stripped: read_filter.strip_values,
            values_stripped_in: {
                let mut qualifiers: Vec<Bytes> = read_filter
                    .stripped_qualifiers
                    .iter()
                    .map(|qualifier| Bytes::copy_from_slice(qualifier))
                    .collect();
                qualifiers.sort_unstable();
                qualifiers
            },
            timestamp_range_micros: read_filter
                .timestamp_range
                .as_ref()
                .map(|range| (range.start_timestamp_micros, range.end_timestamp_micros)),
        });
        if ranges.is_empty()
            && state.read_rows_response_order == ReadRowsResponseOrder::ReverseRequestOrder
        {
            requested_keys.reverse();
        }

        let row_latency = state.read_rows_latency;
        let interruption = state.read_rows_interruptions.pop_front();
        let mut rows: Vec<Vec<CellChunk>> = Vec::new();
        for row_key in requested_keys {
            let Some(row) = state.rows.get(&(table.clone(), row_key.clone())) else {
                continue;
            };
            let mut row_chunks = Vec::new();
            for ((family, qualifier), cell) in row {
                if !read_filter.keeps(qualifier, cell) {
                    continue;
                }
                row_chunks.push(CellChunk {
                    row_key: row_key.clone(),
                    family_name: Some(family.clone()),
                    qualifier: Some(qualifier.to_vec()),
                    timestamp_micros: cell.timestamp_micros,
                    labels: vec![],
                    value: if read_filter.strip_values
                        || read_filter.stripped_qualifiers.contains(qualifier.as_ref())
                    {
                        Bytes::new()
                    } else {
                        cell.value.clone()
                    },
                    value_size: 0,
                    row_status: None,
                });
            }
            row_chunks.sort_unstable_by(|a, b| {
                a.family_name
                    .cmp(&b.family_name)
                    .then_with(|| a.qualifier.cmp(&b.qualifier))
            });
            // Emit CommitRow on this row's last emitted chunk. Skip rows that
            // produced no matching cells so we don't tag a prior row's chunk.
            let Some(last) = row_chunks.last_mut() else {
                continue;
            };
            last.row_status = Some(RowStatus::CommitRow(true));
            rows.push(row_chunks);
        }

        let mut pause = state.read_rows_pauses.pop_front();
        let bytes = state.read_rows_bytes.clone();
        drop(state);
        if let Some(gate) = &mut pause
            && gate.after_rows.is_none()
        {
            gate.wait().await?;
        }

        // An interruption cuts the response after its complete rows, sending
        // the first chunk of the next row uncommitted before the fault.
        let interruption = interruption.map(|ReadRowsInterruption { after_rows, fault }| {
            let partial_row = rows.get(after_rows).map(|chunks| CellChunk {
                row_status: None,
                ..chunks[0].clone()
            });
            rows.truncate(after_rows);
            (partial_row, fault)
        });
        // Row gates and latency require a message boundary between rows.
        let messages: Vec<Vec<CellChunk>> = if row_latency.is_zero()
            && pause.as_ref().is_none_or(|gate| gate.after_rows.is_none())
        {
            vec![rows.into_iter().flatten().collect()]
        } else {
            rows
        };

        let stream = async_stream::stream! {
            let mut messages = messages.into_iter();
            let mut sent = 0;
            loop {
                if let Some(gate) = &mut pause
                    && gate.after_rows == Some(sent)
                    && let Err(status) = gate.wait().await
                {
                    yield Err(status);
                    return;
                }
                let Some(chunks) = messages.next() else {
                    break;
                };
                sent += 1;
                if !row_latency.is_zero() {
                    tokio::time::sleep(row_latency).await;
                }
                yield Ok(ReadRowsResponse {
                    chunks,
                    last_scanned_row_key: Bytes::new(),
                    request_stats: None,
                });
            }
            if let Some((partial_row, fault)) = interruption {
                if let Some(chunk) = partial_row {
                    yield Ok(ReadRowsResponse {
                        chunks: vec![chunk],
                        last_scanned_row_key: Bytes::new(),
                        request_stats: None,
                    });
                }
                match fault {
                    ReadRowsFault::Stall => std::future::pending::<()>().await,
                    ReadRowsFault::Fail(status) => yield Err(status),
                    ReadRowsFault::Incomplete => (),
                }
            }
        }
        .inspect_ok(move |message| {
            bytes.fetch_add(message.encoded_len(), Ordering::Relaxed);
        });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn sample_row_keys(
        &self,
        _request: Request<SampleRowKeysRequest>,
    ) -> Result<Response<Self::SampleRowKeysStream>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }

    async fn mutate_row(
        &self,
        _request: Request<MutateRowRequest>,
    ) -> Result<Response<MutateRowResponse>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }

    async fn check_and_mutate_row(
        &self,
        request: Request<CheckAndMutateRowRequest>,
    ) -> Result<Response<CheckAndMutateRowResponse>, Status> {
        self.request_count.fetch_add(1, Ordering::Relaxed);
        if self
            .check_and_mutate_failures
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                if v > 0 { Some(v - 1) } else { None }
            })
            .is_ok()
        {
            return Err(Status::unavailable("injected check_and_mutate_row failure"));
        }
        let req = request.into_inner();
        let mut state = self.state.lock().await;

        let table = req
            .table_name
            .rsplit_once("/tables/")
            .map(|(_, t)| t.to_string())
            .unwrap_or_default();

        let row_key = (table.clone(), req.row_key);
        let row = state.rows.get(&row_key);

        let matched = match req.predicate_filter.and_then(|f| f.filter) {
            Some(Filter::PassAllFilter(true)) => {
                // Matches if the row exists and has any cells.
                row.is_some_and(|r| !r.is_empty())
            }
            Some(Filter::Chain(chain)) => {
                // The CAS helpers in this crate always build a Chain with at least a
                // FamilyNameRegex + ColumnQualifierRegex, optionally followed by a
                // ValueRangeFilter. Check whether any cell in the row satisfies all
                // of the parsed components. Anything else is unsupported.
                let predicate = parse_predicate_chain(chain)?;
                match row {
                    None => false,
                    Some(row) => row_satisfies(row, &predicate),
                }
            }
            None => false,
            _ => {
                return Err(Status::unimplemented(
                    "mock only supports PassAllFilter and Chain predicates",
                ));
            }
        };

        let mutations = if matched {
            req.true_mutations
        } else {
            req.false_mutations
        };

        for m in mutations {
            if let Some(mutation::Mutation::SetCell(set_cell)) = m.mutation {
                let row = state.rows.entry(row_key.clone()).or_default();
                row.insert(
                    (set_cell.family_name, set_cell.column_qualifier),
                    Cell {
                        value: set_cell.value,
                        timestamp_micros: set_cell.timestamp_micros,
                    },
                );
            }
        }

        Ok(Response::new(CheckAndMutateRowResponse {
            predicate_matched: matched,
        }))
    }

    async fn ping_and_warm(
        &self,
        request: Request<PingAndWarmRequest>,
    ) -> Result<Response<PingAndWarmResponse>, Status> {
        self.request_count.fetch_add(1, Ordering::Relaxed);
        if let Some(peer) = request.remote_addr() {
            self.state.lock().await.ping_peers.push(peer);
        }
        self.apply_peer_faults(&request).await?;
        if self.ping_should_stall.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }
        if self.ping_should_fail.load(Ordering::Relaxed) {
            return Err(Status::unavailable("injected ping failure"));
        }
        Ok(Response::new(PingAndWarmResponse {}))
    }

    async fn read_modify_write_row(
        &self,
        _request: Request<ReadModifyWriteRowRequest>,
    ) -> Result<Response<ReadModifyWriteRowResponse>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }

    async fn generate_initial_change_stream_partitions(
        &self,
        _request: Request<GenerateInitialChangeStreamPartitionsRequest>,
    ) -> Result<Response<Self::GenerateInitialChangeStreamPartitionsStream>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }

    async fn read_change_stream(
        &self,
        _request: Request<ReadChangeStreamRequest>,
    ) -> Result<Response<Self::ReadChangeStreamStream>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }

    async fn prepare_query(
        &self,
        _request: Request<PrepareQueryRequest>,
    ) -> Result<Response<PrepareQueryResponse>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }

    async fn execute_query(
        &self,
        _request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<Self::ExecuteQueryStream>, Status> {
        Err(Status::unimplemented("not implemented for mock"))
    }
}
