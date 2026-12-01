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

use super::GroupHeight;
use super::MethodGroup;
use super::PublishedHeights;
use super::floor_not_reached;
use super::method_entry;
use super::min_checkpoint_from_headers;
use crate::RpcError;
use crate::reader::NotServedHereCause;

/// How long before a request's deadline its wait ends, so its refusal reaches the client before
/// the deadline turns it into a `DEADLINE_EXCEEDED`, which nothing retries.
const DEADLINE_MARGIN: Duration = Duration::from_millis(10);

/// Holds each opted-in request until the height of its method's group reaches the request's
/// floor, and refuses it when the group is not ready, the height is more than `max_lag` below
/// the floor, or the height does not reach the floor within the wait. Requests without the
/// header, methods outside the table and `ExecuteTransaction` pass straight through.
///
/// The wait ends at the earliest of `wait_timeout` and 10ms before the client's `grpc-timeout`
/// and the server's own timeout.
#[derive(Clone)]
pub struct MonotonicReadLayer {
    admission: Arc<Admission>,
}

struct Admission {
    heights: PublishedHeights,
    wait_timeout: Duration,
    max_lag: u64,
    server_timeout: Option<Duration>,
    metrics: Option<Arc<MonotonicReadMetrics>>,
}

impl MonotonicReadLayer {
    pub fn new(
        heights: PublishedHeights,
        wait_timeout: Duration,
        max_lag: u64,
        server_timeout: Option<Duration>,
        metrics: Option<Arc<MonotonicReadMetrics>>,
    ) -> Self {
        Self {
            admission: Arc::new(Admission {
                heights,
                wait_timeout,
                max_lag,
                server_timeout,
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

    fn call(&mut self, request: http::Request<ReqBody>) -> Self::Future {
        // Only the service `poll_ready` readied may be called, so move that one into the future
        // and leave a fresh clone behind to be readied for the next request. See
        // https://docs.rs/tower/latest/tower/trait.Service.html#be-careful-when-cloning-inner-services
        let not_ready_inner = self.inner.clone();
        let mut ready_inner = std::mem::replace(&mut self.inner, not_ready_inner);
        let admission = self.admission.clone();

        Box::pin(async move {
            match admission
                .admit(request.uri().path(), request.headers())
                .await
            {
                Ok(()) => ready_inner.call(request).await,
                Err(error) => Ok(tonic::Status::from(error).into_http()),
            }
        })
    }
}

impl Admission {
    async fn admit(&self, path: &str, headers: &HeaderMap) -> Result<(), RpcError> {
        let Some(entry) = method_entry(path) else {
            return Ok(());
        };
        let group = entry.group;
        if group == MethodGroup::Execution {
            return Ok(());
        }
        let floor = match min_checkpoint_from_headers(headers) {
            Ok(None) => return Ok(()),
            Ok(Some(floor)) => floor,
            Err(error) => {
                self.count(group, "invalid_header", "");
                return Err(error);
            }
        };

        if entry.needs_rpc_indexes && !self.heights.has_rpc_indexes() {
            return Err(self.refuse(
                group,
                GroupHeight::NotServedHere(NotServedHereCause::NoRpcIndexes),
            ));
        }

        let mut height = self
            .heights
            .subscribe(group)
            .expect("every group but execution has a height");

        let current = *height.borrow_and_update();
        let GroupHeight::Ready(current) = current else {
            return Err(self.refuse(group, current));
        };
        if current >= floor {
            self.count(group, "served_without_wait", "");
            return Ok(());
        }
        if floor - current > self.max_lag {
            return Err(self.refuse_floor(group, "behind_max_lag", floor, current));
        }

        let budget = self.wait_budget(headers);
        let start = std::time::Instant::now();
        let waited = tokio::time::timeout(
            budget,
            height.wait_for(|height| !matches!(height, GroupHeight::Ready(h) if *h < floor)),
        )
        .await
        .ok()
        .and_then(|reached| reached.ok().map(|height| *height));
        if let Some(metrics) = &self.metrics {
            metrics
                .wait_seconds
                .with_label_values(&[group.as_str()])
                .observe(start.elapsed().as_secs_f64());
        }

        match waited {
            Some(GroupHeight::Ready(_)) => {
                self.count(group, "served_after_wait", "");
                Ok(())
            }
            Some(other) => Err(self.refuse(group, other)),
            None => match *height.borrow() {
                // Published between the timeout and this read.
                GroupHeight::Ready(last) if last >= floor => {
                    self.count(group, "served_after_wait", "");
                    Ok(())
                }
                GroupHeight::Ready(last) => Err(self.refuse_floor(group, "timed_out", floor, last)),
                other => Err(self.refuse(group, other)),
            },
        }
    }

    /// How long a request with `headers` may wait: `wait_timeout`, cut to end
    /// [`DEADLINE_MARGIN`] before the client's and the server's deadlines.
    fn wait_budget(&self, headers: &HeaderMap) -> Duration {
        [grpc_timeout(headers), self.server_timeout]
            .into_iter()
            .flatten()
            .map(|deadline| deadline.saturating_sub(DEADLINE_MARGIN))
            .fold(self.wait_timeout, Duration::min)
    }

    fn refuse(&self, group: MethodGroup, height: GroupHeight) -> RpcError {
        let (outcome, cause) = match height {
            GroupHeight::Ready(_) => unreachable!("a ready group is not refused for its state"),
            GroupHeight::NotReady(cause) => ("not_ready", cause.as_str()),
            GroupHeight::NotServedHere(cause) => ("not_served_here", cause.as_str()),
        };
        self.count(group, outcome, cause);
        height
            .refusal(group)
            .expect("a group that is not ready has a refusal")
    }

    fn refuse_floor(&self, group: MethodGroup, outcome: &str, floor: u64, height: u64) -> RpcError {
        self.count(group, outcome, "");
        if let Some(metrics) = &self.metrics {
            metrics
                .refusal_gap_checkpoints
                .with_label_values(&[group.as_str()])
                .observe((floor - height) as f64);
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

/// The client's `grpc-timeout`, `None` when it sent none or one that does not parse (which
/// `GrpcTimeout` also ignores).
fn grpc_timeout(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("grpc-timeout")?.to_str().ok()?;
    let unit_at = value.len().checked_sub(1)?;
    let (amount, unit) = value.split_at(unit_at);
    // The gRPC spec allows at most 8 digits, which also keeps the conversions below in range.
    if amount.is_empty() || amount.len() > 8 {
        return None;
    }
    let amount: u64 = amount.parse().ok()?;
    Some(match unit {
        "H" => Duration::from_secs(amount * 60 * 60),
        "M" => Duration::from_secs(amount * 60),
        "S" => Duration::from_secs(amount),
        "m" => Duration::from_millis(amount),
        "u" => Duration::from_micros(amount),
        "n" => Duration::from_nanos(amount),
        _ => return None,
    })
}

/// Metrics of the wait layer and the heights it waits on, labeled by method group.
pub struct MonotonicReadMetrics {
    outcomes: IntCounterVec,
    wait_seconds: HistogramVec,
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
                 their cause), and invalid_header.",
                &["group", "outcome", "cause"],
                registry,
            )
            .unwrap(),
            wait_seconds: register_histogram_vec_with_registry!(
                "rpc_monotonic_read_wait_seconds",
                "Time requests carrying x-sui-min-checkpoint waited for their method group's \
                 height to reach the floor, whether or not it did. Cut off at the wait timeout.",
                &["group"],
                prometheus::exponential_buckets(0.0005, 2.0, 12).unwrap(),
                registry,
            )
            .unwrap(),
            refusal_gap_checkpoints: register_histogram_vec_with_registry!(
                "rpc_monotonic_read_refusal_gap_checkpoints",
                "At each refusal for a floor not reached, how many checkpoints the method \
                 group's height was below the floor.",
                &["group"],
                prometheus::exponential_buckets(1.0, 2.0, 16).unwrap(),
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

    use tower::ServiceExt;
    use tower::service_fn;

    use super::super::GroupHeights;
    use super::super::HeightPublisher;
    use super::super::X_SUI_MIN_CHECKPOINT;
    use super::super::assert_floor_not_reached;
    use super::super::published_heights;
    use super::*;
    use crate::reader::NotReadyCause;

    const GET_CHECKPOINT: &str = "/sui.rpc.v2.LedgerService/GetCheckpoint";
    const LIST_TRANSACTIONS: &str = "/sui.rpc.v2.LedgerService/ListTransactions";
    const EXECUTE: &str = "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction";
    const WAIT: Duration = Duration::from_millis(100);

    fn all_at(height: GroupHeight) -> GroupHeights {
        GroupHeights {
            tip: height,
            history: height,
            live: height,
            streams: height,
            simulation: height,
            non_ledger: height,
        }
    }

    /// Both sides of the heights a test's wait layer reads.
    struct Heights {
        publisher: HeightPublisher,
        published: PublishedHeights,
    }

    impl Heights {
        fn publish(&self, heights: GroupHeights) {
            self.publisher.publish(heights);
        }
    }

    /// Heights with every group at `height`, or not yet published.
    fn heights(has_rpc_indexes: bool, height: Option<u64>) -> Heights {
        let (publisher, published) = published_heights(has_rpc_indexes);
        if let Some(height) = height {
            publisher.publish(all_at(GroupHeight::Ready(height)));
        }
        Heights {
            publisher,
            published,
        }
    }

    /// Calls `path` with `headers` through a wait layer over a service that answers `OK`.
    async fn call(
        heights: &Heights,
        server_timeout: Option<Duration>,
        path: &str,
        headers: &[(&str, &str)],
    ) -> Result<(), tonic::Status> {
        let service =
            MonotonicReadLayer::new(heights.published.clone(), WAIT, 1, server_timeout, None)
                .layer(service_fn(|_request: http::Request<()>| async {
                    Ok::<_, Infallible>(http::Response::new(()))
                }));
        let mut request = http::Request::builder().uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = service.oneshot(request.body(()).unwrap()).await.unwrap();
        match tonic::Status::from_header_map(response.headers()) {
            Some(status) => Err(status),
            None => Ok(()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn request_waits_until_the_height_reaches_its_floor() {
        let heights = heights(true, Some(4));
        let start = tokio::time::Instant::now();
        let mut response = Box::pin(call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "5")],
        ));
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .expect_err("held while the height is below the floor");
        heights.publish(all_at(GroupHeight::Ready(5)));
        response.await.unwrap();
        // Woken by the publish, not admitted by the check after its wait ran out.
        assert_eq!(start.elapsed(), Duration::from_millis(50));
    }

    #[tokio::test(start_paused = true)]
    async fn floor_not_reached_in_time_is_refused_as_retryable() {
        let heights = heights(true, Some(4));
        let start = tokio::time::Instant::now();
        let status = call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "5")],
        )
        .await
        .unwrap_err();
        assert_floor_not_reached(&status, 5, 5);
        assert_eq!(start.elapsed(), WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_ends_before_the_client_and_server_deadlines() {
        let heights = heights(true, Some(4));

        let start = tokio::time::Instant::now();
        let status = call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "5"), ("grpc-timeout", "30m")],
        )
        .await
        .unwrap_err();
        assert_floor_not_reached(&status, 5, 5);
        assert_eq!(start.elapsed(), Duration::from_millis(20));

        let start = tokio::time::Instant::now();
        let status = call(
            &heights,
            Some(Duration::from_millis(40)),
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "5")],
        )
        .await
        .unwrap_err();
        assert_floor_not_reached(&status, 5, 5);
        assert_eq!(start.elapsed(), Duration::from_millis(30));
    }

    #[tokio::test(start_paused = true)]
    async fn height_more_than_max_lag_below_the_floor_is_refused_at_once() {
        let heights = heights(true, Some(4));
        let start = tokio::time::Instant::now();
        let status = call(
            &heights,
            None,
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
        let heights = heights(true, Some(4));
        for floor in ["0", "4"] {
            call(
                &heights,
                None,
                GET_CHECKPOINT,
                &[(X_SUI_MIN_CHECKPOINT, floor)],
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn group_that_is_not_ready_refuses_at_once() {
        // Nothing published yet.
        let heights = heights(true, None);
        let status = call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "0")],
        )
        .await
        .unwrap_err();
        crate::reader::assert_refusal(
            status_to_error(status),
            tonic::Code::Unavailable,
            crate::ErrorReason::NotReady,
            "starting",
        );

        let mut published = all_at(GroupHeight::Ready(10));
        published.history = GroupHeight::NotReady(NotReadyCause::HistoryCatchingUp);
        heights.publish(published);
        let status = call(
            &heights,
            None,
            LIST_TRANSACTIONS,
            &[(X_SUI_MIN_CHECKPOINT, "0")],
        )
        .await
        .unwrap_err();
        crate::reader::assert_refusal(
            status_to_error(status),
            tonic::Code::Unavailable,
            crate::ErrorReason::NotReady,
            "history_catching_up",
        );
        call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "10")],
        )
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn node_without_indexes_refuses_index_backed_methods() {
        let heights = heights(false, Some(4));
        let status = call(
            &heights,
            None,
            LIST_TRANSACTIONS,
            &[(X_SUI_MIN_CHECKPOINT, "0")],
        )
        .await
        .unwrap_err();
        crate::reader::assert_not_served_here(
            status_to_error(status),
            NotServedHereCause::NoRpcIndexes,
        );
        call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "4")],
        )
        .await
        .unwrap();
        // Without the header, nothing changes.
        call(&heights, None, LIST_TRANSACTIONS, &[]).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn requests_that_do_not_wait_pass_through() {
        // Nothing published, so any request that waited would be refused.
        let heights = heights(true, None);
        // Without the header.
        call(&heights, None, GET_CHECKPOINT, &[]).await.unwrap();
        // Execution, even far behind the floor.
        call(&heights, None, EXECUTE, &[(X_SUI_MIN_CHECKPOINT, "1000")])
            .await
            .unwrap();
        // Methods outside the table.
        call(
            &heights,
            None,
            "/grpc.health.v1.Health/Check",
            &[(X_SUI_MIN_CHECKPOINT, "1000")],
        )
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn malformed_header_is_invalid_argument() {
        let heights = heights(true, Some(4));
        let status = call(
            &heights,
            None,
            GET_CHECKPOINT,
            &[(X_SUI_MIN_CHECKPOINT, "latest")],
        )
        .await
        .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn grpc_timeout_units() {
        let parse = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("grpc-timeout", value.parse().unwrap());
            grpc_timeout(&headers)
        };
        assert_eq!(parse("2H"), Some(Duration::from_secs(7200)));
        assert_eq!(parse("3M"), Some(Duration::from_secs(180)));
        assert_eq!(parse("5S"), Some(Duration::from_secs(5)));
        assert_eq!(parse("50m"), Some(Duration::from_millis(50)));
        assert_eq!(parse("7u"), Some(Duration::from_micros(7)));
        assert_eq!(parse("9n"), Some(Duration::from_nanos(9)));
        for invalid in ["", "m", "5", "5x", "123456789m"] {
            assert_eq!(parse(invalid), None, "{invalid:?}");
        }
    }

    /// The status as the [`RpcError`] it was built from, for the refusal assertions.
    fn status_to_error(status: tonic::Status) -> RpcError {
        use prost::Message;
        let proto = crate::proto::google::rpc::Status::decode(status.details()).unwrap();
        let mut details = crate::ErrorDetails::new();
        for detail in proto.details {
            if let Ok(info) = detail.to_msg::<crate::proto::google::rpc::ErrorInfo>() {
                details = details.with_error_info(info);
            }
        }
        RpcError::new(status.code(), status.message()).with_details(details)
    }
}
