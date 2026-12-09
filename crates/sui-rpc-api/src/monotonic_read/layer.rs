// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The wait layer: admits or refuses each opted-in request before its handler runs.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use http::HeaderMap;
use prometheus::HistogramVec;
use prometheus::IntCounterVec;
use prometheus::IntGauge;
use prometheus::Registry;
use prometheus::register_histogram_vec_with_registry;
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_gauge_with_registry;
use tower::Layer;
use tower::Service;

use super::AdmittedFloor;
use super::GroupHeight;
use super::GroupHeights;
use super::MethodGroup;
use super::MonotonicReadWait;
use super::floor_not_reached;
use super::method_entry;
use super::min_checkpoint_from_headers;
use crate::RpcError;
use crate::reader::NotReadyCause;
use crate::reader::NotServedHereCause;
use crate::reader::indexes_disabled;
use crate::reader::not_ready;

/// Holds each opted-in request until the height of its method's group reaches the request's
/// floor, and refuses it when the group is not ready, the height is more than `max_lag` below
/// the floor, or the height does not reach the floor within the wait. Requests without the
/// header and methods outside the table, `ExecuteTransaction` included, pass straight through.
/// On a server without the rpc indexes (`has_rpc_indexes` false), methods that need them are
/// refused with `NOT_SERVED_HERE` (`no_rpc_indexes`). An opted-in request it admits reaches the
/// handler with its floor and the History height in `AdmittedFloor`. The response to a request
/// it held carries how long in [`MonotonicReadWait`].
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
    has_rpc_indexes: bool,
    wait_timeout: Duration,
    max_lag: u64,
    metrics: Option<Arc<MonotonicReadMetrics>>,
}

impl MonotonicReadLayer {
    pub fn new(
        heights: GroupHeights,
        has_rpc_indexes: bool,
        wait_timeout: Duration,
        max_lag: u64,
        metrics: Option<Arc<MonotonicReadMetrics>>,
    ) -> Self {
        Self {
            admission: Arc::new(Admission {
                heights,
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
            let mut waited = None;
            let admitted = admission
                .admit(request.uri().path(), request.headers(), &mut waited)
                .await;
            let mut response = match admitted {
                Ok(admitted) => {
                    if let Some(admitted) = admitted {
                        request.extensions_mut().insert(admitted);
                    }
                    ready_inner.call(request).await?
                }
                Err(error) => tonic::Status::from(error).into_http(),
            };
            if let Some(waited) = waited {
                response.extensions_mut().insert(MonotonicReadWait(waited));
            }
            Ok(response)
        })
    }
}

impl Admission {
    /// Admits the request for `path` with `headers`, or refuses it. Returns what it admitted the
    /// request at, `None` for a request that ignores the floor. Sets `waited` to how long it held
    /// the request, if it did.
    async fn admit(
        &self,
        path: &str,
        headers: &HeaderMap,
        waited: &mut Option<Duration>,
    ) -> Result<Option<AdmittedFloor>, RpcError> {
        let Some(entry) = method_entry(path) else {
            return Ok(None);
        };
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

        let mut height = self.heights.get(group).clone();
        let current = match *height.borrow_and_update() {
            GroupHeight::Ready(current) => current,
            GroupHeight::NotReady(cause) => return Err(self.refuse_not_ready(group, cause)),
        };
        if current >= floor {
            self.count(group, "served_without_wait", "");
            return Ok(Some(self.admitted(floor)));
        }
        if floor - current > self.max_lag {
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
            GroupHeight::Ready(height) if height >= floor => {
                self.count(group, "served_after_wait", "");
                Ok(Some(self.admitted(floor)))
            }
            GroupHeight::Ready(height) => Err(self.refuse_floor(group, "timed_out", floor, height)),
            GroupHeight::NotReady(cause) => Err(self.refuse_not_ready(group, cause)),
        }
    }

    /// A request admitted at `floor`, with the History height now.
    fn admitted(&self, floor: u64) -> AdmittedFloor {
        AdmittedFloor {
            floor,
            history: *self.heights.get(MethodGroup::History).borrow(),
        }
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
    heights_refreshed_timestamp_ms: IntGauge,
}

impl MonotonicReadMetrics {
    pub fn new(registry: &Registry) -> Self {
        Self {
            outcomes: register_int_counter_vec_with_registry!(
                "rpc_monotonic_read_outcomes",
                "Requests carrying x-sui-min-checkpoint by method group and outcome: \
                 served_without_wait, served_after_wait, timed_out, behind_max_lag (refused at \
                 once, too far below the floor to wait), not_ready and not_served_here (with \
                 their cause), and invalid_header. A request whose deadline ends it while it is \
                 held is not counted.",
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
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use prometheus::core::Metric as _;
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
    const LIST_TRANSACTIONS: &str = "/sui.rpc.v2.LedgerService/ListTransactions";
    const EXECUTE: &str = "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction";
    const WAIT: Duration = Duration::from_millis(100);

    /// The publisher of the heights a test's wait layer reads, with every group at `height`, or
    /// not yet published.
    fn heights(height: Option<u64>) -> watch::Sender<GroupHeight> {
        watch::Sender::new(height.map_or(
            GroupHeight::NotReady(NotReadyCause::Starting),
            GroupHeight::Ready,
        ))
    }

    /// Calls `path` with `headers` through a wait layer over a service that answers `OK`.
    async fn respond(
        heights: impl Into<GroupHeights>,
        has_rpc_indexes: bool,
        path: &str,
        headers: &[(&str, &str)],
    ) -> http::Response<()> {
        let layer = MonotonicReadLayer::new(heights.into(), has_rpc_indexes, WAIT, 1, None);
        // The service answers `OK`, echoing the floor the layer admitted the request at.
        let service = layer.layer(service_fn(|request: http::Request<()>| async move {
            let mut response = http::Response::new(());
            if let Some(floor) = request.extensions().get::<AdmittedFloor>() {
                response.extensions_mut().insert(*floor);
            }
            Ok::<_, Infallible>(response)
        }));
        let mut request = http::Request::builder().uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        service.oneshot(request.body(()).unwrap()).await.unwrap()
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

    #[tokio::test(start_paused = true)]
    async fn response_records_how_long_the_request_was_held() {
        let heights = &heights(Some(4));
        let held = |floor: &'static str| async move {
            respond(
                heights,
                true,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, floor)],
            )
            .await
        };
        let waited = |response: http::Response<()>| {
            response.extensions().get::<MonotonicReadWait>().copied()
        };

        // Served without waiting, and refused at once for being more than `max_lag` behind.
        for floor in ["4", "6"] {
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
        assert_eq!(
            response.extensions().get::<AdmittedFloor>(),
            Some(&AdmittedFloor {
                floor: 5,
                history: GroupHeight::Ready(5)
            })
        );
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

    #[tokio::test(start_paused = true)]
    async fn height_more_than_max_lag_below_the_floor_is_refused_at_once() {
        let heights = heights(Some(4));
        let start = tokio::time::Instant::now();
        let status = call(
            &heights,
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "6")],
        )
        .await
        .unwrap_err();
        assert_floor_not_reached(&status, 6, 5);
        assert_eq!(start.elapsed(), Duration::ZERO);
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
            assert_eq!(
                response.extensions().get::<AdmittedFloor>(),
                Some(&AdmittedFloor {
                    floor,
                    history: GroupHeight::Ready(4)
                })
            );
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
            assert_eq!(
                response.extensions().get::<AdmittedFloor>(),
                Some(&AdmittedFloor { floor: 4, history })
            );
        }
        // A request without a floor reaches the service with none.
        let response = respond(&heights, true, GET_CHECKPOINT, &[]).await;
        assert_eq!(response.extensions().get::<AdmittedFloor>(), None);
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
        // Execution, even far behind the floor.
        call(&heights, true, EXECUTE, &[(X_SUI_MIN_CHECKPOINT, "1000")])
            .await
            .unwrap();
        // Methods outside the table.
        call(
            &heights,
            true,
            "/grpc.health.v1.Health/Check",
            &[(X_SUI_MIN_CHECKPOINT, "1000")],
        )
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_header_is_invalid_argument() {
        let heights = heights(Some(4));
        let status = call(
            &heights,
            true,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "latest")],
        )
        .await
        .unwrap_err();
        assert_eq!(status.code, tonic::Code::InvalidArgument as i32);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_gap_metric_caps_a_client_chosen_floor() {
        let metrics = Arc::new(MonotonicReadMetrics::new(&Registry::new()));
        let heights = heights(Some(4));
        let layer =
            MonotonicReadLayer::new((&heights).into(), true, WAIT, 1, Some(metrics.clone()));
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
