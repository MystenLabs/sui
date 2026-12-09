// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Admission: the view of the ledger each request is served at.
//!
//! [`AdmissionLayer`] reads this replica's cached service info once per request, as it admits the
//! request, and records it in the request's extensions as [`AdmittedServiceInfo`]. Every handler
//! bounds its answer by that recorded view (see [`crate::served_height::ServedHeight::of`]) rather
//! than by the live cache, so a refresh that lands while a request is in flight does not change
//! what the request reads.
//!
//! # Monotonic reads across load-balanced replicas
//!
//! Every replica keeps its own view of how far the ledger has been indexed. Behind a load balancer
//! those views differ, so a client whose requests land on different replicas can be served from a
//! view older than one it has already been shown, and sees time run backwards.
//!
//! A client avoids that by stamping the checkpoint it has already observed on each request.
//! [`AdmissionLayer`] holds the request until this replica's view reaches that checkpoint, admits it
//! at the view that reached it, and answers [`tonic::Code::Unavailable`] if none does within its
//! timeout. The response to a request it held carries how long in [`MonotonicReadWait`], from which
//! the RPC metrics split the wait out of the request's latency. Requests without the header are
//! admitted at whatever view the replica holds, so clients that do not need monotonic reads are
//! unaffected.
//!
//! The header is a floor on the view, not a request to read *as of* that checkpoint: an answer may
//! be newer, never older. The layer applies it to every method rather than only those whose answer
//! is bounded by the watermark, so the guarantee a caller gets does not depend on which method they
//! called.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use http::HeaderMap;
use sui_rpc::proto::sui::rpc::v2::GetServiceInfoResponse;
use sui_rpc_api::RpcError;
use sui_rpc_api::monotonic_read::MonotonicReadWait;
use sui_rpc_api::monotonic_read::floor_not_reached;
use sui_rpc_api::monotonic_read::min_checkpoint_from_headers;
use tokio::sync::watch;
use tonic::Status;
use tower::Layer;
use tower::Service;

pub use sui_rpc_api::monotonic_read::X_SUI_MIN_CHECKPOINT;

/// The view of the ledger a request is served at: this replica's cached service info when
/// [`AdmissionLayer`] admitted the request, `None` if the replica had none yet.
#[derive(Clone, Debug)]
pub(crate) struct AdmittedServiceInfo(Option<Arc<GetServiceInfoResponse>>);

impl AdmittedServiceInfo {
    /// The service info `request` is served at, `None` if the replica had none when it admitted
    /// the request. `Internal` for a request that did not pass through [`AdmissionLayer`].
    pub(crate) fn of<T>(
        request: &tonic::Request<T>,
    ) -> Result<Option<&GetServiceInfoResponse>, RpcError> {
        request
            .extensions()
            .get::<Self>()
            .map(|admitted| admitted.0.as_deref())
            .ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    "request reached its handler without being admitted",
                )
            })
    }
}

/// Admits every request reaching the services below it: holds a request that asks for a monotonic
/// read until this replica can serve it, and records the view each request is served at.
///
/// `service_info` carries this replica's view of the ledger, `None` before it has one, and its
/// `checkpoint_height` is the highest checkpoint the replica can serve. Its owner must publish
/// every change to that view; a waiter re-evaluates on each publish.
#[derive(Clone)]
pub(crate) struct AdmissionLayer {
    service_info: watch::Receiver<Option<Arc<GetServiceInfoResponse>>>,
    timeout: Duration,
}

impl AdmissionLayer {
    pub(crate) fn new(
        service_info: watch::Receiver<Option<Arc<GetServiceInfoResponse>>>,
        timeout: Duration,
    ) -> Self {
        Self {
            service_info,
            timeout,
        }
    }
}

impl<S> Layer<S> for AdmissionLayer {
    type Service = Admission<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Admission {
            inner,
            service_info: self.service_info.clone(),
            timeout: self.timeout,
        }
    }
}

/// See [`AdmissionLayer`].
#[derive(Clone)]
pub(crate) struct Admission<S> {
    inner: S,
    service_info: watch::Receiver<Option<Arc<GetServiceInfoResponse>>>,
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
        let mut service_info = self.service_info.clone();
        let timeout = self.timeout;

        Box::pin(async move {
            let mut waited = None;
            let mut response =
                match admit(&mut service_info, timeout, request.headers(), &mut waited).await {
                    Ok(admitted) => {
                        request.extensions_mut().insert(admitted);
                        ready_inner.call(request).await?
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

/// The view a request with `headers` is served at. Without a checkpoint to wait for, that is the
/// replica's current view. With one, it is the first view at or above that checkpoint, waiting up
/// to `timeout` for the replica to reach it, and otherwise the floor refusal the fullnode also
/// sends (`UNAVAILABLE` / `ABOVE_LATEST_AVAILABLE`, `bound` `min_checkpoint`). Before the replica
/// has a served height, such a request is refused at once with `UNAVAILABLE` / `NOT_READY`
/// (`starting`), as on the fullnode. Sets `waited` to how long it held the request, if it did.
async fn admit(
    service_info: &mut watch::Receiver<Option<Arc<GetServiceInfoResponse>>>,
    timeout: Duration,
    headers: &HeaderMap,
    waited: &mut Option<Duration>,
) -> Result<AdmittedServiceInfo, Status> {
    let Some(checkpoint) = min_checkpoint_from_headers(headers)? else {
        return Ok(AdmittedServiceInfo(service_info.borrow().clone()));
    };

    let current = service_info.borrow_and_update().clone();
    let Some(height) = current.as_ref().and_then(|info| info.checkpoint_height) else {
        return Err(crate::served_height::no_served_height_yet().into());
    };
    if height >= checkpoint {
        return Ok(AdmittedServiceInfo(current));
    }

    let catch_up = async {
        service_info
            .wait_for(|info| {
                info.as_ref()
                    .and_then(|info| info.checkpoint_height)
                    .is_some_and(|height| height >= checkpoint)
            })
            .await
            .map(|info| info.clone())
    };

    let start = tokio::time::Instant::now();
    let caught_up = tokio::time::timeout(timeout, catch_up).await;
    *waited = Some(start.elapsed());
    match caught_up {
        Ok(Ok(info)) => Ok(AdmittedServiceInfo(info)),
        Ok(Err(_)) | Err(_) => {
            let info = service_info.borrow().clone();
            let height = info.as_ref().and_then(|info| info.checkpoint_height);
            match height {
                // Published between the timeout and this read.
                Some(height) if height >= checkpoint => Ok(AdmittedServiceInfo(info)),
                _ => Err(floor_not_reached(checkpoint, height).into()),
            }
        }
    }
}

#[cfg(test)]
impl crate::KvRpcServer {
    /// `message` as a request admitted at this replica's current view, as [`AdmissionLayer`]
    /// admits a request without [`X_SUI_MIN_CHECKPOINT`].
    pub(crate) fn admitted_request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request
            .extensions_mut()
            .insert(AdmittedServiceInfo(self.cache.borrow().clone()));
        request
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use tower::ServiceExt;
    use tower::service_fn;

    use super::*;

    fn info_at(checkpoint: u64) -> Option<Arc<GetServiceInfoResponse>> {
        let mut info = GetServiceInfoResponse::default();
        info.checkpoint_height = Some(checkpoint);
        Some(Arc::new(info))
    }

    #[tokio::test(start_paused = true)]
    async fn monotonic_read_is_admitted_at_the_height_that_reached_its_floor() {
        let (publish, service_info) = watch::channel(info_at(4));
        // Answers with the checkpoint height its request was admitted at.
        let admission = AdmissionLayer::new(service_info, Duration::from_secs(5)).layer(
            service_fn(|request: http::Request<()>| async move {
                let admitted = request
                    .extensions()
                    .get::<AdmittedServiceInfo>()
                    .and_then(|admitted| admitted.0.as_deref())
                    .and_then(|info| info.checkpoint_height);
                Ok::<_, Infallible>(http::Response::new(admitted))
            }),
        );
        let request = |floor: u64| {
            let mut request = http::Request::new(());
            request
                .headers_mut()
                .insert(X_SUI_MIN_CHECKPOINT, floor.into());
            request
        };

        // At or below the replica's height: admitted at once, not held.
        let response = admission.clone().oneshot(request(4)).await.unwrap();
        assert_eq!(*response.body(), Some(4));
        assert_eq!(response.extensions().get::<MonotonicReadWait>(), None);

        let mut response = Box::pin(admission.oneshot(request(5)));
        tokio::time::timeout(Duration::from_millis(50), &mut response)
            .await
            .expect_err("held while the replica is below the floor");
        publish.send_replace(info_at(5));
        let response = response.await.unwrap();
        assert_eq!(*response.body(), Some(5));
        assert_eq!(
            response.extensions().get::<MonotonicReadWait>(),
            Some(&MonotonicReadWait(Duration::from_millis(50)))
        );
    }

    /// The refusal of a request with floor `floor` by a replica whose service info is
    /// `service_info`: its code, its one `ErrorInfo`, and how long the request was held.
    async fn refusal(
        service_info: Option<Arc<GetServiceInfoResponse>>,
        floor: u64,
    ) -> (
        tonic::Code,
        sui_rpc::proto::google::rpc::ErrorInfo,
        Option<MonotonicReadWait>,
    ) {
        use prost::Message;
        use sui_rpc::proto::google::rpc::ErrorInfo;

        let (_publish, service_info) = watch::channel(service_info);
        let admission = AdmissionLayer::new(service_info, Duration::from_millis(100)).layer(
            service_fn(|_request: http::Request<()>| async {
                Ok::<_, Infallible>(http::Response::new(()))
            }),
        );
        let mut request = http::Request::new(());
        request
            .headers_mut()
            .insert(X_SUI_MIN_CHECKPOINT, floor.into());
        let response = admission.oneshot(request).await.unwrap();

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

    /// A floor the replica does not reach in time gets the same structured refusal as on the
    /// fullnode, so one client retry policy covers both servers.
    #[tokio::test(start_paused = true)]
    async fn floor_not_reached_is_refused_with_its_error_info() {
        let (code, error_info, waited) = refusal(info_at(4), 9).await;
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

    /// Before its first served height, a replica refuses a floor at once as not ready, as the
    /// fullnode does before it first publishes its heights.
    #[tokio::test(start_paused = true)]
    async fn floor_before_the_first_served_height_is_not_ready() {
        let start = tokio::time::Instant::now();
        let (code, error_info, waited) = refusal(None, 0).await;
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
