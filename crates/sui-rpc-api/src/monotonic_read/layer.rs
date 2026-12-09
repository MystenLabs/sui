// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The wait layer: admits or refuses each opted-in request before its handler runs, and stamps
//! each answer once the handler returns.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use http::HeaderMap;
use prometheus::Histogram;
use prometheus::HistogramVec;
use prometheus::IntCounterVec;
use prometheus::IntGauge;
use prometheus::Registry;
use prometheus::register_histogram_vec_with_registry;
use prometheus::register_histogram_with_registry;
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_gauge_with_registry;
use tower::Layer;
use tower::Service;

use super::AdmittedFloor;
use super::GroupHeight;
use super::GroupHeights;
use super::ListingHeight;
use super::MethodEntry;
use super::MethodGroup;
use super::MonotonicReadWait;
use super::floor_not_reached;
use super::method_entry;
use super::min_checkpoint_from_headers;
use crate::ErrorReason;
use crate::RpcError;
use crate::proto::google::rpc::ErrorInfo;
use crate::reader::NotReadyCause;
use crate::reader::NotServedHereCause;
use crate::reader::indexes_disabled;
use crate::reader::not_ready;
use crate::reader::not_served_here;
use crate::response::insert_checkpoint_headers;

/// What the wait layer reads from the node's stores.
pub(crate) trait MonotonicReadStore: Send + Sync {
    /// The execution watermark (see
    /// [`sui_types::storage::RpcStateReader::get_execution_watermark`]), `None` when no
    /// checkpoint bounds this node's live state.
    fn execution_watermark(&self) -> Result<Option<u64>, String>;

    /// The epoch, timestamp and end-of-epoch flag of `checkpoint`, if this node holds its
    /// summary.
    fn checkpoint_summary(&self, checkpoint: u64) -> Option<StampSummary>;

    /// `group`'s height computed from the stores now, as the heights task would publish it.
    /// `None` for a group the stores do not give (Streams), or if the read fails.
    fn group_height_now(&self, group: MethodGroup) -> Option<GroupHeight>;
}

/// What the stamp headers need from a checkpoint's summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StampSummary {
    pub epoch: u64,
    pub timestamp_ms: u64,
    /// Whether the checkpoint is the last of its epoch.
    pub ends_epoch: bool,
}

/// Holds each opted-in request until the height of its method's group reaches the request's
/// floor, and refuses it when the group is not ready, the height is more than `max_lag` below
/// the floor (not counting the checkpoints the node has started executing), or the height does
/// not reach the floor within the wait. A request without the header is neither held nor
/// refused, and methods outside the table, `ExecuteTransaction` included, pass straight through.
/// On a server without the rpc indexes (`has_rpc_indexes` false), opted-in requests for methods
/// that need them are refused with `NOT_SERVED_HERE` (`no_rpc_indexes`). An opted-in request it
/// admits reaches the handler with its floor and the History height in `AdmittedFloor`.
/// The response to a request it held carries how long in [`MonotonicReadWait`].
///
/// Once the handler returns, each unary answer (`OK`, `NOT_FOUND`, and `RESOURCE_EXHAUSTED` from
/// `NameService`) to a request for a method in the table, with or without the header, is stamped
/// in `x-sui-checkpoint-height` with the execution watermark read then, and with that
/// checkpoint's epoch and timestamps. Every checkpoint the node executes raises the watermark
/// before any of its transactions runs, and the rpc indexes trail execution, so live state and
/// the indexes hold nothing above the watermark read after the handler. State sync stores ledger
/// data above it, but ledger point reads answer `NOT_FOUND` for checkpoints and transactions
/// above the executed checkpoint, which is never above the watermark. A listing stream
/// (`MethodEntry::stream`) reads its items after its response headers are sent, so it is stamped
/// with the checkpoint its handler capped it at (`ListingHeight`), or with the request's floor if
/// that is higher. A listing whose stream fails after its headers are sent, in its first chunk
/// or later, keeps its stamp and carries its error in the trailers. Subscriptions, refusals and
/// handler errors carry no height.
///
/// On a node that runs consensus, no checkpoint bounds its state, because the node executes
/// transactions before any checkpoint certifies them. An opted-in unary request there is refused
/// before the wait with `UNIMPLEMENTED` / `NOT_SERVED_HERE` (`uncertified_live_state`), and an
/// answer is replaced with that refusal if the node's role changed while the handler ran, unless
/// the request asks for `x-sui-finality-level: executed`, which accepts uncertified data and gets
/// the answer without a stamp. A unary answer to a request without the header carries no stamp
/// there. `SimulateTransaction` is outside finality levels and is answered without a stamp at any
/// level. A listing stream is stamped there as on any fullnode.
///
/// At an epoch's last checkpoint, an answer of a method that can call the next epoch the current
/// one, or judge a request against it (`MethodEntry::reports_current_epoch`), is stamped with the
/// next epoch's first checkpoint and the next epoch, with the timestamps of the last checkpoint,
/// the newest one that has them. Every other answer keeps the last checkpoint.
///
/// The wait does not look at the request's deadline: `GrpcTimeout` and the client enforce it, so a
/// client deadline that ends during the wait ends the request with `DEADLINE_EXCEEDED`.
/// `RpcConfig::validate` keeps the server's own timeout longer than the wait.
#[derive(Clone)]
pub struct MonotonicReadLayer {
    admission: Arc<Admission>,
}

struct Admission {
    heights: GroupHeights,
    store: Arc<dyn MonotonicReadStore>,
    has_rpc_indexes: bool,
    wait_timeout: Duration,
    max_lag: u64,
    metrics: Option<Arc<MonotonicReadMetrics>>,
}

impl MonotonicReadLayer {
    pub(crate) fn new(
        heights: GroupHeights,
        store: Arc<dyn MonotonicReadStore>,
        has_rpc_indexes: bool,
        wait_timeout: Duration,
        max_lag: u64,
        metrics: Option<Arc<MonotonicReadMetrics>>,
    ) -> Self {
        Self {
            admission: Arc::new(Admission {
                heights,
                store,
                has_rpc_indexes,
                wait_timeout,
                max_lag,
                metrics,
            }),
        }
    }
}

impl<S> Layer<S> for MonotonicReadLayer {
    type Service = MonotonicRead<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MonotonicRead {
            inner,
            admission: self.admission.clone(),
        }
    }
}

/// See [`MonotonicReadLayer`].
#[derive(Clone)]
pub struct MonotonicRead<S> {
    inner: S,
    admission: Arc<Admission>,
}

impl<S, ReqBody, ResBody> Service<http::Request<ReqBody>> for MonotonicRead<S>
where
    S: Service<http::Request<ReqBody>, Response = http::Response<ResBody>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    ReqBody: Send + 'static,
    ResBody: Default,
{
    type Response = http::Response<ResBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: http::Request<ReqBody>) -> Self::Future {
        // Only the service `poll_ready` readied may be called, so move that one into the future
        // and leave a fresh clone behind to be readied for the next request. See
        // https://docs.rs/tower/latest/tower/trait.Service.html#be-careful-when-cloning-inner-services
        let not_ready_inner = self.inner.clone();
        let mut ready_inner = std::mem::replace(&mut self.inner, not_ready_inner);
        let admission = self.admission.clone();

        Box::pin(async move {
            let path = request.uri().path();
            let Some(entry) = method_entry(path) else {
                return ready_inner.call(request).await;
            };
            let name_service = path.starts_with(NAME_SERVICE_PREFIX);
            let mut waited = None;
            let admitted = match admission.admit(entry, request.headers(), &mut waited).await {
                Ok(admitted) => admitted,
                Err(error) => {
                    let mut response = tonic::Status::from(error).into_http();
                    if let Some(waited) = waited {
                        response.extensions_mut().insert(MonotonicReadWait(waited));
                    }
                    return Ok(response);
                }
            };
            // Only an opted-in request is refused when no checkpoint bounds the node's state; a
            // request without the header gets its answer without a stamp.
            let floor = admitted.as_ref().map(|admitted| admitted.floor);
            let needs_certified_state =
                floor.is_some() && needs_certified_state(entry, request.headers());
            if let Some(admitted) = admitted {
                request.extensions_mut().insert(admitted);
            }
            let mut response = ready_inner.call(request).await?;
            let answered = is_answer(response.status(), response.headers(), name_service);
            let refused = if entry.stream {
                if answered && let Some(&ListingHeight(height)) = response.extensions().get() {
                    let height = floor.map_or(height, |floor| height.max(floor));
                    admission.stamp_listing(height, response.headers_mut());
                }
                false
            } else if answered && entry.group != MethodGroup::Streams {
                // The watermark is read after the handler, so it bounds what it read.
                match admission.store.execution_watermark() {
                    Ok(Some(watermark)) => {
                        admission.stamp(entry, watermark, response.headers_mut());
                        false
                    }
                    Ok(None) => needs_certified_state,
                    Err(e) => {
                        tracing::warn!(
                            "failed to read the execution watermark to stamp an answer: {e}"
                        );
                        false
                    }
                }
            } else {
                false
            };
            if floor.is_some() {
                if refused {
                    response =
                        tonic::Status::from(admission.refuse_uncertified_live_state(entry.group))
                            .into_http();
                } else if !answered
                    && let Some((outcome, cause)) = handler_refusal(response.headers())
                {
                    admission.count(entry.group, outcome, &cause);
                } else {
                    let outcome = match waited {
                        Some(_) => "served_after_wait",
                        None => "served_without_wait",
                    };
                    admission.count(entry.group, outcome, "");
                }
            }
            if let Some(waited) = waited {
                response.extensions_mut().insert(MonotonicReadWait(waited));
            }
            Ok(response)
        })
    }
}

/// The path prefix of `NameService` methods, whose `RESOURCE_EXHAUSTED` (an expired name) is an
/// answer.
const NAME_SERVICE_PREFIX: &str = "/sui.rpc.v2.NameService/";

/// Whether an answer to an opted-in request for the method with `entry` and `headers` needs a
/// checkpoint that bounds the node's state: every unary answer but a simulation's, or one to a
/// request that accepts executed data. A listing stream is bounded by its indexes, and a
/// subscription carries no stamp.
fn needs_certified_state(entry: MethodEntry, headers: &HeaderMap) -> bool {
    !entry.stream
        && entry.group != MethodGroup::Streams
        && entry.group != MethodGroup::Simulation
        && !crate::finality::asks_for_executed(headers)
}

/// Whether the response with HTTP `status` and `headers` is an answer, which is stamped, rather
/// than a refusal. Only a gRPC response, with HTTP status `200`, can be an answer: the router's
/// `404` and `405` and tonic's `415` are not. A gRPC response without `grpc-status` in its headers
/// is `OK` so far: its status follows its messages, in the trailers, and a stream's error there
/// does not change its stamp.
fn is_answer(status: http::StatusCode, headers: &HeaderMap, name_service: bool) -> bool {
    if status != http::StatusCode::OK {
        return false;
    }
    let Some(status) = headers.get("grpc-status") else {
        return true;
    };
    let code = status
        .to_str()
        .ok()
        .and_then(|code| code.parse::<i32>().ok())
        .map(tonic::Code::from_i32);
    match code {
        Some(tonic::Code::Ok | tonic::Code::NotFound) => true,
        Some(tonic::Code::ResourceExhausted) => name_service,
        _ => false,
    }
}

/// The outcome and cause under which the handler response with `headers` is counted, if it is a
/// refusal of an opted-in request the layer admitted: [`floor_not_reached`], [`not_ready`] or
/// [`not_served_here`], which handlers return when an answer depends on data that trails the
/// height the layer admitted the request at, or that this node lacks. Only `UNAVAILABLE` and
/// `UNIMPLEMENTED` responses have their details decoded. A details header that does not decode
/// leaves the response counted as served.
fn handler_refusal(headers: &HeaderMap) -> Option<(&'static str, String)> {
    use base64::Engine as _;
    use prost::Message as _;

    // gRPC servers may send the details with or without base64 padding.
    const DETAILS_BASE64: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );

    let code = tonic::Code::from_bytes(headers.get("grpc-status")?.as_bytes());
    if !matches!(code, tonic::Code::Unavailable | tonic::Code::Unimplemented) {
        return None;
    }
    let details = DETAILS_BASE64
        .decode(headers.get("grpc-status-details-bin")?.as_bytes())
        .ok()?;
    let status = crate::proto::google::rpc::Status::decode(details.as_slice()).ok()?;
    let info = status
        .details
        .iter()
        .find_map(|detail| detail.to_msg::<ErrorInfo>().ok())?;
    if info.domain != ErrorReason::DOMAIN {
        return None;
    }
    let cause = || info.metadata.get("cause").cloned().unwrap_or_default();
    match ErrorReason::from_str_name(&info.reason)? {
        ErrorReason::AboveLatestAvailable
            if info.metadata.get("bound").map(String::as_str) == Some("min_checkpoint") =>
        {
            Some(("handler_floor_not_reached", String::new()))
        }
        ErrorReason::NotReady => Some(("handler_not_ready", cause())),
        ErrorReason::NotServedHere => Some(("handler_not_served_here", cause())),
        _ => None,
    }
}

impl Admission {
    /// Admits the request for the method with `entry` and `headers`, or refuses it. Returns what
    /// it admitted the request at, `None` for a request without the header. Sets `waited` to how
    /// long it held the request, if it did. A refusal is counted here; an admitted request is
    /// counted once the handler returns, by its response.
    async fn admit(
        &self,
        entry: MethodEntry,
        headers: &HeaderMap,
        waited: &mut Option<Duration>,
    ) -> Result<Option<AdmittedFloor>, RpcError> {
        let group = entry.group;
        let floor = match min_checkpoint_from_headers(headers) {
            Ok(None) => return Ok(None),
            Ok(Some(floor)) => floor,
            Err(error) => {
                self.count(group, "invalid_header", "");
                return Err(error);
            }
        };

        if entry.needs_rpc_indexes && !self.has_rpc_indexes {
            self.count(
                group,
                "not_served_here",
                NotServedHereCause::NoRpcIndexes.as_str(),
            );
            return Err(indexes_disabled());
        }
        // A node where no checkpoint bounds its state, a consensus observer, refuses the request
        // before the wait and the handler, since it cannot stamp the answer. The layer checks again
        // after the handler, because reconfiguration can change the node's role in between.
        if needs_certified_state(entry, headers)
            && matches!(self.store.execution_watermark(), Ok(None))
        {
            return Err(self.refuse_uncertified_live_state(group));
        }

        let mut height = self.heights.get(group).clone();
        let current = match *height.borrow_and_update() {
            GroupHeight::Ready(current) => current,
            GroupHeight::NotReady(cause) => return Err(self.refuse_not_ready(group, cause)),
        };
        if current >= floor {
            return Ok(Some(self.admitted(floor)));
        }
        // A maximum lag of 0 never waits, so it gets no allowance for checkpoints in execution.
        let max_lag = match self.max_lag {
            0 => 0,
            max_lag => max_lag.saturating_add(self.checkpoints_in_execution()),
        };
        if floor - current > max_lag && !self.stores_within_lag(group, floor, current, max_lag) {
            return Err(self.refuse_floor(group, "behind_max_lag", floor, current));
        }

        // The wait ends when the group reaches the floor, stops being ready, or times out; the
        // height read after it decides the outcome either way.
        let start = tokio::time::Instant::now();
        let _ = tokio::time::timeout(
            self.wait_timeout,
            height.wait_for(|height| !matches!(height, GroupHeight::Ready(h) if *h < floor)),
        )
        .await;
        *waited = Some(start.elapsed());

        let after = *height.borrow();
        match after {
            GroupHeight::Ready(height) if height >= floor => Ok(Some(self.admitted(floor))),
            GroupHeight::Ready(height) => Err(self.refuse_floor(group, "timed_out", floor, height)),
            GroupHeight::NotReady(cause) => Err(self.refuse_not_ready(group, cause)),
        }
    }

    /// How many checkpoints the node has started executing and not finished: the execution
    /// watermark W minus the executed checkpoint A, the NonLedger group's height. A group's
    /// height trails W by these checkpoints and the indexing behind them, and the node reaches a
    /// floor among them once they finish, so they do not count toward the maximum lag. A client
    /// that raises its floor from a stamp, which can be W, waits for them instead of being
    /// refused. 0 when no checkpoint bounds the node's state or A is not published yet.
    fn checkpoints_in_execution(&self) -> u64 {
        let GroupHeight::Ready(executed) = *self.heights.get(MethodGroup::NonLedger).borrow()
        else {
            return 0;
        };
        match self.store.execution_watermark() {
            Ok(Some(watermark)) => watermark.saturating_sub(executed),
            _ => 0,
        }
    }

    /// Whether `group`'s height read from the stores now is within `max_lag` of `floor`,
    /// though its published height `published` is not. The heights task publishes each height
    /// after it reads the stores, so a published height can trail them for a moment; a request
    /// that only this delay puts out of reach waits for the next publish instead of being
    /// refused. A gap of more than twice `max_lag` is the replica being behind, and is not worth
    /// the reads.
    fn stores_within_lag(
        &self,
        group: MethodGroup,
        floor: u64,
        published: u64,
        max_lag: u64,
    ) -> bool {
        if floor - published > max_lag.saturating_mul(2) {
            return false;
        }
        let Some(GroupHeight::Ready(now)) = self.store.group_height_now(group) else {
            return false;
        };
        let within = floor.saturating_sub(now) <= max_lag;
        if within && let Some(metrics) = &self.metrics {
            metrics
                .stale_published_heights
                .with_label_values(&[group.as_str()])
                .inc();
        }
        within
    }

    /// A request admitted at `floor`, with the History height now.
    fn admitted(&self, floor: u64) -> AdmittedFloor {
        AdmittedFloor {
            floor,
            history: *self.heights.get(MethodGroup::History).borrow(),
        }
    }

    /// Stamps an answer to a request for the method with `entry` with `watermark`, the execution
    /// watermark read after the answer, and its epoch and timestamps.
    ///
    /// When the watermark is the last checkpoint X of epoch E, the change-epoch transaction in X
    /// may already have put live state in epoch E + 1. Data at X can describe epoch E + 1, so
    /// most answers keep X. An answer of a method that can call epoch E + 1 or its protocol
    /// config the current one, or judge a request against it
    /// (`MethodEntry::reports_current_epoch`), is stamped X + 1: a client that raises its floor
    /// from it waits for the node to start epoch E + 1. The node may not hold X + 1's summary
    /// yet, so the headers carry epoch E + 1 and X's timestamp.
    fn stamp(&self, entry: MethodEntry, watermark: u64, headers: &mut HeaderMap) {
        let group = entry.group;
        let (checkpoint, epoch_and_timestamp_ms) = match self.store.checkpoint_summary(watermark) {
            Some(summary) if summary.ends_epoch && entry.reports_current_epoch => (
                watermark + 1,
                Some((summary.epoch + 1, summary.timestamp_ms)),
            ),
            summary => (
                watermark,
                summary.map(|summary| (summary.epoch, summary.timestamp_ms)),
            ),
        };
        if let Some(metrics) = &self.metrics
            && let GroupHeight::Ready(history) = *self.heights.get(MethodGroup::History).borrow()
        {
            metrics
                .execution_watermark_lead_checkpoints
                .with_label_values(&[group.as_str()])
                .observe(checkpoint.saturating_sub(history) as f64);
        }
        insert_checkpoint_headers(headers, checkpoint, epoch_and_timestamp_ms);
    }

    /// Stamps the answer to a listing stream with `height` and its epoch and timestamps. The
    /// listing reads nothing above the checkpoint its handler capped it at, and `height` is that
    /// checkpoint or the request's floor, whichever is higher; the node has reached both.
    fn stamp_listing(&self, height: u64, headers: &mut HeaderMap) {
        let summary = self.store.checkpoint_summary(height);
        insert_checkpoint_headers(
            headers,
            height,
            summary.map(|summary| (summary.epoch, summary.timestamp_ms)),
        );
    }

    fn refuse_uncertified_live_state(&self, group: MethodGroup) -> RpcError {
        let cause = NotServedHereCause::UncertifiedLiveState;
        self.count(group, "not_served_here", cause.as_str());
        not_served_here(
            cause,
            format!(
                "this node runs consensus, so its live state includes data the network has not \
                 certified yet; send `{}: executed`, or use a node whose live state is certified",
                crate::finality::X_SUI_FINALITY_LEVEL,
            ),
        )
    }

    fn refuse_not_ready(&self, group: MethodGroup, cause: NotReadyCause) -> RpcError {
        self.count(group, "not_ready", cause.as_str());
        not_ready(
            cause,
            format!(
                "this replica cannot serve {} requests that carry {} yet ({}); retry, \
                 preferably on another replica",
                group.as_str(),
                super::X_SUI_MIN_CHECKPOINT,
                cause.as_str(),
            ),
        )
    }

    fn refuse_floor(&self, group: MethodGroup, outcome: &str, floor: u64, height: u64) -> RpcError {
        self.count(group, outcome, "");
        if let Some(metrics) = &self.metrics {
            metrics
                .refusal_gap_checkpoints
                .with_label_values(&[group.as_str()])
                .observe((floor - height).min(MAX_RECORDED_REFUSAL_GAP) as f64);
        }
        floor_not_reached(floor, Some(height))
    }

    fn count(&self, group: MethodGroup, outcome: &str, cause: &str) {
        if let Some(metrics) = &self.metrics {
            metrics
                .outcomes
                .with_label_values(&[group.as_str(), outcome, cause])
                .inc();
        }
    }
}

/// How many buckets the refusal-gap histogram has: powers of two from 1 to 2^15.
const REFUSAL_GAP_BUCKETS: usize = 16;

/// The largest gap the refusal-gap histogram records. The client chooses the floor, so a gap can
/// be as large as `u64::MAX`, and one such observation would dwarf the histogram's sum for the
/// life of the process. A larger gap is recorded as this value, which lands in the `+Inf` bucket
/// as the real gap would.
const MAX_RECORDED_REFUSAL_GAP: u64 = 1 << REFUSAL_GAP_BUCKETS;

/// Metrics of the wait layer and the heights it waits on, labeled by method group. How long
/// requests waited, per route, is in [`crate::RpcMetrics`].
pub struct MonotonicReadMetrics {
    outcomes: IntCounterVec,
    refusal_gap_checkpoints: HistogramVec,
    stale_published_heights: IntCounterVec,
    execution_watermark_lead_checkpoints: HistogramVec,
    execution_watermark_history_gap_checkpoints: Histogram,
    heights_refreshed_timestamp_ms: IntGauge,
}

impl MonotonicReadMetrics {
    pub fn new(registry: &Registry) -> Self {
        Self {
            outcomes: register_int_counter_vec_with_registry!(
                "rpc_monotonic_read_outcomes",
                "Requests carrying x-sui-min-checkpoint by method group and outcome. Refused \
                 before the handler: timed_out, behind_max_lag (refused at once, too far below \
                 the floor to wait), not_ready and not_served_here (with their cause), and \
                 invalid_header. After the handler: handler_floor_not_reached, \
                 handler_not_ready and handler_not_served_here (with their cause) for refusals \
                 the handler returns, not_served_here for an answer the layer replaces with a \
                 refusal, and served_without_wait or served_after_wait for every other response, \
                 including other errors. Outcomes after the handler are counted when it returns, \
                 so a request whose deadline or client ends it while it is held or while its \
                 handler runs is not counted.",
                &["group", "outcome", "cause"],
                registry,
            )
            .unwrap(),
            refusal_gap_checkpoints: register_histogram_vec_with_registry!(
                "rpc_monotonic_read_refusal_gap_checkpoints",
                format!(
                    "At each refusal for a floor not reached, how many checkpoints the method \
                     group's height was below the floor. Gaps above {MAX_RECORDED_REFUSAL_GAP} \
                     are recorded as {MAX_RECORDED_REFUSAL_GAP}."
                ),
                &["group"],
                prometheus::exponential_buckets(1.0, 2.0, REFUSAL_GAP_BUCKETS).unwrap(),
                registry,
            )
            .unwrap(),
            stale_published_heights: register_int_counter_vec_with_registry!(
                "rpc_monotonic_read_stale_published_heights",
                "Requests whose method group's published height was more than the maximum lag \
                 below their floor while the height read from the stores was within it. They \
                 wait instead of being refused, and are counted again by their outcome.",
                &["group"],
                registry,
            )
            .unwrap(),
            execution_watermark_lead_checkpoints: register_histogram_vec_with_registry!(
                "rpc_monotonic_read_execution_watermark_lead_checkpoints",
                "For each answer stamped with the execution watermark, how many checkpoints the \
                 stamp was above the published History height. A client that raises its floor to \
                 the stamp waits that long on its next History read on the same replica, or is \
                 refused when it exceeds the maximum lag.",
                &["group"],
                LEAD_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            execution_watermark_history_gap_checkpoints: register_histogram_with_registry!(
                "rpc_monotonic_read_execution_watermark_history_gap_checkpoints",
                "At each refresh of the published heights, how many checkpoints the execution \
                 watermark was above the History height, whether or not any answer was stamped \
                 with it. Unary answers to opted-in requests are stamped with the watermark, so \
                 this is how far a floor they raise can run ahead of what History reads can be \
                 answered at.",
                LEAD_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            heights_refreshed_timestamp_ms: register_int_gauge_with_registry!(
                "rpc_monotonic_read_heights_refreshed_timestamp_ms",
                "Unix time, in milliseconds, of the last successful refresh of the heights \
                 opted-in requests wait on. A refresh follows every executed or indexed \
                 checkpoint, so while the chain advances its age is how stale those heights are.",
                registry,
            )
            .unwrap(),
        }
    }

    pub(crate) fn observe_refresh(&self) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since_epoch| since_epoch.as_millis() as i64);
        self.heights_refreshed_timestamp_ms.set(now_ms);
    }

    pub(crate) fn observe_execution_watermark_history_gap(&self, gap: u64) {
        self.execution_watermark_history_gap_checkpoints
            .observe(gap as f64);
    }
}

/// Buckets, in checkpoints, of the histograms of how far the execution watermark leads the
/// History height.
const LEAD_BUCKETS: &[f64] = &[
    0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0, 15.0, 20.0, 50.0, 100.0, 1000.0,
];

/// A store whose execution watermark and group heights a test sets. Checkpoint N is in epoch
/// N / 10, at N * 1000 ms; it ends its epoch if it is `epoch_ends_at`, and the store holds its
/// summary unless it is above `summaries_through`. While `execution_watermark` is `None`, no
/// checkpoint bounds live state.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestStore {
    pub execution_watermark: std::sync::Mutex<Option<u64>>,
    pub group_height_now: std::sync::Mutex<Option<GroupHeight>>,
    pub epoch_ends_at: std::sync::Mutex<Option<u64>>,
    pub summaries_through: std::sync::Mutex<Option<u64>>,
}

#[cfg(test)]
impl MonotonicReadStore for TestStore {
    fn execution_watermark(&self) -> Result<Option<u64>, String> {
        Ok(*self.execution_watermark.lock().unwrap())
    }

    fn checkpoint_summary(&self, checkpoint: u64) -> Option<StampSummary> {
        if self
            .summaries_through
            .lock()
            .unwrap()
            .is_some_and(|through| checkpoint > through)
        {
            return None;
        }
        Some(StampSummary {
            epoch: checkpoint / 10,
            timestamp_ms: checkpoint * 1000,
            ends_epoch: *self.epoch_ends_at.lock().unwrap() == Some(checkpoint),
        })
    }

    fn group_height_now(&self, _group: MethodGroup) -> Option<GroupHeight> {
        *self.group_height_now.lock().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use prometheus::core::Metric as _;
    use sui_rpc::headers::X_SUI_CHECKPOINT_HEIGHT;
    use sui_rpc::headers::X_SUI_EPOCH;
    use sui_rpc::headers::X_SUI_TIMESTAMP_MS;
    use tower::ServiceExt;
    use tower::service_fn;

    use super::super::X_SUI_MIN_CHECKPOINT;
    use super::super::assert_floor_not_reached;
    use super::*;
    use crate::proto::google::rpc::Status;
    use crate::reader::assert_status_not_served_here;
    use crate::reader::assert_status_refusal;
    use tokio::sync::watch;

    const GET_CHECKPOINT: &str = "/sui.rpc.v2.LedgerService/GetCheckpoint";
    const GET_OBJECT: &str = "/sui.rpc.v2.LedgerService/GetObject";
    const GET_EPOCH: &str = "/sui.rpc.v2.LedgerService/GetEpoch";
    const GET_PROTOCOL_CONFIG: &str = "/sui.rpc.v2.LedgerService/GetProtocolConfig";
    const LIST_TRANSACTIONS: &str = "/sui.rpc.v2.LedgerService/ListTransactions";
    const LOOKUP_NAME: &str = "/sui.rpc.v2.NameService/LookupName";
    const VERIFY_SIGNATURE: &str = "/sui.rpc.v2.SignatureVerificationService/VerifySignature";
    const SUBSCRIBE: &str = "/sui.rpc.v2.SubscriptionService/SubscribeCheckpoints";
    const EXECUTE: &str = "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction";
    const SIMULATE: &str = "/sui.rpc.v2.TransactionExecutionService/SimulateTransaction";
    const WAIT: Duration = Duration::from_millis(100);

    /// The publisher of the heights a test's wait layer reads, with every group at `height`, or
    /// not yet published.
    fn heights(height: Option<u64>) -> watch::Sender<GroupHeight> {
        watch::Sender::new(height.map_or(
            GroupHeight::NotReady(NotReadyCause::Starting),
            GroupHeight::Ready,
        ))
    }

    /// What the service behind a test's wait layer does with each request it gets.
    type Handler = fn(&AdmittedFloor) -> tonic::Code;

    /// Calls `path` with `headers` through a wait layer over a service that answers with the code
    /// `handler` returns for an admitted request (`OK` for any other). Every answer carries a
    /// [`ListingHeight`] of 6, which the layer reads only from a listing stream's.
    async fn respond_with(
        heights: impl Into<GroupHeights>,
        store: Arc<TestStore>,
        has_rpc_indexes: bool,
        path: &str,
        headers: &[(&str, &str)],
        handler: impl Fn(&AdmittedFloor) -> tonic::Code + Clone + Send + 'static,
    ) -> http::Response<()> {
        let layer = MonotonicReadLayer::new(heights.into(), store, has_rpc_indexes, WAIT, 1, None);
        // The service echoes what the layer admitted the request at.
        let service = layer.layer(service_fn(move |request: http::Request<()>| {
            let handler = handler.clone();
            async move {
                let admitted = request.extensions().get::<AdmittedFloor>().cloned();
                let code = admitted.as_ref().map_or(tonic::Code::Ok, handler);
                let mut response = if code == tonic::Code::Ok {
                    http::Response::new(())
                } else {
                    let response = tonic::Status::new(code, "").into_http::<()>();
                    let (parts, _) = response.into_parts();
                    http::Response::from_parts(parts, ())
                };
                if let Some(admitted) = admitted {
                    response.extensions_mut().insert(admitted);
                }
                response.extensions_mut().insert(ListingHeight(6));
                Ok::<_, Infallible>(response)
            }
        }));
        let mut request = http::Request::builder().uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        service.oneshot(request.body(()).unwrap()).await.unwrap()
    }

    /// A store whose execution watermark is `watermark`.
    fn store_at_watermark(watermark: u64) -> Arc<TestStore> {
        let store = TestStore::default();
        *store.execution_watermark.lock().unwrap() = Some(watermark);
        Arc::new(store)
    }

    /// A store whose execution watermark is 9.
    fn store_at_watermark_9() -> Arc<TestStore> {
        store_at_watermark(9)
    }

    /// [`respond_with`] over a store at watermark 9 and a service that answers `OK` and reads
    /// nothing.
    async fn respond(
        heights: impl Into<GroupHeights>,
        has_rpc_indexes: bool,
        path: &str,
        headers: &[(&str, &str)],
    ) -> http::Response<()> {
        respond_with(
            heights,
            store_at_watermark_9(),
            has_rpc_indexes,
            path,
            headers,
            |_| tonic::Code::Ok,
        )
        .await
    }

    /// Calls `path` with `headers` as [`respond`] does, and returns the refusal's
    /// `google.rpc.Status`, if any.
    async fn call(
        heights: impl Into<GroupHeights>,
        has_rpc_indexes: bool,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<(), Status> {
        use prost::Message;

        let response = respond(heights, has_rpc_indexes, path, headers).await;
        match tonic::Status::from_header_map(response.headers()) {
            Some(status) => Err(Status::decode(status.details()).unwrap()),
            None => Ok(()),
        }
    }

    /// The `x-sui-checkpoint-height` of `response`.
    fn stamp(response: &http::Response<()>) -> Option<u64> {
        response
            .headers()
            .get(X_SUI_CHECKPOINT_HEIGHT)
            .map(|value| value.to_str().unwrap().parse().unwrap())
    }

    /// What the wait layer admitted `response`'s request at: its floor and the History height.
    fn admitted(response: &http::Response<()>) -> Option<(u64, GroupHeight)> {
        response
            .extensions()
            .get::<AdmittedFloor>()
            .map(|admitted| (admitted.floor, admitted.history))
    }

    #[tokio::test(start_paused = true)]
    async fn response_records_how_long_the_request_was_held() {
        let heights = &heights(Some(4));
        // The watermark is at the executed checkpoint: no checkpoint is in execution.
        let held = |floor: &'static str| async move {
            respond_with(
                heights,
                store_at_watermark(4),
                true,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, floor)],
                |_| tonic::Code::Ok,
            )
            .await
        };
        let waited = |response: http::Response<()>| {
            response.extensions().get::<MonotonicReadWait>().copied()
        };

        // Served without waiting, and refused at once for being more than `max_lag` behind.
        for floor in ["4", "7"] {
            assert_eq!(waited(held(floor).await), None, "floor {floor}");
        }
        // Refused once the wait ran out.
        assert_eq!(waited(held("5").await), Some(MonotonicReadWait(WAIT)));
        // Served once the height reached the floor, woken by the publish before the wait ran out.
        let mut response = Box::pin(held("5"));
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .expect_err("held while the height is below the floor");
        heights.send_replace(GroupHeight::Ready(5));
        let response = response.await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(admitted(&response), Some((5, GroupHeight::Ready(5))));
        assert_eq!(
            waited(response),
            Some(MonotonicReadWait(Duration::from_millis(50)))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn floor_not_reached_in_time_is_refused_as_retryable() {
        let heights = heights(Some(4));
        let start = tokio::time::Instant::now();
        let status = call(
            &heights,
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "5")],
        )
        .await
        .unwrap_err();
        assert_floor_not_reached(&status, 5, 5);
        assert_eq!(start.elapsed(), WAIT);
    }

    /// A floor more than the maximum lag above the height is refused at once, unless the gap is
    /// covered by the checkpoints the node is executing (W - A) and the maximum lag: those
    /// requests wait. A maximum lag of 0 never waits.
    #[tokio::test(start_paused = true)]
    async fn height_more_than_max_lag_below_the_floor_is_refused_at_once() {
        // Every group, the executed checkpoint A included, is at 4.
        let heights = &heights(Some(4));
        let request = |watermark: u64, max_lag: u64, floor: &'static str| async move {
            let layer = MonotonicReadLayer::new(
                heights.into(),
                store_at_watermark(watermark),
                true,
                WAIT,
                max_lag,
                None,
            );
            let service = layer.layer(service_fn(|_: http::Request<()>| async {
                Ok::<_, Infallible>(http::Response::new(()))
            }));
            let request = http::Request::builder()
                .uri(GET_CHECKPOINT)
                .header(X_SUI_MIN_CHECKPOINT, floor)
                .body(())
                .unwrap();
            let start = tokio::time::Instant::now();
            let response = service.oneshot(request).await.unwrap();
            let status = tonic::Status::from_header_map(response.headers())
                .map(|status| <Status as prost::Message>::decode(status.details()).unwrap());
            (status, start.elapsed())
        };

        // No checkpoint in execution: 2 above the height is past a maximum lag of 1.
        let (status, elapsed) = request(4, 1, "6").await;
        assert_floor_not_reached(&status.unwrap(), 6, 5);
        assert_eq!(elapsed, Duration::ZERO);

        // Checkpoints 5 to 9 in execution: a floor up to 10 waits, and 11 is refused at once.
        let (status, elapsed) = request(9, 1, "10").await;
        assert_floor_not_reached(&status.unwrap(), 10, 5);
        assert_eq!(elapsed, WAIT);
        let (status, elapsed) = request(9, 1, "11").await;
        assert_floor_not_reached(&status.unwrap(), 11, 5);
        assert_eq!(elapsed, Duration::ZERO);

        // A maximum lag of 0 refuses any floor above the height at once.
        let (status, elapsed) = request(9, 0, "5").await;
        assert_floor_not_reached(&status.unwrap(), 5, 5);
        assert_eq!(elapsed, Duration::ZERO);
    }

    /// A published height can trail the stores until the heights task's next publish. A request
    /// that only this delay puts more than the maximum lag below its floor waits for the publish.
    #[tokio::test(start_paused = true)]
    async fn published_height_behind_the_stores_waits_instead_of_refusing() {
        let heights = &heights(Some(4));
        let store = store_at_watermark(4);
        let request = |store: &Arc<TestStore>| {
            respond_with(
                heights,
                store.clone(),
                true,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, "6")],
                |_| tonic::Code::Ok,
            )
        };

        // The stores are behind too: refused at once.
        *store.group_height_now.lock().unwrap() = Some(GroupHeight::Ready(4));
        let start = tokio::time::Instant::now();
        let response = request(&store).await;
        assert!(tonic::Status::from_header_map(response.headers()).is_some());
        assert_eq!(start.elapsed(), Duration::ZERO);

        // The stores are within the maximum lag: held, and served once the height is published.
        *store.group_height_now.lock().unwrap() = Some(GroupHeight::Ready(5));
        let mut response = Box::pin(request(&store));
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .expect_err("held until the height is published");
        heights.send_replace(GroupHeight::Ready(6));
        *store.execution_watermark.lock().unwrap() = Some(9);
        let response = response.await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(stamp(&response), Some(9));
    }

    #[tokio::test(start_paused = true)]
    async fn floor_at_or_below_the_height_is_served_without_waiting() {
        let heights = heights(Some(4));
        for floor in [0, 4] {
            let response = respond(
                &heights,
                true,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, &floor.to_string())],
            )
            .await;
            assert!(tonic::Status::from_header_map(response.headers()).is_none());
            assert_eq!(admitted(&response), Some((floor, GroupHeight::Ready(4))));
        }
        // The handler gets the History height, not the height the request was admitted at.
        for history in [
            GroupHeight::Ready(2),
            GroupHeight::NotReady(NotReadyCause::RestoreBackfill),
        ] {
            let publisher = watch::Sender::new(history);
            let history_behind = GroupHeights {
                history: publisher.subscribe(),
                ..GroupHeights::from(&heights)
            };
            let response = respond(
                history_behind,
                true,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, "4")],
            )
            .await;
            assert_eq!(admitted(&response), Some((4, history)));
        }
        // A request without a floor reaches the service with none.
        let response = respond(&heights, true, GET_CHECKPOINT, &[]).await;
        assert_eq!(admitted(&response), None);
    }

    /// Each unary answer is stamped with the execution watermark, and each listing stream with
    /// the checkpoint its handler capped it at or the floor, whichever is higher, with or without
    /// the header. Refusals and subscriptions carry no stamp.
    #[tokio::test(start_paused = true)]
    async fn answers_are_stamped_and_refusals_are_not() {
        let heights_at_9 = &heights(Some(9));
        let heights = &heights(Some(4));
        let store = store_at_watermark_9();
        let respond = |path: &'static str, handler: Handler| {
            respond_with(
                heights,
                store.clone(),
                true,
                path,
                &[(X_SUI_MIN_CHECKPOINT, "3")],
                handler,
            )
        };

        let response = respond(GET_CHECKPOINT, |_| tonic::Code::Ok).await;
        assert_eq!(stamp(&response), Some(9));
        assert_eq!(response.headers().get(X_SUI_EPOCH).unwrap(), "0");
        assert_eq!(response.headers().get(X_SUI_TIMESTAMP_MS).unwrap(), "9000");

        // `NOT_FOUND` is an answer.
        let response = respond(GET_CHECKPOINT, |_| tonic::Code::NotFound).await;
        assert_eq!(stamp(&response), Some(9));

        // A listing stream is stamped with its listing height, or with a floor above it.
        let response = respond(LIST_TRANSACTIONS, |_| tonic::Code::Ok).await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(stamp(&response), Some(6));
        assert_eq!(response.headers().get(X_SUI_EPOCH).unwrap(), "0");
        assert_eq!(response.headers().get(X_SUI_TIMESTAMP_MS).unwrap(), "6000");
        let response = respond_with(
            heights_at_9,
            store.clone(),
            true,
            LIST_TRANSACTIONS,
            &[(X_SUI_MIN_CHECKPOINT, "8")],
            |_| tonic::Code::Ok,
        )
        .await;
        assert_eq!(stamp(&response), Some(8));
        let response = respond(LIST_TRANSACTIONS, |_| tonic::Code::Unavailable).await;
        assert_eq!(stamp(&response), None);

        // On a node where no checkpoint bounds its state, an opted-in unary request is refused
        // before its handler runs and whatever its floor, unless it accepts executed data, which
        // is answered without a stamp. Simulation is answered without a stamp, a listing stream,
        // which reads only what the indexes committed, keeps its listing height, and a request
        // without the header is answered without a stamp.
        *store.execution_watermark.lock().unwrap() = None;
        for (path, floor) in [
            (GET_CHECKPOINT, "3"),
            (VERIFY_SIGNATURE, "3"),
            (GET_CHECKPOINT, "100"),
        ] {
            let response = respond_with(
                heights,
                store.clone(),
                true,
                path,
                &[(X_SUI_MIN_CHECKPOINT, floor)],
                |_| unreachable!("refused before the handler runs"),
            )
            .await;
            let status = tonic::Status::from_header_map(response.headers()).expect("refused");
            assert_status_not_served_here(
                &<Status as prost::Message>::decode(status.details()).unwrap(),
                NotServedHereCause::UncertifiedLiveState,
            );
            assert_eq!(stamp(&response), None);
        }
        let response = respond_with(
            heights,
            store.clone(),
            true,
            GET_CHECKPOINT,
            &[
                (X_SUI_MIN_CHECKPOINT, "3"),
                (crate::finality::X_SUI_FINALITY_LEVEL, "executed"),
            ],
            |_| tonic::Code::Ok,
        )
        .await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(stamp(&response), None);
        let response = respond(SIMULATE, |_| tonic::Code::Ok).await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(stamp(&response), None);
        let response = respond(LIST_TRANSACTIONS, |_| tonic::Code::Ok).await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(stamp(&response), Some(6));
        let response = respond_with(heights, store.clone(), true, GET_CHECKPOINT, &[], |_| {
            tonic::Code::Ok
        })
        .await;
        assert!(tonic::Status::from_header_map(response.headers()).is_none());
        assert_eq!(stamp(&response), None);
        *store.execution_watermark.lock().unwrap() = Some(9);

        // An expired name is an answer only from `NameService`.
        let response = respond(LOOKUP_NAME, |_| tonic::Code::ResourceExhausted).await;
        assert_eq!(stamp(&response), Some(9));
        let response = respond(GET_CHECKPOINT, |_| tonic::Code::ResourceExhausted).await;
        assert_eq!(stamp(&response), None);

        // Refusals from the handler.
        for code in [
            tonic::Code::Unavailable,
            tonic::Code::OutOfRange,
            tonic::Code::InvalidArgument,
            tonic::Code::Internal,
        ] {
            let response = respond_with(
                heights,
                store.clone(),
                true,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, "3")],
                move |_| code,
            )
            .await;
            assert_eq!(stamp(&response), None, "{code:?}");
        }

        // The layer's own refusal and a subscription.
        let response = respond_with(
            heights,
            store.clone(),
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "100")],
            |_| tonic::Code::Ok,
        )
        .await;
        assert!(tonic::Status::from_header_map(response.headers()).is_some());
        assert_eq!(stamp(&response), None);
        assert_eq!(stamp(&respond(SUBSCRIBE, |_| tonic::Code::Ok).await), None);

        // A request without the header is stamped as an opted-in one: a unary answer with the
        // watermark, a listing with its listing height. A subscription carries no stamp.
        let plain = |path: &'static str| {
            respond_with(heights, store.clone(), true, path, &[], |_| tonic::Code::Ok)
        };
        let response = plain(GET_CHECKPOINT).await;
        assert_eq!(stamp(&response), Some(9));
        assert_eq!(response.headers().get(X_SUI_EPOCH).unwrap(), "0");
        assert_eq!(response.headers().get(X_SUI_TIMESTAMP_MS).unwrap(), "9000");
        assert_eq!(stamp(&plain(LIST_TRANSACTIONS).await), Some(6));
        assert_eq!(stamp(&plain(SUBSCRIBE).await), None);
    }

    /// The execution watermark that stamps an answer is read after the handler returns, so it
    /// covers every read the handler made.
    #[tokio::test(start_paused = true)]
    async fn answers_are_stamped_with_the_watermark_read_after_the_handler() {
        let store = store_at_watermark_9();
        let handler = {
            let store = store.clone();
            move |_: &AdmittedFloor| {
                *store.execution_watermark.lock().unwrap() = Some(12);
                tonic::Code::Ok
            }
        };
        let response = respond_with(
            &heights(Some(4)),
            store,
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "3")],
            handler,
        )
        .await;
        assert_eq!(stamp(&response), Some(12));
    }

    /// A node whose role changes to running consensus while a handler runs has no checkpoint that
    /// bounds its state once the handler returns: the answer is replaced by the
    /// `uncertified_live_state` refusal and counted as that refusal only.
    #[tokio::test(start_paused = true)]
    async fn refused_answer_is_counted_only_as_a_refusal() {
        let metrics = Arc::new(MonotonicReadMetrics::new(&Registry::new()));
        let heights = heights(Some(4));
        let store = store_at_watermark_9();
        let layer = MonotonicReadLayer::new(
            (&heights).into(),
            store.clone(),
            true,
            WAIT,
            1,
            Some(metrics.clone()),
        );
        let service = layer.layer(service_fn(move |_: http::Request<()>| {
            *store.execution_watermark.lock().unwrap() = None;
            async { Ok::<_, Infallible>(http::Response::new(())) }
        }));
        let request = http::Request::builder()
            .uri(GET_CHECKPOINT)
            .header(X_SUI_MIN_CHECKPOINT, "3")
            .body(())
            .unwrap();
        let response = service.oneshot(request).await.unwrap();
        assert!(tonic::Status::from_header_map(response.headers()).is_some());
        let count = |group: MethodGroup, outcome: &str, cause: &str| {
            metrics
                .outcomes
                .with_label_values(&[group.as_str(), outcome, cause])
                .get()
        };
        let uncertified = NotServedHereCause::UncertifiedLiveState.as_str();
        assert_eq!(count(MethodGroup::Tip, "not_served_here", uncertified), 1);
        assert_eq!(count(MethodGroup::Tip, "served_without_wait", ""), 0);
    }

    /// A refusal a handler returns for a request the layer admitted is counted under its own
    /// outcome and cause, not as served. Any other error the handler returns, or one whose
    /// details do not decode, is counted as served.
    #[tokio::test(start_paused = true)]
    async fn handler_refusals_are_counted_apart_from_served_requests() {
        fn response_of(error: RpcError) -> http::Response<()> {
            let (parts, _) = tonic::Status::from(error).into_http::<()>().into_parts();
            http::Response::from_parts(parts, ())
        }
        // The response a case's handler returns, with the outcome and cause it is counted under.
        type Case = (fn() -> http::Response<()>, &'static str, &'static str);
        let cases: [Case; 5] = [
            (
                || response_of(floor_not_reached(4, Some(3))),
                "handler_floor_not_reached",
                "",
            ),
            (
                || response_of(not_ready(NotReadyCause::PruningRace, "")),
                "handler_not_ready",
                "pruning_race",
            ),
            (
                || response_of(indexes_disabled()),
                "handler_not_served_here",
                "no_rpc_indexes",
            ),
            (
                || response_of(RpcError::new(tonic::Code::Unavailable, "")),
                "served_without_wait",
                "",
            ),
            (
                || {
                    http::Response::builder()
                        .header("grpc-status", "14")
                        .header("grpc-status-details-bin", "not base64")
                        .body(())
                        .unwrap()
                },
                "served_without_wait",
                "",
            ),
        ];
        for (respond, outcome, cause) in cases {
            let metrics = Arc::new(MonotonicReadMetrics::new(&Registry::new()));
            let layer = MonotonicReadLayer::new(
                (&heights(Some(4))).into(),
                store_at_watermark_9(),
                true,
                WAIT,
                1,
                Some(metrics.clone()),
            );
            let service = layer.layer(service_fn(move |_: http::Request<()>| async move {
                Ok::<_, Infallible>(respond())
            }));
            let request = http::Request::builder()
                .uri(GET_OBJECT)
                .header(X_SUI_MIN_CHECKPOINT, "4")
                .body(())
                .unwrap();
            let response = service.oneshot(request).await.unwrap();
            assert_eq!(stamp(&response), None, "{outcome}");
            assert_eq!(
                counted_outcomes(&metrics),
                [("tip".to_owned(), outcome.to_owned(), cause.to_owned(), 1)],
            );
        }
    }

    /// Every series of `metrics`' outcome counter, as (group, outcome, cause, count).
    fn counted_outcomes(metrics: &MonotonicReadMetrics) -> Vec<(String, String, String, u64)> {
        use prometheus::core::Collector as _;

        metrics
            .outcomes
            .collect()
            .iter()
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let label = |name: &str| {
                    let label = metric.get_label().iter().find(|label| label.name() == name);
                    label.unwrap().value().to_owned()
                };
                let count = metric.get_counter().value() as u64;
                (label("group"), label("outcome"), label("cause"), count)
            })
            .collect()
    }

    /// While the watermark is the last checkpoint of epoch 0 (9) and the node holds no summary
    /// above it, an answer is stamped 9, in epoch 0, unless its method can call epoch 1 the
    /// current one or judge a request against it: `GetEpoch`, `GetProtocolConfig`,
    /// `SimulateTransaction` and `VerifySignature` answers are stamped with epoch 1's first
    /// checkpoint (10), with epoch 1 and checkpoint 9's timestamp.
    #[tokio::test(start_paused = true)]
    async fn answers_that_report_the_current_epoch_at_its_last_checkpoint_are_stamped_with_the_next()
     {
        let heights = &heights(Some(9));
        let store = Arc::new(TestStore::default());
        *store.execution_watermark.lock().unwrap() = Some(9);
        *store.epoch_ends_at.lock().unwrap() = Some(9);
        *store.summaries_through.lock().unwrap() = Some(9);
        let request = |path: &'static str, floor: &'static str| {
            let store = store.clone();
            async move {
                respond_with(
                    heights,
                    store,
                    true,
                    path,
                    &[(X_SUI_MIN_CHECKPOINT, floor)],
                    |_| tonic::Code::Ok,
                )
                .await
            }
        };

        let response = request(GET_OBJECT, "3").await;
        assert_eq!(stamp(&response), Some(9));
        assert_eq!(response.headers().get(X_SUI_EPOCH).unwrap(), "0");
        assert_eq!(response.headers().get(X_SUI_TIMESTAMP_MS).unwrap(), "9000");
        for path in [GET_EPOCH, GET_PROTOCOL_CONFIG, SIMULATE, VERIFY_SIGNATURE] {
            let response = request(path, "3").await;
            assert_eq!(stamp(&response), Some(10), "{path}");
            let headers = response.headers();
            assert_eq!(headers.get(X_SUI_EPOCH).unwrap(), "1", "{path}");
            assert_eq!(headers.get(X_SUI_TIMESTAMP_MS).unwrap(), "9000", "{path}");
            assert!(headers.get(sui_rpc::headers::X_SUI_TIMESTAMP).is_some());
        }
    }

    /// A response whose HTTP status is not `200` is not a gRPC answer, even without
    /// `grpc-status`: the router's `404` and `405`, tonic's `415`, and a proxy's `429` or `503`.
    #[tokio::test(start_paused = true)]
    async fn responses_that_are_not_http_ok_are_not_stamped() {
        let heights = heights(Some(4));
        for status in [200, 404, 405, 415, 429, 503] {
            let layer = MonotonicReadLayer::new(
                (&heights).into(),
                store_at_watermark_9(),
                true,
                WAIT,
                1,
                None,
            );
            let service = layer.layer(service_fn(move |_: http::Request<()>| async move {
                Ok::<_, Infallible>(http::Response::builder().status(status).body(()).unwrap())
            }));
            let request = http::Request::builder()
                .uri(GET_CHECKPOINT)
                .header(X_SUI_MIN_CHECKPOINT, "3")
                .body(())
                .unwrap();
            let response = service.oneshot(request).await.unwrap();
            let expected = (status == 200).then_some(9);
            assert_eq!(stamp(&response), expected, "{status}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn group_that_is_not_ready_refuses_at_once() {
        // Nothing published yet.
        let heights = heights(None);
        let status = call(
            &heights,
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "0")],
        )
        .await
        .unwrap_err();
        assert_status_refusal(
            &status,
            tonic::Code::Unavailable,
            crate::ErrorReason::NotReady,
            "starting",
        );

        heights.send_replace(GroupHeight::Ready(10));
        let restoring = watch::Sender::new(GroupHeight::NotReady(NotReadyCause::RestoreBackfill));
        let history_restoring = GroupHeights {
            history: restoring.subscribe(),
            ..GroupHeights::from(&heights)
        };
        let status = call(
            history_restoring.clone(),
            true,
            LIST_TRANSACTIONS,
            &[(X_SUI_MIN_CHECKPOINT, "0")],
        )
        .await
        .unwrap_err();
        assert_status_refusal(
            &status,
            tonic::Code::Unavailable,
            crate::ErrorReason::NotReady,
            "restore_backfill",
        );
        call(
            history_restoring,
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "10")],
        )
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn node_without_indexes_refuses_index_backed_methods() {
        let heights = heights(Some(4));
        let status = call(
            &heights,
            false,
            LIST_TRANSACTIONS,
            &[(X_SUI_MIN_CHECKPOINT, "0")],
        )
        .await
        .unwrap_err();
        assert_status_not_served_here(&status, NotServedHereCause::NoRpcIndexes);
        call(
            &heights,
            false,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "4")],
        )
        .await
        .unwrap();
        // Without the header, nothing changes.
        call(&heights, false, LIST_TRANSACTIONS, &[]).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn requests_that_do_not_wait_pass_through() {
        // Nothing published, so any request that waited would be refused.
        let heights = heights(None);
        // Without the header.
        call(&heights, true, GET_CHECKPOINT, &[]).await.unwrap();
        // Execution, even far behind the floor or with a malformed header, and unstamped.
        for floor in ["1000", "latest"] {
            let response = respond(&heights, true, EXECUTE, &[(X_SUI_MIN_CHECKPOINT, floor)]).await;
            assert!(tonic::Status::from_header_map(response.headers()).is_none());
            assert_eq!(stamp(&response), None);
        }
        // Methods outside the table, with a malformed or duplicate header too.
        for headers in [
            &[(X_SUI_MIN_CHECKPOINT, "1000")][..],
            &[(X_SUI_MIN_CHECKPOINT, "latest")],
            &[(X_SUI_MIN_CHECKPOINT, "1"), (X_SUI_MIN_CHECKPOINT, "2")],
        ] {
            call(&heights, true, "/grpc.health.v1.Health/Check", headers)
                .await
                .unwrap();
        }
    }

    /// A malformed, empty or repeated header on a method in the table is `INVALID_ARGUMENT`.
    #[tokio::test(start_paused = true)]
    async fn malformed_header_is_invalid_argument() {
        let heights = heights(Some(4));
        for headers in [
            &[(X_SUI_MIN_CHECKPOINT, "latest")][..],
            &[(X_SUI_MIN_CHECKPOINT, "")],
            &[(X_SUI_MIN_CHECKPOINT, "4"), (X_SUI_MIN_CHECKPOINT, "4")],
        ] {
            let status = call(&heights, true, GET_CHECKPOINT, headers)
                .await
                .unwrap_err();
            assert_eq!(
                status.code,
                tonic::Code::InvalidArgument as i32,
                "{headers:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_gap_metric_caps_a_client_chosen_floor() {
        let metrics = Arc::new(MonotonicReadMetrics::new(&Registry::new()));
        let heights = heights(Some(4));
        let layer = MonotonicReadLayer::new(
            (&heights).into(),
            store_at_watermark_9(),
            true,
            WAIT,
            1,
            Some(metrics.clone()),
        );
        let service = layer.layer(service_fn(|_: http::Request<()>| async {
            Ok::<_, Infallible>(http::Response::new(()))
        }));
        for floor in [u64::MAX, 6] {
            let request = http::Request::builder()
                .uri(GET_CHECKPOINT)
                .header(X_SUI_MIN_CHECKPOINT, floor.to_string())
                .body(())
                .unwrap();
            let response = service.clone().oneshot(request).await.unwrap();
            assert!(tonic::Status::from_header_map(response.headers()).is_some());
        }
        let gaps = metrics
            .refusal_gap_checkpoints
            .with_label_values(&[MethodGroup::Tip.as_str()]);
        assert_eq!(gaps.get_sample_count(), 2);
        assert_eq!(gaps.get_sample_sum(), (MAX_RECORDED_REFUSAL_GAP + 2) as f64);
        // The capped gap stays out of every finite bucket, as the real gap would.
        let histogram = gaps.metric();
        let last_finite_bucket = histogram.get_histogram().get_bucket().last().unwrap();
        assert_eq!(last_finite_bucket.cumulative_count(), 1);
    }
}
