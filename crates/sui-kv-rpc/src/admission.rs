// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Admission: the view of the ledger each request is served at.
//!
//! [`AdmissionLayer`] reads this replica's served watermarks once per request, as it admits the
//! request, and records in the request's extensions, as [`AdmittedView`], the watermark the
//! request is served at: the lowest watermark of the pipelines its method reads (see
//! [`crate::method_pipelines`]). Every handler bounds its answer by that recorded watermark (see
//! [`crate::served_height::ServedHeight::of`]) rather than by the live watermarks, so a refresh
//! that lands while a request is in flight does not change what the request reads.
//!
//! # Monotonic reads across load-balanced replicas
//!
//! Every replica keeps its own view of how far the ledger has been indexed. Behind a load balancer
//! those views differ, so a client whose requests land on different replicas can be served from a
//! view older than one it has already been shown, and sees time run backwards.
//!
//! A client avoids that by stamping the checkpoint it has already observed on each request.
//! [`AdmissionLayer`] holds the request until the height of its method on this replica reaches that
//! checkpoint, admits it at the view that reached it, and answers [`tonic::Code::Unavailable`] if
//! none does within its timeout. A lagging pipeline therefore holds back only the methods that read
//! it. The response to a request it held carries how long in [`MonotonicReadWait`], from which the
//! RPC metrics split the wait out of the request's latency. Requests without the header are
//! admitted at whatever view the replica holds.
//!
//! Every response to a request admitted at a height, answers and handler errors alike, carries
//! that checkpoint in `x-sui-checkpoint-height`, with its epoch and timestamp, whether the
//! request asked for a floor or not; a streamed response carries them in its initial metadata. A
//! client raises its floor to it. A request without the header admitted before the replica has a
//! height gets no height header. The answer to a request that sent the header holds no data
//! above that checkpoint, on an instance with `enable-objects-v2`. Latest and exact-version
//! object reads of a request without the header, and of every request on an instance without
//! `enable-objects-v2`, read the newest rows unbounded, so they can return a version written
//! above it. Refusals by this layer carry no height header: the floor refusal reports the
//! replica's height in its error details.
//!
//! The header is a floor on the view, not a request to read *as of* that checkpoint: an answer may
//! be newer, never older. A path outside the method table waits for every served pipeline, so the
//! guarantee a caller gets does not depend on which method they called.

use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use http::HeaderMap;
use http::HeaderValue;
use sui_rpc::headers::X_SUI_CHECKPOINT_HEIGHT;
use sui_rpc::headers::X_SUI_EPOCH;
use sui_rpc::headers::X_SUI_TIMESTAMP;
use sui_rpc::headers::X_SUI_TIMESTAMP_MS;
use sui_rpc_api::NotReadyCause;
use sui_rpc_api::RpcError;
use sui_rpc_api::monotonic_read::MonotonicReadWait;
use sui_rpc_api::monotonic_read::floor_not_reached;
use sui_rpc_api::monotonic_read::min_checkpoint_from_headers;
use sui_rpc_api::not_ready;
use sui_rpc_api::proto::timestamp_ms_to_proto;
use tokio::sync::watch;
use tonic::Status;
use tower::Layer;
use tower::Service;

use crate::method_pipelines::pipelines_read_by;
use crate::served_watermarks::Pipeline;
use crate::served_watermarks::ServedWatermarks;
use crate::served_watermarks::Watermark;

pub use sui_rpc_api::monotonic_read::X_SUI_MIN_CHECKPOINT;

/// The watermark a request is served at: the lowest watermark of the pipelines its method reads,
/// `None` if the replica had no served watermarks when [`AdmissionLayer`] admitted the request;
/// and whether the request asked for a monotonic read by sending [`X_SUI_MIN_CHECKPOINT`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdmittedView {
    watermark: Option<Watermark>,
    monotonic_read: bool,
}

impl AdmittedView {
    /// The watermark `request` is served at. `Unavailable` / `NOT_READY` (`starting`) if the
    /// replica had none when it admitted the request, and `Internal` for a request that did not
    /// pass through [`AdmissionLayer`].
    pub(crate) fn of<T>(request: &tonic::Request<T>) -> Result<Watermark, RpcError> {
        let admitted = request.extensions().get::<Self>().ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                "request reached its handler without being admitted",
            )
        })?;
        admitted.watermark.ok_or_else(no_served_height_yet)
    }

    /// Whether `request` asked for a monotonic read: it sent [`X_SUI_MIN_CHECKPOINT`], so it was
    /// admitted at a watermark at or above its floor.
    pub(crate) fn is_monotonic_read<T>(request: &tonic::Request<T>) -> bool {
        request
            .extensions()
            .get::<Self>()
            .is_some_and(|admitted| admitted.monotonic_read)
    }
}

/// The refusal before this replica's first served watermarks: `Unavailable` / `NOT_READY`
/// (`starting`), retried on another replica.
fn no_served_height_yet() -> RpcError {
    not_ready(
        NotReadyCause::Starting,
        "this replica has no served height yet; retry, preferably on another replica",
    )
}

/// Admits every request reaching the services below it: holds a request that asks for a monotonic
/// read until this replica can serve it, and records the view each request is served at.
///
/// `watermarks` carries this replica's served watermarks, `None` before it has them. Its owner
/// must publish every change to them; a waiter re-evaluates on each publish.
#[derive(Clone)]
pub(crate) struct AdmissionLayer {
    watermarks: watch::Receiver<Option<ServedWatermarks>>,
    timeout: Duration,
}

impl AdmissionLayer {
    pub(crate) fn new(
        watermarks: watch::Receiver<Option<ServedWatermarks>>,
        timeout: Duration,
    ) -> Self {
        Self {
            watermarks,
            timeout,
        }
    }
}

impl<S> Layer<S> for AdmissionLayer {
    type Service = Admission<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Admission {
            inner,
            watermarks: self.watermarks.clone(),
            timeout: self.timeout,
        }
    }
}

/// See [`AdmissionLayer`].
#[derive(Clone)]
pub(crate) struct Admission<S> {
    inner: S,
    watermarks: watch::Receiver<Option<ServedWatermarks>>,
    timeout: Duration,
}

impl<S, ReqBody, ResBody> Service<http::Request<ReqBody>> for Admission<S>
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
        let mut watermarks = self.watermarks.clone();
        let timeout = self.timeout;
        let pipelines = pipelines_read_by(request.uri().path());

        Box::pin(async move {
            let mut waited = None;
            let admitted = admit(
                &mut watermarks,
                timeout,
                pipelines,
                request.headers(),
                &mut waited,
            )
            .await;
            let mut response = match admitted {
                Ok(admitted) => {
                    request.extensions_mut().insert(admitted);
                    let mut response = ready_inner.call(request).await?;
                    if let Some(watermark) = admitted.watermark {
                        stamp_served_height(response.headers_mut(), watermark);
                    }
                    response
                }
                Err(status) => status.into_http(),
            };
            if let Some(waited) = waited {
                response.extensions_mut().insert(MonotonicReadWait(waited));
            }
            Ok(response)
        })
    }
}

/// Writes `watermark`, the view a request was served at, into its response's `headers`: the
/// checkpoint, its epoch, and its timestamp in milliseconds and in RFC 3339.
fn stamp_served_height(headers: &mut HeaderMap, watermark: Watermark) {
    headers.insert(X_SUI_CHECKPOINT_HEIGHT, watermark.checkpoint.into());
    headers.insert(X_SUI_EPOCH, watermark.epoch.into());
    headers.insert(X_SUI_TIMESTAMP_MS, watermark.timestamp_ms.into());
    headers.insert(
        X_SUI_TIMESTAMP,
        HeaderValue::try_from(timestamp_ms_to_proto(watermark.timestamp_ms).to_string())
            .expect("an RFC 3339 timestamp is a valid header value"),
    );
}

/// The watermark a request with `headers`, whose method reads `pipelines`, is served at. Without
/// a checkpoint to wait for, that is the replica's current watermark for `pipelines`. With one, it
/// is the first published watermark for `pipelines` at or above that checkpoint, waiting up to
/// `timeout` for the replica to reach it, and otherwise the floor refusal the fullnode also sends
/// (`UNAVAILABLE` / `ABOVE_LATEST_AVAILABLE`, `bound` `min_checkpoint`). Before the replica has
/// served watermarks, such a request is refused at once with `UNAVAILABLE` / `NOT_READY`
/// (`starting`), as on the fullnode. Sets `waited` to how long it held the request, if it did.
async fn admit(
    watermarks: &mut watch::Receiver<Option<ServedWatermarks>>,
    timeout: Duration,
    pipelines: &'static [Pipeline],
    headers: &HeaderMap,
    waited: &mut Option<Duration>,
) -> Result<AdmittedView, Status> {
    let watermark_of = |served: &Option<ServedWatermarks>| {
        served.as_ref().map(|served| served.watermark(pipelines))
    };
    let Some(floor) = min_checkpoint_from_headers(headers)? else {
        return Ok(AdmittedView {
            watermark: watermark_of(&watermarks.borrow()),
            monotonic_read: false,
        });
    };
    let admitted_at = |watermark| AdmittedView {
        watermark: Some(watermark),
        monotonic_read: true,
    };

    let Some(current) = watermark_of(&watermarks.borrow_and_update()) else {
        return Err(no_served_height_yet().into());
    };
    if current.checkpoint >= floor {
        return Ok(admitted_at(current));
    }

    let catch_up = async {
        watermarks
            .wait_for(|served| {
                watermark_of(served).is_some_and(|watermark| watermark.checkpoint >= floor)
            })
            .await
            .map(|served| watermark_of(&served))
    };

    let start = tokio::time::Instant::now();
    let caught_up = tokio::time::timeout(timeout, catch_up).await;
    *waited = Some(start.elapsed());
    let reached = match caught_up {
        Ok(Ok(watermark)) => watermark,
        // A publish may land between the timeout and this read.
        Ok(Err(_)) | Err(_) => watermark_of(&watermarks.borrow()),
    };
    match reached {
        Some(watermark) if watermark.checkpoint >= floor => Ok(admitted_at(watermark)),
        watermark => {
            Err(floor_not_reached(floor, watermark.map(|watermark| watermark.checkpoint)).into())
        }
    }
}

#[cfg(test)]
impl crate::KvRpcServer {
    /// `message` as a request admitted at this replica's current watermarks, as
    /// [`AdmissionLayer`] admits a request without [`X_SUI_MIN_CHECKPOINT`] to a method that
    /// reads every pipeline.
    pub(crate) fn admitted_request<T>(&self, message: T) -> tonic::Request<T> {
        self.admitted_request_with(message, false)
    }

    /// [`Self::admitted_request`], for a request that sent [`X_SUI_MIN_CHECKPOINT`], with a floor
    /// the replica's current watermarks already reach, if `monotonic_read`.
    pub(crate) fn admitted_request_with<T>(
        &self,
        message: T,
        monotonic_read: bool,
    ) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request.extensions_mut().insert(AdmittedView {
            watermark: self.cache.borrow().as_ref().map(ServedWatermarks::lowest),
            monotonic_read,
        });
        request
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use sui_kvstore::BitmapSchema;
    use tower::ServiceExt;
    use tower::service_fn;

    use super::*;
    use crate::AlphaFeatures;
    use crate::served_watermarks::ServedPipelines;
    use crate::served_watermarks::testing::served_watermarks;

    const GET_OBJECT: &str = "/sui.rpc.v2.LedgerService/GetObject";
    const LIST_EVENTS: &str = "/sui.rpc.v2.LedgerService/ListEvents";
    const GET_SERVICE_INFO: &str = "/sui.rpc.v2.LedgerService/GetServiceInfo";

    /// A replica's served watermarks, each pipeline at the checkpoint `checkpoint_of` names.
    fn watermarks(checkpoint_of: impl Fn(Pipeline) -> u64) -> Option<ServedWatermarks> {
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        Some(served_watermarks(&served, checkpoint_of))
    }

    /// Every pipeline at `checkpoint` but the event bitmap, which lags at `event_bitmap`.
    fn event_bitmap_lagging(checkpoint: u64, event_bitmap: u64) -> Option<ServedWatermarks> {
        watermarks(|pipeline| {
            if pipeline == Pipeline::EventBitmap {
                event_bitmap
            } else {
                checkpoint
            }
        })
    }

    fn request(path: &str, floor: Option<u64>) -> http::Request<()> {
        let mut request = http::Request::builder().uri(path).body(()).unwrap();
        if let Some(floor) = floor {
            request
                .headers_mut()
                .insert(X_SUI_MIN_CHECKPOINT, floor.into());
        }
        request
    }

    /// An admission layer over `watermarks`, in front of a service that answers with the
    /// checkpoint its request was admitted at.
    fn admission(
        watermarks: watch::Receiver<Option<ServedWatermarks>>,
        timeout: Duration,
    ) -> impl Service<http::Request<()>, Response = http::Response<Option<u64>>, Error = Infallible>
    + Clone {
        AdmissionLayer::new(watermarks, timeout).layer(service_fn(
            |request: http::Request<()>| async move {
                let admitted = request
                    .extensions()
                    .get::<AdmittedView>()
                    .and_then(|admitted| admitted.watermark)
                    .map(|watermark| watermark.checkpoint);
                Ok::<_, Infallible>(http::Response::new(admitted))
            },
        ))
    }

    /// A lagging pipeline holds back only the methods that read it, and every request, with the
    /// header or without, is served at the height of its own method, which its response carries
    /// in `x-sui-checkpoint-height`. A held request carries the height that reached its floor.
    #[tokio::test(start_paused = true)]
    async fn lagging_pipeline_holds_back_only_the_methods_that_read_it() {
        let (publish, served) = watch::channel(event_bitmap_lagging(9, 4));
        let admission = admission(served, Duration::from_secs(5));
        let admitted_at = |path, floor| {
            let admission = admission.clone();
            async move {
                let response = admission.oneshot(request(path, floor)).await.unwrap();
                assert_eq!(response.extensions().get::<MonotonicReadWait>(), None);
                assert_eq!(
                    response.headers()[X_SUI_CHECKPOINT_HEIGHT],
                    HeaderValue::from(response.body().unwrap())
                );
                *response.body()
            }
        };

        assert_eq!(admitted_at(GET_OBJECT, Some(9)).await, Some(9));
        assert_eq!(admitted_at(GET_OBJECT, None).await, Some(9));
        assert_eq!(admitted_at(LIST_EVENTS, None).await, Some(4));
        assert_eq!(admitted_at(GET_SERVICE_INFO, None).await, Some(4));

        let mut response = Box::pin(admission.clone().oneshot(request(LIST_EVENTS, Some(9))));
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .expect_err("held while the event bitmap is below the floor");
        // Publishes that do not bring the event bitmap to the floor leave it held.
        publish.send_replace(event_bitmap_lagging(12, 8));
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .expect_err("held while the event bitmap is below the floor");
        publish.send_replace(event_bitmap_lagging(12, 9));
        let response = response.await.unwrap();
        assert_eq!(*response.body(), Some(9));
        assert_eq!(
            response.headers()[X_SUI_CHECKPOINT_HEIGHT],
            HeaderValue::from(9u64)
        );
        assert_eq!(
            response.extensions().get::<MonotonicReadWait>(),
            Some(&MonotonicReadWait(Duration::from_millis(100)))
        );
    }

    /// A request is admitted as a monotonic read exactly when it sends [`X_SUI_MIN_CHECKPOINT`],
    /// a floor of 0 included, so its handler bounds every read by its served height.
    #[tokio::test(start_paused = true)]
    async fn only_requests_with_a_floor_are_monotonic_reads() {
        let (_publish, served) = watch::channel(event_bitmap_lagging(9, 4));
        let admission = AdmissionLayer::new(served, Duration::from_secs(5)).layer(service_fn(
            |request: http::Request<()>| async move {
                let monotonic_read = request
                    .extensions()
                    .get::<AdmittedView>()
                    .map(|admitted| admitted.monotonic_read);
                Ok::<_, Infallible>(http::Response::new(monotonic_read))
            },
        ));
        for (floor, expected) in [(None, false), (Some(0), true), (Some(9), true)] {
            let response = admission
                .clone()
                .oneshot(request(GET_OBJECT, floor))
                .await
                .unwrap();
            assert_eq!(*response.body(), Some(expected), "floor {floor:?}");
        }
    }

    /// The refusal of a request to `path` with floor `floor` by a replica whose served watermarks
    /// are `served`: its code, its one `ErrorInfo`, and how long the request was held.
    async fn refusal(
        served: Option<ServedWatermarks>,
        path: &str,
        floor: u64,
    ) -> (
        tonic::Code,
        sui_rpc::proto::google::rpc::ErrorInfo,
        Option<MonotonicReadWait>,
    ) {
        use prost::Message;
        use sui_rpc::proto::google::rpc::ErrorInfo;

        let (_publish, served) = watch::channel(served);
        let response = admission(served, Duration::from_millis(100))
            .oneshot(request(path, Some(floor)))
            .await
            .unwrap();

        let status = Status::from_header_map(response.headers()).expect("a refusal");
        let details = sui_rpc::proto::google::rpc::Status::decode(status.details()).unwrap();
        let [error_info] = details
            .details
            .iter()
            .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
            .collect::<Vec<_>>()
            .try_into()
            .expect("exactly one ErrorInfo");
        let waited = response.extensions().get::<MonotonicReadWait>().copied();
        (status.code(), error_info, waited)
    }

    /// A floor the method's pipelines do not reach in time gets the same structured refusal as on
    /// the fullnode, so one client retry policy covers both servers. The refusal reports the
    /// method's own height.
    #[tokio::test(start_paused = true)]
    async fn floor_not_reached_is_refused_with_its_error_info() {
        let (code, error_info, waited) = refusal(event_bitmap_lagging(9, 4), LIST_EVENTS, 9).await;
        assert_eq!(code, tonic::Code::Unavailable);
        assert_eq!(waited, Some(MonotonicReadWait(Duration::from_millis(100))));
        assert_eq!(error_info.reason, "ABOVE_LATEST_AVAILABLE");
        assert_eq!(error_info.domain, "sui.io");
        assert_eq!(
            error_info.metadata,
            [
                ("bound".to_owned(), "min_checkpoint".to_owned()),
                ("requestedCheckpoint".to_owned(), "9".to_owned()),
                ("firstUnavailableCheckpoint".to_owned(), "5".to_owned()),
            ]
            .into()
        );
    }

    /// Before its first served watermarks, a replica refuses a floor at once as not ready, as the
    /// fullnode does before it first publishes its heights.
    #[tokio::test(start_paused = true)]
    async fn floor_before_the_first_served_height_is_not_ready() {
        let start = tokio::time::Instant::now();
        let (code, error_info, waited) = refusal(None, GET_OBJECT, 0).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert_eq!(waited, None);
        assert_eq!(code, tonic::Code::Unavailable);
        assert_eq!(error_info.reason, "NOT_READY");
        assert_eq!(
            error_info.metadata,
            [("cause".to_owned(), "starting".to_owned())].into()
        );
    }
}
