// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! v2 `SubscriptionService`: filtered, real-time streams of checkpoints,
//! transactions, and events.
//!
//! Each Subscribe API pairs with the LedgerService List API of the same name:
//! requests take the same DNF filter message and responses use identical cursor
//! semantics, so clients can replay subscription gaps with the paired List API.
//!
//! A subscription behaves like an unbounded ascending scan. Every transaction
//! and event frame carries a `watermark`; its payload is optional. Every
//! checkpoint frame carries a scalar `cursor`; its checkpoint payload is
//! optional, and progress-only checkpoint frames occur only on filtered
//! streams. At non-genesis entry, transaction and event streams and filtered
//! checkpoint streams begin with a progress-only frame establishing the safe
//! position immediately before entry. Unfiltered checkpoint streams begin with
//! a checkpoint payload. Further progress-only frames are emitted when a stream
//! advances a configured number of checkpoints without a matching item (see
//! `RpcConfig::subscription_watermark_interval`). Streams have no successful
//! end: when the subscription service terminates a subscriber it ends the
//! stream with a gRPC status (`RESOURCE_EXHAUSTED` when a stream falls behind,
//! `ABORTED` for source gaps or lag, `UNAVAILABLE` on shutdown), and the client
//! reconnects and backfills via List.

use std::collections::VecDeque;
use std::marker::PhantomData;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures::Stream;
use mysten_common::ZipDebugEqIteratorExt;
use prost::Message as _;
use sui_inverted_index::BitmapQuery;
use sui_inverted_index::ScanDirection;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::merge::Merge;
use sui_rpc::proto::sui::rpc::v2::Checkpoint;
use sui_rpc::proto::sui::rpc::v2::Event as ProtoEvent;
use sui_rpc::proto::sui::rpc::v2::EventFilter;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::ObjectSet as ProtoObjectSet;
use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsRequest;
use sui_rpc::proto::sui::rpc::v2::SubscribeEventsRequest;
use sui_rpc::proto::sui::rpc::v2::SubscribeTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::TransactionFilter;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc::proto::sui::rpc::v2::subscription_service_server::SERVICE_NAME as SUBSCRIPTION_SERVICE_NAME;
use sui_types::balance_change::derive_balance_changes_2;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::full_checkpoint_content::LocallyExecutedTransaction;
use tonic::codec::Codec;
use tonic::codec::CompressionEncoding;
use tonic::codec::EnabledCompressionEncodings;
use tonic::codec::EncodeBuf;
use tonic::codec::Encoder;
use tonic::codegen::Body;
use tonic::codegen::BoxFuture;
use tonic::codegen::BoxStream;
use tonic::codegen::StdError;
use tonic_prost::ProstDecoder;

use crate::RpcError;
use crate::RpcService;
use crate::grpc::v2::render::RenderContext;
use crate::grpc::v2::subscription_render_cache::MaskGuard;
use crate::grpc::v2::subscription_render_cache::RenderItem;
use crate::ledger_history::cursor::LedgerPoint;
use crate::ledger_history::cursor::Position;
use crate::ledger_history::filter::event_filter_to_query;
use crate::ledger_history::filter::transaction_filter_to_query;
use crate::ledger_history::query_options::QueryOptions;
use crate::ledger_history::watermark::advance_covered_bound_before_checkpoint;
use crate::ledger_history::watermark::boundary_watermark;
use crate::ledger_history::watermark::item_watermark;
use crate::ledger_history::watermark::merge_covered_checkpoint_bound;
use crate::metrics::SubscriptionFrameKind;
use crate::metrics::SubscriptionStreamMetrics;
use crate::read_mask_defaults;
use crate::subscription::ExecutedTransactionMatches;
use crate::subscription::PER_TX_SUBSCRIPTION_CHANNEL_SIZE;
use crate::subscription::SubscriptionCheckpoint;
use crate::subscription::SubscriptionKind;
use crate::subscription::SubscriptionReceiver;
use crate::subscription::SubscriptionRegistrationError;
use crate::subscription::SubscriptionSpec;
use crate::subscription::SubscriptionTerminationReason;
use crate::subscription::SubscriptionTip;
use crate::subscription::SubscriptionUpdate;

const SUBSCRIBE_CHECKPOINTS_PATH: &str = "/sui.rpc.v2.SubscriptionService/SubscribeCheckpoints";
const SUBSCRIBE_TRANSACTIONS_PATH: &str = "/sui.rpc.v2.SubscriptionService/SubscribeTransactions";
const SUBSCRIBE_EVENTS_PATH: &str = "/sui.rpc.v2.SubscriptionService/SubscribeEvents";

/// Maximum synchronous poll time a subscription stream may accumulate in one
/// burst before exhausting its Tokio coop budget so dispatch tasks, shards,
/// and lighter streams are not starved on a saturated RPC runtime.
const RENDER_YIELD_BUDGET: Duration = Duration::from_micros(500);

/// Exhausts any remaining Tokio cooperative budget for the current task poll
/// and yields once, so the `Pending` persists across same-turn re-polls (such
/// as `tonic`'s `EncodedBytes` buffer flush followed by `hyper`'s
/// `PipeToSendStream` loop).
async fn exhaust_coop_budget() {
    // Bounded by `u8::MAX` (Tokio's internal `Budget` width) so unconstrained
    // contexts cannot spin forever.
    for _ in 0..u8::MAX {
        if !tokio::task::coop::has_budget_remaining() {
            break;
        }
        tokio::task::coop::consume_budget().await;
    }
    tokio::task::coop::consume_budget().await;
}

/// Wraps a subscription response stream to record downstream yield-wait
/// latency and cooperatively yield to the Tokio runtime once a synchronous
/// burst exceeds [`RENDER_YIELD_BUDGET`].
fn cooperative<T: Send + 'static>(
    inner: impl Stream<Item = Result<T, tonic::Status>> + Send + 'static,
    stream_metrics: SubscriptionStreamMetrics,
) -> BoxStream<T> {
    cooperative_with_budget(inner, stream_metrics, RENDER_YIELD_BUDGET)
}

fn cooperative_with_budget<T: Send + 'static>(
    inner: impl Stream<Item = Result<T, tonic::Status>> + Send + 'static,
    stream_metrics: SubscriptionStreamMetrics,
    budget: Duration,
) -> BoxStream<T> {
    Box::pin(async_stream::stream! {
        let mut inner = std::pin::pin!(inner);
        let mut spent = Duration::ZERO;
        loop {
            let next = std::future::poll_fn(|cx| {
                let poll_started = Instant::now();
                match inner.as_mut().poll_next(cx) {
                    Poll::Ready(item) => {
                        spent += poll_started.elapsed();
                        Poll::Ready(item)
                    }
                    Poll::Pending => {
                        spent = Duration::ZERO;
                        Poll::Pending
                    }
                }
            })
            .await;

            let Some(item) = next else {
                break;
            };
            let yielded_at = Instant::now();
            yield item;
            stream_metrics.observe_yield_wait(yielded_at.elapsed());
            if spent >= budget {
                spent = Duration::ZERO;
                exhaust_coop_budget().await;
            }
        }
    })
}

/// Wire-compatible mirror of `SubscribeCheckpointsResponse` whose `checkpoint`
/// field carries pre-encoded `Checkpoint` protobuf bytes so identical renders
/// skip per-subscriber proto cloning and encoding.
#[derive(prost::Message)]
struct EncodedCheckpointsResponse {
    #[prost(uint64, optional, tag = "1")]
    cursor: Option<u64>,
    #[prost(bytes = "bytes", optional, tag = "2")]
    checkpoint: Option<Bytes>,
}

/// Wire-compatible mirror of `SubscribeTransactionsResponse` and
/// `SubscribeEventsResponse`, both of which carry an optional embedded message
/// in field 1 (`transaction` or `event`) and a per-subscriber `Watermark` in
/// field 2.
#[derive(prost::Message)]
struct EncodedItemResponse {
    #[prost(bytes = "bytes", optional, tag = "1")]
    payload: Option<Bytes>,
    #[prost(message, optional, tag = "2")]
    watermark: Option<Watermark>,
}

/// Prost codec that reserves the full encoded message size up front so large
/// pre-encoded payloads copy into tonic's send buffer without reallocating.
struct PreEncodedCodec<E, D> {
    _marker: PhantomData<(E, D)>,
}

impl<E, D> Default for PreEncodedCodec<E, D> {
    fn default() -> Self {
        Self {
            _marker: PhantomData,
        }
    }
}

struct PreEncodedEncoder<E> {
    _marker: PhantomData<E>,
}

impl<E: prost::Message + Send + 'static> Encoder for PreEncodedEncoder<E> {
    type Item = E;
    type Error = tonic::Status;

    fn encode(&mut self, item: Self::Item, buf: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        buf.reserve(item.encoded_len());
        item.encode(buf)
            .expect("EncodeBuf grows to fit reserved capacity");
        Ok(())
    }
}

impl<E, D> Codec for PreEncodedCodec<E, D>
where
    E: prost::Message + Send + 'static,
    D: prost::Message + Default + Send + 'static,
{
    type Encode = E;
    type Decode = D;
    type Encoder = PreEncodedEncoder<E>;
    type Decoder = ProstDecoder<D>;

    fn encoder(&mut self) -> Self::Encoder {
        PreEncodedEncoder {
            _marker: PhantomData,
        }
    }

    fn decoder(&mut self) -> Self::Decoder {
        ProstDecoder::default()
    }
}

/// Tonic gRPC server for `sui.rpc.v2.SubscriptionService` that streams
/// pre-encoded frames so identical payloads render and protobuf-encode once
/// across subscribers sharing a read mask.
#[derive(Clone)]
pub(crate) struct SubscriptionServiceServer {
    inner: Arc<RpcService>,
    send_compression_encodings: EnabledCompressionEncodings,
}

impl SubscriptionServiceServer {
    pub(crate) fn new(inner: RpcService) -> Self {
        Self {
            inner: Arc::new(inner),
            send_compression_encodings: EnabledCompressionEncodings::default(),
        }
    }

    /// Compress responses with the given encoding when the client advertises it.
    #[must_use]
    pub(crate) fn send_compressed(mut self, encoding: CompressionEncoding) -> Self {
        self.send_compression_encodings.enable(encoding);
        self
    }
}

impl tonic::server::NamedService for SubscriptionServiceServer {
    const NAME: &'static str = SUBSCRIPTION_SERVICE_NAME;
}

impl<B> tonic::codegen::Service<http::Request<B>> for SubscriptionServiceServer
where
    B: Body + Send + 'static,
    B::Error: Into<StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let send_compression_encodings = self.send_compression_encodings;
        match req.uri().path() {
            SUBSCRIBE_CHECKPOINTS_PATH => {
                let inner = Arc::clone(&self.inner);
                Box::pin(async move {
                    let svc = tower::service_fn(
                        |request: tonic::Request<SubscribeCheckpointsRequest>| {
                            inner.subscribe_checkpoints(request)
                        },
                    );
                    let mut grpc = tonic::server::Grpc::new(PreEncodedCodec::default())
                        .apply_compression_config(
                            EnabledCompressionEncodings::default(),
                            send_compression_encodings,
                        );
                    Ok(grpc.server_streaming(svc, req).await)
                })
            }
            SUBSCRIBE_TRANSACTIONS_PATH => {
                let inner = Arc::clone(&self.inner);
                Box::pin(async move {
                    let svc = tower::service_fn(
                        |request: tonic::Request<SubscribeTransactionsRequest>| {
                            inner.subscribe_transactions(request)
                        },
                    );
                    let mut grpc = tonic::server::Grpc::new(PreEncodedCodec::default())
                        .apply_compression_config(
                            EnabledCompressionEncodings::default(),
                            send_compression_encodings,
                        );
                    Ok(grpc.server_streaming(svc, req).await)
                })
            }
            SUBSCRIBE_EVENTS_PATH => {
                let inner = Arc::clone(&self.inner);
                Box::pin(async move {
                    let svc =
                        tower::service_fn(|request: tonic::Request<SubscribeEventsRequest>| {
                            inner.subscribe_events(request)
                        });
                    let mut grpc = tonic::server::Grpc::new(PreEncodedCodec::default())
                        .apply_compression_config(
                            EnabledCompressionEncodings::default(),
                            send_compression_encodings,
                        );
                    Ok(grpc.server_streaming(svc, req).await)
                })
            }
            _ => Box::pin(async { Ok(tonic::Status::unimplemented("").into_http()) }),
        }
    }
}

impl RpcService {
    async fn subscribe_checkpoints(
        &self,
        request: tonic::Request<SubscribeCheckpointsRequest>,
    ) -> Result<tonic::Response<BoxStream<EncodedCheckpointsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let read_mask = read_mask_defaults::validate_read_mask::<Checkpoint>(
            request.read_mask,
            read_mask_defaults::CHECKPOINT,
        )?;
        let query = compile_transaction_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics, mask_guard) = register(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Checkpoints,
                query,
            },
            &read_mask,
        )
        .await?;

        let service = if self.validator_role {
            self.with_live_reader_active()
        } else {
            self.clone()
        };
        let yield_metrics = stream_metrics.clone();
        let response = cooperative(
            async_stream::stream! {
                let status = loop {
                    let update = match receiver.recv().await {
                        Ok(update) => update,
                        Err(reason) => break termination_status(reason),
                    };
                    let (frame, frame_kind) = match update {
                        SubscriptionUpdate::Matched(matched) => {
                            let cp = matched.checkpoint.summary().sequence_number;
                            let checkpoint = mask_guard
                                .get_or_render(cp, RenderItem::Checkpoint, || {
                                    Bytes::from(
                                        render_checkpoint_message(
                                            &service,
                                            &matched.checkpoint,
                                            &read_mask,
                                        )
                                        .encode_to_vec(),
                                    )
                                })
                                .await;
                            (
                                EncodedCheckpointsResponse {
                                    cursor: Some(cp),
                                    checkpoint: Some(checkpoint),
                                },
                                SubscriptionFrameKind::Payload,
                            )
                        }
                        SubscriptionUpdate::WatermarkTick { checkpoint: cp, .. } => (
                            EncodedCheckpointsResponse {
                                cursor: Some(cp),
                                checkpoint: None,
                            },
                            SubscriptionFrameKind::Watermark,
                        ),
                        SubscriptionUpdate::ExecutedTransaction { .. } => {
                            unreachable!("checkpoint subscriptions only receive checkpoint updates")
                        }
                    };
                    stream_metrics.observe_frame(&frame, frame_kind);
                    yield Ok(frame);
                };
                yield Err(status);
            },
            yield_metrics,
        );

        Ok(tonic::Response::new(response))
    }

    async fn subscribe_transactions(
        &self,
        request: tonic::Request<SubscribeTransactionsRequest>,
    ) -> Result<tonic::Response<BoxStream<EncodedItemResponse>>, tonic::Status> {
        let request = request.into_inner();
        let read_mask = read_mask_defaults::validate_read_mask::<ExecutedTransaction>(
            request.read_mask,
            read_mask_defaults::TRANSACTION,
        )?;
        let query = compile_transaction_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics, mask_guard) = register(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query,
            },
            &read_mask,
        )
        .await?;

        let service = if self.validator_role {
            self.with_live_reader_active()
        } else {
            self.clone()
        };
        let options = QueryOptions::subscription();
        let yield_metrics = stream_metrics.clone();
        let response = cooperative(
            async_stream::stream! {
                let mut boundary: Option<u64> = None;
                let mut entry_checkpoint = None;
                let mut pending_before_start: VecDeque<Arc<LocallyExecutedTransaction>> =
                    VecDeque::new();
                let status = 'stream: loop {
                    let update = match receiver.recv().await {
                        Ok(update) => update,
                        Err(reason) => break 'stream termination_status(reason),
                    };
                    let drain_tip = match update {
                        SubscriptionUpdate::Matched(matched) => {
                            let checkpoint = &matched.checkpoint;
                            let Some(indices) = matched
                                .matches
                                .transaction_indices(checkpoint.transactions().len() as u32)
                            else {
                                continue;
                            };
                            let cp = checkpoint.summary().sequence_number;
                            let entry_checkpoint = *entry_checkpoint.get_or_insert(cp);
                            let tx_hi = checkpoint.summary().network_total_transactions;
                            let tx_lo = tx_hi - checkpoint.transactions().len() as u64;
                            for i in indices {
                                if let Some(reason) = receiver.check_terminated() {
                                    break 'stream termination_status(reason);
                                }
                                // An item never proves its own checkpoint
                                // complete (list_transactions semantics).
                                boundary = advance_covered_bound_before_checkpoint(
                                    boundary,
                                    cp,
                                    entry_checkpoint,
                                    &options,
                                );
                                let payload = mask_guard
                                    .get_or_render(
                                        cp,
                                        RenderItem::Transaction { tx_index: i },
                                        || {
                                            Bytes::from(
                                                render_executed_transaction_message(
                                                    &service,
                                                    &checkpoint.transactions()[i as usize],
                                                    checkpoint.object_set(),
                                                    cp,
                                                    Some(checkpoint.summary().timestamp_ms),
                                                    Some(i as u64),
                                                    &read_mask,
                                                )
                                                .encode_to_vec(),
                                            )
                                        },
                                    )
                                    .await;
                                let frame = EncodedItemResponse {
                                    payload: Some(payload),
                                    watermark: Some(transaction_item_watermark(
                                        cp,
                                        tx_lo,
                                        i as u64,
                                        boundary,
                                    )),
                                };
                                stream_metrics
                                    .observe_frame(&frame, SubscriptionFrameKind::Payload);
                                yield Ok(frame);
                            }
                            None
                        }
                        SubscriptionUpdate::ExecutedTransaction {
                            transaction,
                            watermark_tip,
                            ..
                        } => {
                            if watermark_tip.is_none()
                                && pending_before_start.len() >= PER_TX_SUBSCRIPTION_CHANNEL_SIZE
                            {
                                tracing::warn!(
                                    buffered = pending_before_start.len(),
                                    "executed transaction subscription exceeded pre-start buffer limit; \
                                     closing stream"
                                );
                                break 'stream tonic::Status::aborted(
                                    "subscription pre-start buffer exceeded while awaiting checkpoint completion; reconnect",
                                );
                            }
                            pending_before_start.push_back(transaction);
                            watermark_tip
                        }
                        SubscriptionUpdate::WatermarkTick { checkpoint: cp, tx_hi } => {
                            record_watermark_tick_coverage(
                                &mut boundary,
                                &mut entry_checkpoint,
                                cp,
                                &options,
                            );
                            let frame = EncodedItemResponse {
                                payload: None,
                                watermark: Some(transaction_tick_watermark(cp, tx_hi, boundary)),
                            };
                            stream_metrics.observe_frame(&frame, SubscriptionFrameKind::Watermark);
                            yield Ok(frame);
                            Some(SubscriptionTip {
                                checkpoint: cp,
                                network_total_transactions: tx_hi,
                            })
                        }
                    };
                    if let Some(tip) = drain_tip {
                        record_watermark_tick_coverage(
                            &mut boundary,
                            &mut entry_checkpoint,
                            tip.checkpoint,
                            &options,
                        );
                        while let Some(transaction) = pending_before_start.pop_front() {
                            if let Some(reason) = receiver.check_terminated() {
                                break 'stream termination_status(reason);
                            }
                            let payload = mask_guard
                                .get_or_render(
                                    transaction.checkpoint,
                                    RenderItem::ExecutedTransaction {
                                        sequence_number: transaction.sequence_number,
                                    },
                                    || {
                                        Bytes::from(
                                            render_executed_transaction_message(
                                                &service,
                                                &transaction.transaction,
                                                &transaction.object_set,
                                                transaction.checkpoint,
                                                None,
                                                None,
                                                &read_mask,
                                            )
                                            .encode_to_vec(),
                                        )
                                    },
                                )
                                .await;
                            let frame = EncodedItemResponse {
                                payload: Some(payload),
                                watermark: Some(transaction_tick_watermark(
                                    tip.checkpoint,
                                    tip.network_total_transactions,
                                    boundary,
                                )),
                            };
                            stream_metrics.observe_frame(&frame, SubscriptionFrameKind::Payload);
                            yield Ok(frame);
                        }
                    }
                };
                drop(pending_before_start);
                yield Err(status);
            },
            yield_metrics,
        );

        Ok(tonic::Response::new(response))
    }

    async fn subscribe_events(
        &self,
        request: tonic::Request<SubscribeEventsRequest>,
    ) -> Result<tonic::Response<BoxStream<EncodedItemResponse>>, tonic::Status> {
        let request = request.into_inner();
        let read_mask = read_mask_defaults::validate_read_mask::<ProtoEvent>(
            request.read_mask,
            read_mask_defaults::EVENT,
        )?;
        let query = compile_event_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics, mask_guard) = register(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query,
            },
            &read_mask,
        )
        .await?;

        let service = if self.validator_role {
            self.with_live_reader_active()
        } else {
            self.clone()
        };
        let options = QueryOptions::subscription();
        let yield_metrics = stream_metrics.clone();
        let response = cooperative(
            async_stream::stream! {
                let mut boundary: Option<u64> = None;
                let mut entry_checkpoint = None;
                let mut pending_before_start: VecDeque<(
                    Arc<LocallyExecutedTransaction>,
                    ExecutedTransactionMatches,
                )> = VecDeque::new();
                let status = 'stream: loop {
                    let update = match receiver.recv().await {
                        Ok(update) => update,
                        Err(reason) => break 'stream termination_status(reason),
                    };
                    let drain_tip = match update {
                        SubscriptionUpdate::Matched(matched) => {
                            let checkpoint = &matched.checkpoint;
                            let Some(pairs) = matched.matches.event_indices(checkpoint) else {
                                continue;
                            };
                            let cp = checkpoint.summary().sequence_number;
                            let entry_checkpoint = *entry_checkpoint.get_or_insert(cp);
                            let tx_hi = checkpoint.summary().network_total_transactions;
                            let tx_lo = tx_hi - checkpoint.transactions().len() as u64;
                            for (tx_idx, ev) in pairs {
                                if let Some(reason) = receiver.check_terminated() {
                                    break 'stream termination_status(reason);
                                }
                                let tx = &checkpoint.transactions()[tx_idx as usize];
                                boundary = advance_covered_bound_before_checkpoint(
                                    boundary,
                                    cp,
                                    entry_checkpoint,
                                    &options,
                                );
                                let payload = mask_guard
                                    .get_or_render(
                                        cp,
                                        RenderItem::Event {
                                            tx_index: tx_idx,
                                            event_index: ev,
                                        },
                                        || {
                                            Bytes::from(
                                                render_event_message(
                                                    &service,
                                                    tx,
                                                    checkpoint.object_set(),
                                                    cp,
                                                    Some(tx_idx as u64),
                                                    ev,
                                                    &read_mask,
                                                )
                                                .encode_to_vec(),
                                            )
                                        },
                                    )
                                    .await;
                                let frame = EncodedItemResponse {
                                    payload: Some(payload),
                                    watermark: Some(event_item_watermark(
                                        cp,
                                        tx_lo,
                                        tx_idx as u64,
                                        ev,
                                        boundary,
                                    )),
                                };
                                stream_metrics
                                    .observe_frame(&frame, SubscriptionFrameKind::Payload);
                                yield Ok(frame);
                            }
                            None
                        }
                        SubscriptionUpdate::ExecutedTransaction {
                            transaction,
                            matches,
                            watermark_tip,
                        } => {
                            if watermark_tip.is_none()
                                && pending_before_start.len() >= PER_TX_SUBSCRIPTION_CHANNEL_SIZE
                            {
                                tracing::warn!(
                                    buffered = pending_before_start.len(),
                                    "executed event subscription exceeded pre-start buffer limit; \
                                     closing stream"
                                );
                                break 'stream tonic::Status::aborted(
                                    "subscription pre-start buffer exceeded while awaiting checkpoint completion; reconnect",
                                );
                            }
                            pending_before_start.push_back((transaction, matches));
                            watermark_tip
                        }
                        SubscriptionUpdate::WatermarkTick { checkpoint: cp, tx_hi } => {
                            record_watermark_tick_coverage(
                                &mut boundary,
                                &mut entry_checkpoint,
                                cp,
                                &options,
                            );
                            let frame = EncodedItemResponse {
                                payload: None,
                                watermark: Some(event_tick_watermark(cp, tx_hi, boundary)),
                            };
                            stream_metrics.observe_frame(&frame, SubscriptionFrameKind::Watermark);
                            yield Ok(frame);
                            Some(SubscriptionTip {
                                checkpoint: cp,
                                network_total_transactions: tx_hi,
                            })
                        }
                    };
                    if let Some(tip) = drain_tip {
                        record_watermark_tick_coverage(
                            &mut boundary,
                            &mut entry_checkpoint,
                            tip.checkpoint,
                            &options,
                        );
                        while let Some((transaction, matches)) = pending_before_start.pop_front() {
                            let Some(event_indices) = matches.event_indices(&transaction.transaction)
                            else {
                                continue;
                            };
                            for ev in event_indices {
                                if let Some(reason) = receiver.check_terminated() {
                                    break 'stream termination_status(reason);
                                }
                                let payload = mask_guard
                                    .get_or_render(
                                        transaction.checkpoint,
                                        RenderItem::ExecutedEvent {
                                            sequence_number: transaction.sequence_number,
                                            event_index: ev,
                                        },
                                        || {
                                            Bytes::from(
                                                render_event_message(
                                                    &service,
                                                    &transaction.transaction,
                                                    &transaction.object_set,
                                                    transaction.checkpoint,
                                                    None,
                                                    ev,
                                                    &read_mask,
                                                )
                                                .encode_to_vec(),
                                            )
                                        },
                                    )
                                    .await;
                                let frame = EncodedItemResponse {
                                    payload: Some(payload),
                                    watermark: Some(event_tick_watermark(
                                        tip.checkpoint,
                                        tip.network_total_transactions,
                                        boundary,
                                    )),
                                };
                                stream_metrics
                                    .observe_frame(&frame, SubscriptionFrameKind::Payload);
                                yield Ok(frame);
                            }
                        }
                    }
                };
                drop(pending_before_start);
                yield Err(status);
            },
            yield_metrics,
        );

        Ok(tonic::Response::new(response))
    }
}

/// The watermark of a subscription frame carrying the transaction at `transaction_index` of
/// checkpoint `cp`, whose first transaction is `tx_lo`. A subscription is an ascending scan, so
/// it resumes right after the transaction.
fn transaction_item_watermark(
    cp: u64,
    tx_lo: u64,
    transaction_index: u64,
    boundary: Option<u64>,
) -> Watermark {
    item_watermark(
        Position::Transactions {
            tx_seq: tx_lo + transaction_index,
            public_position: LedgerPoint::transaction(cp, transaction_index),
        },
        ScanDirection::Ascending,
        boundary,
    )
}

/// The watermark of a subscription frame carrying the event at `event_index` of the
/// transaction at `transaction_index` of checkpoint `cp`, whose first transaction is `tx_lo`.
fn event_item_watermark(
    cp: u64,
    tx_lo: u64,
    transaction_index: u64,
    event_index: u32,
    boundary: Option<u64>,
) -> Watermark {
    item_watermark(
        Position::Events {
            tx_seq: tx_lo + transaction_index,
            event_index,
            public_position: LedgerPoint::event(cp, transaction_index, event_index),
        },
        ScanDirection::Ascending,
        boundary,
    )
}

/// The watermark of a transaction subscription's progress tick after checkpoint `cp`, whose last
/// transaction precedes `tx_hi`: the boundary at the start of checkpoint `cp + 1`.
fn transaction_tick_watermark(cp: u64, tx_hi: u64, boundary: Option<u64>) -> Watermark {
    boundary_watermark(
        Position::Transactions {
            tx_seq: tx_hi,
            public_position: LedgerPoint::checkpoint_start(cp + 1),
        },
        boundary,
    )
}

/// [`transaction_tick_watermark`] for an event subscription.
fn event_tick_watermark(cp: u64, tx_hi: u64, boundary: Option<u64>) -> Watermark {
    boundary_watermark(
        Position::Events {
            tx_seq: tx_hi,
            event_index: 0,
            public_position: LedgerPoint::checkpoint_start(cp + 1),
        },
        boundary,
    )
}

/// Render a full `Checkpoint` message from live checkpoint data, filling what
/// `merge_from` cannot (effects object types, clever errors, event JSON, and
/// `transactions.balance_changes`) as `GetCheckpoint` does. A locally built
/// checkpoint has no quorum signature, so its message never carries one.
fn render_checkpoint_message(
    service: &RpcService,
    checkpoint: &SubscriptionCheckpoint,
    read_mask: &FieldMaskTree,
) -> Checkpoint {
    let mut checkpoint_message = match checkpoint {
        SubscriptionCheckpoint::Certified(checkpoint) => {
            Checkpoint::merge_from(checkpoint.as_ref(), read_mask)
        }
        SubscriptionCheckpoint::LocallyBuilt(checkpoint) => {
            Checkpoint::merge_from(checkpoint.as_ref(), read_mask)
        }
    };
    let object_set = checkpoint.object_set();

    if let Some(tx_mask) = read_mask.subtree(Checkpoint::TRANSACTIONS_FIELD) {
        // One JSON budget for the whole checkpoint, as in `GetCheckpoint`.
        let mut json_budget = service.config.max_json_move_value_response_size();
        let render_context = RenderContext::new(&service.reader, Some(object_set));
        for (message, tx) in checkpoint_message
            .transactions_mut()
            .iter_mut()
            .zip_debug_eq(checkpoint.transactions().iter())
        {
            service.annotate_checkpoint_transaction(
                message,
                tx,
                checkpoint.summary().sequence_number,
                object_set,
                &tx_mask,
                &mut json_budget,
                &render_context,
            );
        }
    }

    if read_mask.contains("transactions.balance_changes") {
        for (txn, effects) in checkpoint_message
            .transactions_mut()
            .iter_mut()
            .zip_debug_eq(checkpoint.transactions().iter().map(|t| &t.effects))
        {
            *txn.balance_changes_mut() = derive_balance_changes_2(effects, object_set)
                .into_iter()
                .map(Into::into)
                .collect();
        }
    }

    checkpoint_message
}

fn transaction_objects<'a>(
    transaction: &'a sui_types::full_checkpoint_content::ExecutedTransaction,
    checkpoint_objects: &'a sui_types::full_checkpoint_content::ObjectSet,
) -> impl Iterator<Item = &'a sui_types::object::Object> + 'a {
    sui_types::storage::get_transaction_object_set(
        &transaction.transaction,
        &transaction.effects,
        &transaction.unchanged_loaded_runtime_objects,
    )
    .into_iter()
    .filter_map(move |key| checkpoint_objects.get(&key))
}

/// Render one `ExecutedTransaction` message from live checkpoint or
/// locally-executed transaction data. The nested-transaction `merge_from` does
/// not set `checkpoint` / `timestamp` / `transaction_index` (the
/// checkpoint-level merge does), so set them here along with `balance_changes`
/// (which needs the accompanying `ObjectSet`).
fn render_executed_transaction_message(
    service: &RpcService,
    tx: &sui_types::full_checkpoint_content::ExecutedTransaction,
    object_set: &sui_types::full_checkpoint_content::ObjectSet,
    checkpoint: u64,
    timestamp_ms: Option<u64>,
    transaction_index: Option<u64>,
    read_mask: &FieldMaskTree,
) -> ExecutedTransaction {
    let mut message = ExecutedTransaction::merge_from(tx, read_mask);
    // Every event in the frame draws its JSON from one per-response budget,
    // as `GetCheckpoint` does across a checkpoint. `GetTransaction` and
    // `ListTransactions` instead give each event its own
    // `max_json_move_value_size` budget, so the same transaction can differ:
    // an event over that per-value cap has `json` here but not there, and once
    // a transaction's events exhaust `max_json_move_value_response_size`, the
    // remaining events have `json` there but not here.
    let mut json_budget = service.config.max_json_move_value_response_size();
    let render_context = RenderContext::new(&service.reader, Some(object_set));
    service.annotate_checkpoint_transaction(
        &mut message,
        tx,
        checkpoint,
        object_set,
        read_mask,
        &mut json_budget,
        &render_context,
    );

    if let Some(object_mask) = read_mask
        .subtree(ExecutedTransaction::OBJECTS_FIELD)
        .and_then(|submask| submask.subtree(ProtoObjectSet::OBJECTS_FIELD))
    {
        message.objects = Some(
            ProtoObjectSet::default().with_objects(
                transaction_objects(tx, object_set)
                    .map(|object| {
                        service.render_object_to_proto(object, &object_mask, &render_context)
                    })
                    .collect(),
            ),
        );
    }

    if read_mask.contains(ExecutedTransaction::CHECKPOINT_FIELD) {
        message.checkpoint = Some(checkpoint);
    }
    if read_mask.contains(ExecutedTransaction::TIMESTAMP_FIELD) {
        message.timestamp = timestamp_ms.map(sui_rpc::proto::timestamp_ms_to_proto);
    }
    if read_mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD) {
        message.balance_changes = derive_balance_changes_2(&tx.effects, object_set)
            .into_iter()
            .map(Into::into)
            .collect();
    }
    if read_mask.contains(ExecutedTransaction::TRANSACTION_INDEX_FIELD) {
        message.transaction_index = transaction_index;
    }

    message
}

fn render_event_message(
    service: &RpcService,
    tx: &sui_types::full_checkpoint_content::ExecutedTransaction,
    object_set: &sui_types::full_checkpoint_content::ObjectSet,
    checkpoint: u64,
    transaction_index: Option<u64>,
    event_index: u32,
    read_mask: &FieldMaskTree,
) -> ProtoEvent {
    let event = &tx
        .events
        .as_ref()
        .expect("matched event implies events")
        .data[event_index as usize];
    let render_context = RenderContext::new(&service.reader, Some(object_set));
    let mut proto_event = service.render_event_to_proto(event, read_mask, &render_context);
    if read_mask.contains(ProtoEvent::CHECKPOINT_FIELD.name) {
        proto_event.checkpoint = Some(checkpoint);
    }
    if read_mask.contains(ProtoEvent::TRANSACTION_DIGEST_FIELD.name) {
        proto_event.transaction_digest = Some(tx.effects.transaction_digest().base58_encode());
    }
    if read_mask.contains(ProtoEvent::TRANSACTION_INDEX_FIELD.name) {
        proto_event.transaction_index = transaction_index;
    }
    if read_mask.contains(ProtoEvent::EVENT_INDEX_FIELD.name) {
        proto_event.event_index = Some(event_index);
    }
    proto_event
}

/// Fold a subscription progress tick into the stream's checkpoint coverage.
/// A subscription's first tick names the checkpoint immediately before its
/// entry checkpoint; later ticks name checkpoints the actor fully processed.
/// Both establish a safe covered boundary.
fn record_watermark_tick_coverage(
    covered_checkpoint_bound: &mut Option<u64>,
    entry_checkpoint: &mut Option<u64>,
    checkpoint: u64,
    options: &QueryOptions,
) {
    if entry_checkpoint.is_none() {
        *entry_checkpoint = Some(checkpoint.saturating_add(1));
    }
    *covered_checkpoint_bound =
        merge_covered_checkpoint_bound(*covered_checkpoint_bound, checkpoint, options);
}

fn compile_transaction_filter(
    service: &RpcService,
    filter: Option<&TransactionFilter>,
) -> Result<Option<BitmapQuery>, RpcError> {
    let max_literals = service.config.ledger_history().max_bitmap_filter_literals();
    filter
        .map(|filter| transaction_filter_to_query(filter, max_literals))
        .transpose()
}

fn compile_event_filter(
    service: &RpcService,
    filter: Option<&EventFilter>,
) -> Result<Option<BitmapQuery>, RpcError> {
    let max_literals = service.config.ledger_history().max_bitmap_filter_literals();
    filter
        .map(|filter| event_filter_to_query(filter, max_literals))
        .transpose()
}

fn termination_status(reason: SubscriptionTerminationReason) -> tonic::Status {
    match reason {
        SubscriptionTerminationReason::FellBehind => {
            tonic::Status::resource_exhausted("subscription fell behind")
        }
        SubscriptionTerminationReason::SourceGap | SubscriptionTerminationReason::SourceLag => {
            tonic::Status::aborted("subscription stream had a gap; reconnect and backfill")
        }
        SubscriptionTerminationReason::ServiceShutdown => {
            tonic::Status::unavailable("subscription service shutting down")
        }
        SubscriptionTerminationReason::ClientClosed => {
            tonic::Status::cancelled("subscription closed by client")
        }
    }
}

async fn register(
    service: &RpcService,
    spec: SubscriptionSpec,
    read_mask: &FieldMaskTree,
) -> Result<(SubscriptionReceiver, SubscriptionStreamMetrics, MaskGuard), tonic::Status> {
    let state = service
        .subscription_service
        .as_ref()
        .ok_or_else(|| tonic::Status::unimplemented("subscription service not enabled"))?;
    let kind = spec.kind;
    let receiver = state
        .handle
        .register_subscription(spec)
        .await
        .map_err(|err| match err {
            SubscriptionRegistrationError::AtCapacity => {
                tonic::Status::resource_exhausted("subscription service is at capacity")
            }
            SubscriptionRegistrationError::ServiceUnavailable => {
                tonic::Status::unavailable("subscription service is unavailable")
            }
        })?;
    let mask_guard = state.render_cache.register_mask(kind, read_mask);
    let stream_metrics = state.handle.stream_metrics(kind);
    Ok((receiver, stream_metrics, mask_guard))
}

#[cfg(test)]
mod tests {
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use super::*;
    use crate::ledger_history::cursor::CursorToken;

    #[test]
    fn initial_watermark_tick_covers_checkpoint_before_entry() {
        let options = QueryOptions::subscription();
        let mut covered_checkpoint_bound = None;
        let mut entry_checkpoint = None;

        record_watermark_tick_coverage(
            &mut covered_checkpoint_bound,
            &mut entry_checkpoint,
            41,
            &options,
        );
        let watermark = transaction_tick_watermark(41, 100, covered_checkpoint_bound);

        assert_eq!(entry_checkpoint, Some(42));
        assert_eq!(watermark.checkpoint, Some(41));
        let point = LedgerPoint::checkpoint_start(42);
        let cursor = Position::Transactions {
            tx_seq: 100,
            public_position: point,
        };
        assert_eq!(
            watermark.cursor,
            Some(CursorToken::boundary(cursor).encode())
        );
        assert_eq!(
            watermark.cursor_position,
            Some(point.to_ledger_position(&cursor))
        );
    }

    /// Item frames resume right after their item; progress ticks at the start of the checkpoint
    /// after the one they follow.
    #[test]
    fn subscription_frames_carry_ledger_positions() {
        // Checkpoint 7 holds transactions 30..33; checkpoint 8 transactions 33..35.
        let transaction_frames = [
            transaction_item_watermark(7, 30, 0, None),
            transaction_item_watermark(7, 30, 2, None),
            transaction_tick_watermark(7, 33, Some(7)),
            transaction_tick_watermark(8, 35, Some(8)),
        ];
        let event_frames = [
            event_item_watermark(7, 30, 1, 0, None),
            event_item_watermark(7, 30, 1, 1, None),
            event_tick_watermark(7, 33, Some(7)),
            event_item_watermark(9, 35, 0, 3, Some(8)),
        ];
        let positions = |frames: &[Watermark]| -> Vec<(u64, u64, u32)> {
            frames
                .iter()
                .map(|watermark| {
                    let position = watermark.cursor_position.expect("every frame is placed");
                    (
                        position.checkpoint(),
                        position.transaction_index(),
                        position.event_index(),
                    )
                })
                .collect()
        };
        assert_eq!(
            positions(&transaction_frames),
            vec![(7, 1, 0), (7, 3, 0), (8, 0, 0), (9, 0, 0)]
        );
        assert_eq!(
            positions(&event_frames),
            vec![(7, 1, 1), (7, 1, 2), (8, 0, 0), (9, 0, 4)]
        );
        // Item frames keep Item cursors carrying their item's key; ticks carry Boundary cursors
        // carrying the checkpoint start they name.
        let cursor = |watermark: &Watermark| {
            CursorToken::decode(watermark.cursor.as_ref().unwrap()).unwrap()
        };
        assert_eq!(
            cursor(&transaction_frames[0]),
            CursorToken::item(Position::Transactions {
                tx_seq: 30,
                public_position: LedgerPoint::transaction(7, 0),
            })
        );
        assert_eq!(
            cursor(&event_frames[1]),
            CursorToken::item(Position::Events {
                tx_seq: 31,
                event_index: 1,
                public_position: LedgerPoint::event(7, 1, 1),
            })
        );
        assert_eq!(
            cursor(&event_frames[2]),
            CursorToken::boundary(Position::Events {
                tx_seq: 33,
                event_index: 0,
                public_position: LedgerPoint::checkpoint_start(8),
            })
        );
    }

    #[test]
    fn transaction_objects_exclude_checkpoint_siblings() {
        let checkpoint = TestCheckpointBuilder::new(1)
            .start_transaction(0)
            .create_owned_object(10)
            .finish_transaction()
            .start_transaction(1)
            .create_owned_object(20)
            .finish_transaction()
            .build_checkpoint();
        let first_object = TestCheckpointBuilder::derive_object_id(10);
        let second_object = TestCheckpointBuilder::derive_object_id(20);

        let first_ids = transaction_objects(&checkpoint.transactions[0], &checkpoint.object_set)
            .map(|object| object.id())
            .collect::<Vec<_>>();
        let second_ids = transaction_objects(&checkpoint.transactions[1], &checkpoint.object_set)
            .map(|object| object.id())
            .collect::<Vec<_>>();

        assert!(first_ids.contains(&first_object));
        assert!(!first_ids.contains(&second_object));
        assert!(second_ids.contains(&second_object));
        assert!(!second_ids.contains(&first_object));
    }

    #[test]
    fn subscription_service_server_covers_all_proto_methods() {
        let paths = crate::metrics::grpc_method_paths_from_file_descriptor_sets(&[
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
        ])
        .unwrap();
        let prefix = format!("/{SUBSCRIPTION_SERVICE_NAME}/");
        let mut proto_methods: Vec<&str> = paths
            .iter()
            .map(String::as_str)
            .filter(|path| path.starts_with(&prefix))
            .collect();
        proto_methods.sort();

        let mut handled = vec![
            SUBSCRIBE_CHECKPOINTS_PATH,
            SUBSCRIBE_TRANSACTIONS_PATH,
            SUBSCRIBE_EVENTS_PATH,
        ];
        handled.sort();
        assert_eq!(proto_methods, handled);
    }

    #[test]
    fn encoded_response_mirrors_match_prost_encoding() {
        use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsResponse;
        use sui_rpc::proto::sui::rpc::v2::SubscribeTransactionsResponse;

        // Checkpoint watermark ticks, including cursor = 0 (must still emit field 1).
        for cursor in [0u64, 1, 42, u64::MAX] {
            let mut expected = SubscribeCheckpointsResponse::default();
            expected.cursor = Some(cursor);
            let frame = EncodedCheckpointsResponse {
                cursor: Some(cursor),
                checkpoint: None,
            };
            assert_eq!(frame.encode_to_vec(), expected.encode_to_vec());
        }

        // Checkpoint payloads: populated and empty (0-byte message must still emit field 2).
        let mut cp = Checkpoint::default();
        cp.sequence_number = Some(7);
        cp.digest = Some("cp-digest".to_owned());
        for checkpoint in [cp, Checkpoint::default()] {
            let mut expected = SubscribeCheckpointsResponse::default();
            expected.cursor = Some(7);
            expected.checkpoint = Some(checkpoint.clone());
            let frame = EncodedCheckpointsResponse {
                cursor: Some(7),
                checkpoint: Some(Bytes::from(checkpoint.encode_to_vec())),
            };
            assert_eq!(frame.encode_to_vec(), expected.encode_to_vec());
        }

        let watermark = transaction_item_watermark(7, 30, 2, Some(6));

        // Populated ExecutedTransaction payload.
        let mut tx = ExecutedTransaction::default();
        tx.digest = Some("abc123".to_owned());
        tx.checkpoint = Some(7);
        tx.transaction_index = Some(2);
        let mut expected_tx = SubscribeTransactionsResponse::default();
        expected_tx.transaction = Some(tx.clone());
        expected_tx.watermark = Some(watermark.clone());
        let tx_frame = EncodedItemResponse {
            payload: Some(Bytes::from(tx.encode_to_vec())),
            watermark: Some(watermark.clone()),
        };
        assert_eq!(tx_frame.encode_to_vec(), expected_tx.encode_to_vec());

        // Empty ExecutedTransaction payload (0 bytes) must still emit field 1.
        let mut expected_empty_tx = SubscribeTransactionsResponse::default();
        expected_empty_tx.transaction = Some(ExecutedTransaction::default());
        expected_empty_tx.watermark = Some(watermark.clone());
        let empty_tx_frame = EncodedItemResponse {
            payload: Some(Bytes::new()),
            watermark: Some(watermark),
        };
        assert_eq!(
            empty_tx_frame.encode_to_vec(),
            expected_empty_tx.encode_to_vec()
        );

        // Watermark-only tick (payload = None) omits field 1.
        let tick_wm = transaction_tick_watermark(7, 33, Some(7));
        let mut expected_tick = SubscribeTransactionsResponse::default();
        expected_tick.watermark = Some(tick_wm.clone());
        let tick_frame = EncodedItemResponse {
            payload: None,
            watermark: Some(tick_wm),
        };
        assert_eq!(tick_frame.encode_to_vec(), expected_tick.encode_to_vec());
    }

    #[tokio::test]
    async fn grpc_server_serves_all_subscription_streams_and_deduplicates_shared_masks() {
        use futures::StreamExt as _;
        use sui_rpc::field::FieldMask;
        use sui_rpc::field::FieldMaskUtil as _;
        use sui_rpc::proto::sui::rpc::v2::subscription_service_client::SubscriptionServiceClient;
        use sui_types::event::Event as CoreEvent;

        use crate::stub_store::StubStore;
        use crate::subscription::SubscriptionService;

        let registry = prometheus::Registry::new();
        let (checkpoint_sender, subscription_handle) =
            SubscriptionService::build(&registry, None, None, None, Some(1), None);

        let mut service = StubStore::new().into_service();
        service.with_subscription_service(subscription_handle);
        let render_cache = Arc::clone(&service.subscription_service.as_ref().unwrap().render_cache);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = service.into_router().await;
        let server = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let endpoint = format!("http://{addr}");
        let mut client = SubscriptionServiceClient::connect(endpoint).await.unwrap();
        let mut zstd_client = client.clone().accept_compressed(CompressionEncoding::Zstd);
        fn response_encoding<T>(resp: &tonic::Response<T>) -> Option<&str> {
            resp.metadata()
                .get("grpc-encoding")
                .map(|v| v.to_str().unwrap())
        }

        // Two tx subscribers with equivalent canonical masks (different order & redundant child),
        // plus one light-mask tx subscriber.
        let mut tx_req_a = SubscribeTransactionsRequest::default();
        tx_req_a.read_mask = Some(FieldMask::from_str(
            "digest,effects,checkpoint,transaction_index",
        ));
        let mut tx_req_b = SubscribeTransactionsRequest::default();
        tx_req_b.read_mask = Some(FieldMask::from_str(
            "transaction_index,effects,effects.status,digest,checkpoint",
        ));
        let mut tx_req_light = SubscribeTransactionsRequest::default();
        tx_req_light.read_mask = Some(FieldMask::from_str("digest"));

        let tx_resp_a = client.subscribe_transactions(tx_req_a).await.unwrap();
        assert_eq!(response_encoding(&tx_resp_a), None);
        let mut tx_stream_a = tx_resp_a.into_inner();
        let tx_resp_b = zstd_client.subscribe_transactions(tx_req_b).await.unwrap();
        assert_eq!(response_encoding(&tx_resp_b), Some("zstd"));
        let mut tx_stream_b = tx_resp_b.into_inner();
        let mut tx_stream_light = client
            .subscribe_transactions(tx_req_light)
            .await
            .unwrap()
            .into_inner();

        // Two event subscribers with equivalent canonical masks.
        let mut ev_req_a = SubscribeEventsRequest::default();
        ev_req_a.read_mask = Some(FieldMask::from_str(
            "event_type,checkpoint,transaction_digest,event_index",
        ));
        let mut ev_req_b = SubscribeEventsRequest::default();
        ev_req_b.read_mask = Some(FieldMask::from_str(
            "event_index,transaction_digest,event_type,checkpoint",
        ));
        let ev_resp_a = client.subscribe_events(ev_req_a).await.unwrap();
        assert_eq!(response_encoding(&ev_resp_a), None);
        let mut ev_stream_a = ev_resp_a.into_inner();
        let ev_resp_b = zstd_client.subscribe_events(ev_req_b).await.unwrap();
        assert_eq!(response_encoding(&ev_resp_b), Some("zstd"));
        let mut ev_stream_b = ev_resp_b.into_inner();

        // Two checkpoint subscribers with equivalent canonical masks.
        let mut cp_req_a = SubscribeCheckpointsRequest::default();
        cp_req_a.read_mask = Some(FieldMask::from_str(
            "sequence_number,digest,transactions.digest",
        ));
        let mut cp_req_b = SubscribeCheckpointsRequest::default();
        cp_req_b.read_mask = Some(FieldMask::from_str(
            "transactions.digest,digest,sequence_number",
        ));
        let cp_resp_a = client.subscribe_checkpoints(cp_req_a).await.unwrap();
        assert_eq!(response_encoding(&cp_resp_a), None);
        let mut cp_stream_a = cp_resp_a.into_inner();
        let cp_resp_b = zstd_client.subscribe_checkpoints(cp_req_b).await.unwrap();
        assert_eq!(response_encoding(&cp_resp_b), Some("zstd"));
        let mut cp_stream_b = cp_resp_b.into_inner();

        // Admission completes before `subscribe_*` returns, and the shard processes
        // `Register` in FIFO order before any subsequent `Checkpoint`.
        let sender = TestCheckpointBuilder::derive_address(0);
        let core_event = CoreEvent {
            package_id: sui_types::SUI_FRAMEWORK_PACKAGE_ID,
            transaction_module: move_core_types::identifier::Identifier::new("coin").unwrap(),
            sender,
            type_: "0x2::coin::CoinEvent".parse().unwrap(),
            contents: vec![1, 2, 3],
        };
        let checkpoint = Arc::new(
            TestCheckpointBuilder::new(5)
                .start_transaction(0)
                .create_owned_object(10)
                .with_events(vec![core_event])
                .finish_transaction()
                .start_transaction(1)
                .create_owned_object(20)
                .finish_transaction()
                .build_checkpoint(),
        );
        let expected_digests: Vec<String> = checkpoint
            .transactions
            .iter()
            .map(|tx| tx.effects.transaction_digest().base58_encode())
            .collect();
        checkpoint_sender.send(checkpoint).unwrap();

        // Transaction streams: start tick (cp 4) followed by 2 transaction payloads.
        let start_a = tx_stream_a.next().await.unwrap().unwrap();
        let start_b = tx_stream_b.next().await.unwrap().unwrap();
        let start_l = tx_stream_light.next().await.unwrap().unwrap();
        assert!(start_a.transaction.is_none());
        assert_eq!(start_a, start_b);
        assert_eq!(start_a, start_l);

        for (idx, digest) in expected_digests.iter().enumerate() {
            let frame_a = tx_stream_a.next().await.unwrap().unwrap();
            let frame_b = tx_stream_b.next().await.unwrap().unwrap();
            let frame_l = tx_stream_light.next().await.unwrap().unwrap();
            assert_eq!(frame_a, frame_b);
            let tx_a = frame_a.transaction.as_ref().unwrap();
            assert_eq!(tx_a.digest.as_deref(), Some(digest.as_str()));
            assert_eq!(tx_a.checkpoint, Some(5));
            assert_eq!(tx_a.transaction_index, Some(idx as u64));
            assert!(tx_a.effects.is_some());

            // Light mask must not leak fields rendered for the heavier shared mask.
            let tx_l = frame_l.transaction.as_ref().unwrap();
            assert_eq!(tx_l.digest.as_deref(), Some(digest.as_str()));
            assert!(tx_l.effects.is_none());
            assert!(tx_l.checkpoint.is_none());
        }

        // Event streams: start tick followed by 1 event payload.
        let ev_start_a = ev_stream_a.next().await.unwrap().unwrap();
        let ev_start_b = ev_stream_b.next().await.unwrap().unwrap();
        assert!(ev_start_a.event.is_none());
        assert_eq!(ev_start_a, ev_start_b);

        let ev_frame_a = ev_stream_a.next().await.unwrap().unwrap();
        let ev_frame_b = ev_stream_b.next().await.unwrap().unwrap();
        assert_eq!(ev_frame_a, ev_frame_b);
        let ev_a = ev_frame_a.event.as_ref().unwrap();
        assert_eq!(ev_a.checkpoint, Some(5));
        assert_eq!(
            ev_a.transaction_digest.as_deref(),
            Some(expected_digests[0].as_str())
        );
        assert_eq!(ev_a.event_index, Some(0));
        assert!(
            ev_a.event_type
                .as_deref()
                .unwrap()
                .ends_with("::coin::CoinEvent")
        );

        // Checkpoint streams: unfiltered starts directly with the checkpoint payload.
        let cp_frame_a = cp_stream_a.next().await.unwrap().unwrap();
        let cp_frame_b = cp_stream_b.next().await.unwrap().unwrap();
        assert_eq!(cp_frame_a, cp_frame_b);
        assert_eq!(cp_frame_a.cursor, Some(5));
        let cp_a = cp_frame_a.checkpoint.as_ref().unwrap();
        assert_eq!(cp_a.sequence_number, Some(5));
        assert_eq!(cp_a.transactions.len(), 2);
        assert_eq!(
            cp_a.transactions[0].digest.as_deref(),
            Some(expected_digests[0].as_str())
        );

        // 2 shared tx payloads + 1 shared event payload + 1 shared checkpoint payload;
        // the lone light-mask transaction stream bypassed the cache.
        assert_eq!(render_cache.cached_entry_count(), 4);

        server.abort();
    }

    fn validator_rpc_service() -> (
        RpcService,
        crate::subscription::ValidatorSubscriptionChannels,
        prometheus::Registry,
    ) {
        let registry = prometheus::Registry::new();
        let (channels, handle) =
            crate::subscription::SubscriptionService::build_for_locally_built_checkpoints(
                &registry,
                Some(25),
                None,
                Some(1),
                Some(SubscriptionTip {
                    checkpoint: 5,
                    network_total_transactions: 50,
                }),
                None,
            );
        let mut service = crate::stub_store::StubStore::new().into_service();
        service.with_subscription_service(handle);
        (service, channels, registry)
    }

    fn dummy_locally_executed_tx(
        sequence_number: u64,
        checkpoint: u64,
        sender_idx: u8,
    ) -> Arc<LocallyExecutedTransaction> {
        let built = TestCheckpointBuilder::new(checkpoint)
            .start_transaction(sender_idx)
            .finish_transaction()
            .build_checkpoint();
        Arc::new(LocallyExecutedTransaction {
            sequence_number,
            checkpoint,
            transaction: built.transactions.into_iter().next().unwrap(),
            object_set: built.object_set,
        })
    }

    fn dummy_locally_built_cp(
        sequence_number: u64,
        network_total_transactions: u64,
        tx_count: usize,
        barrier: u64,
    ) -> Arc<sui_types::full_checkpoint_content::LocallyBuiltCheckpoint> {
        let mut builder = TestCheckpointBuilder::new(sequence_number);
        for i in 0..tx_count {
            builder = builder.start_transaction(i as u8).finish_transaction();
        }
        let checkpoint = builder.build_checkpoint();
        let mut summary = checkpoint.summary.into_data();
        summary.network_total_transactions = network_total_transactions;
        Arc::new(sui_types::full_checkpoint_content::LocallyBuiltCheckpoint {
            summary,
            contents: checkpoint.contents,
            transactions: checkpoint.transactions,
            object_set: checkpoint.object_set,
            executed_tx_barrier: Some(barrier),
        })
    }

    #[tokio::test]
    async fn executed_tx_pending_before_start_drains_in_order_behind_start_tick() {
        use futures::StreamExt as _;
        use sui_rpc::field::FieldMask;
        use sui_rpc::field::FieldMaskUtil;

        let (service, channels, _registry) = validator_rpc_service();
        // Start checkpoint 6 before subscribing so the stream enters at checkpoint 7.
        channels
            .next_untouched_checkpoint
            .fetch_max(7, std::sync::atomic::Ordering::SeqCst);
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(0, 6, 1))
            .await
            .unwrap();

        let mut request = SubscribeTransactionsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "digest",
            "checkpoint",
            "timestamp",
            "transaction_index",
        ]));
        let mut stream = service
            .subscribe_transactions(tonic::Request::new(request))
            .await
            .unwrap()
            .into_inner();

        // Two checkpoint-7 transactions execute before checkpoint 6 finishes building.
        let tx1 = dummy_locally_executed_tx(1, 7, 1);
        let tx2 = dummy_locally_executed_tx(2, 7, 2);
        let d1 = tx1.transaction.effects.transaction_digest().base58_encode();
        let d2 = tx2.transaction.effects.transaction_digest().base58_encode();
        channels.executed_tx_sender.send(tx1).await.unwrap();
        channels.executed_tx_sender.send(tx2).await.unwrap();

        // Drive the stream while checkpoint 6 has not yet arrived so tx1 and tx2
        // are guaranteed to be buffered in `pending_before_start` (nothing
        // yields before checkpoint 6 establishes the entry watermark).
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), stream.next())
                .await
                .is_err(),
            "transactions ahead of the start checkpoint must wait behind its start tick"
        );

        // Checkpoint 6 finishes building, releasing the initial tick and draining tx1 then tx2.
        channels
            .checkpoint_sender
            .send(dummy_locally_built_cp(6, 51, 1, 1))
            .unwrap();

        let frame0 = stream.next().await.unwrap().unwrap();
        assert!(frame0.payload.is_none());
        assert_eq!(frame0.watermark.as_ref().unwrap().checkpoint, Some(6));

        let frame1 = stream.next().await.unwrap().unwrap();
        let got1 = ExecutedTransaction::decode(frame1.payload.unwrap()).unwrap();
        assert_eq!(got1.digest.as_deref(), Some(d1.as_str()));
        assert_eq!(got1.checkpoint, Some(7));
        assert_eq!(got1.timestamp, None);
        assert_eq!(got1.transaction_index, None);
        assert_eq!(frame1.watermark.as_ref().unwrap().checkpoint, Some(6));

        let frame2 = stream.next().await.unwrap().unwrap();
        let got2 = ExecutedTransaction::decode(frame2.payload.unwrap()).unwrap();
        assert_eq!(got2.digest.as_deref(), Some(d2.as_str()));
        assert_eq!(got2.checkpoint, Some(7));
        assert_eq!(frame2.watermark.as_ref().unwrap().checkpoint, Some(6));
    }

    #[tokio::test]
    async fn executed_tx_pending_before_start_closes_stream_when_cap_exceeded() {
        use futures::StreamExt as _;

        let (service, channels, registry) = validator_rpc_service();
        channels
            .next_untouched_checkpoint
            .fetch_max(7, std::sync::atomic::Ordering::SeqCst);

        let mut stream = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .unwrap()
            .into_inner();

        // Checkpoint 6 stalls forever while > PER_TX_SUBSCRIPTION_CHANNEL_SIZE
        // checkpoint-7 transactions arrive. Drive `stream.next()` concurrently
        // with a paced sender so the gRPC stream actively drains its subscriber
        // channel into `pending_before_start` (never triggering queue-full
        // slow-consumer eviction) and closes strictly on the pre-start buffer cap.
        let sender = channels.executed_tx_sender.clone();
        let tx_template = dummy_locally_executed_tx(0, 7, 1);
        let producer = tokio::spawn(async move {
            for seq in 0..=(PER_TX_SUBSCRIPTION_CHANNEL_SIZE as u64) {
                let tx = Arc::new(LocallyExecutedTransaction {
                    sequence_number: seq,
                    checkpoint: 7,
                    transaction: tx_template.transaction.clone(),
                    object_set: tx_template.object_set.clone(),
                });
                if sender.send(tx).await.is_err() {
                    break;
                }
                if seq % 128 == 127 {
                    tokio::task::yield_now().await;
                }
            }
        });

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("stream closes promptly once pre-start cap is reached");
        let status = result
            .expect("stream yields terminal error status")
            .expect_err("pre-start buffer overflow returns error status");
        assert_eq!(status.code(), tonic::Code::Aborted);
        producer.await.unwrap();

        // Prove closure came from the pre-start buffer cap, not a full
        // subscriber channel (`fell_behind` termination).
        let fell_behind = registry
            .gather()
            .into_iter()
            .find(|family| family.name() == "subscription_terminations_total")
            .into_iter()
            .flat_map(|mut family| family.take_metric())
            .filter(|metric| {
                metric
                    .get_label()
                    .iter()
                    .any(|l| l.name() == "type" && l.value() == "transaction")
                    && metric
                        .get_label()
                        .iter()
                        .any(|l| l.name() == "reason" && l.value() == "fell_behind")
            })
            .map(|metric| metric.get_counter().value() as u64)
            .sum::<u64>();
        assert_eq!(fell_behind, 0);
    }

    #[tokio::test]
    async fn executed_tx_eviction_aborts_stream_immediately_with_grpc_status() {
        use futures::StreamExt as _;

        // FellBehind: overflow the per-tx channel without polling, then
        // verify the very next item is RESOURCE_EXHAUSTED (no draining).
        let (service, channels, _registry) = validator_rpc_service();
        let mut stream = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let tx_template = dummy_locally_executed_tx(0, 6, 1);
        for seq in 0..=(PER_TX_SUBSCRIPTION_CHANNEL_SIZE as u64) {
            let tx = Arc::new(LocallyExecutedTransaction {
                sequence_number: seq,
                checkpoint: 6,
                transaction: tx_template.transaction.clone(),
                object_set: tx_template.object_set.clone(),
            });
            channels.executed_tx_sender.send(tx).await.unwrap();
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while channels
            .active_tx_and_event_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            assert!(
                Instant::now() < deadline,
                "subscriber was not evicted as fell_behind"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("stream yields status promptly")
            .expect("stream yields error item")
            .expect_err("fell_behind yields error status without draining 4096 buffered frames");
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert!(stream.next().await.is_none());

        // ServiceShutdown: dropping the publisher channels ends active streams
        // with UNAVAILABLE.
        let (service, channels, _registry) = validator_rpc_service();
        let mut stream = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let active_subs = Arc::clone(&channels.active_tx_and_event_subscribers);
        drop(channels);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while active_subs.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            assert!(
                Instant::now() < deadline,
                "subscriber was not terminated on shutdown"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("stream yields status promptly")
            .expect("stream yields error item")
            .expect_err("shutdown yields UNAVAILABLE");
        assert_eq!(status.code(), tonic::Code::Unavailable);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn executed_tx_termination_wakes_pending_stream_and_aborts_mid_drain() {
        use futures::StreamExt as _;

        // 1. A stream already parked in `stream.next()` wakes up and yields
        // ABORTED when a sequence break arrives.
        let (service, channels, _registry) = validator_rpc_service();
        let mut stream = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        // Consume the eager start tick so the next poll parks on `recv()`.
        let start_frame = stream.next().await.unwrap().unwrap();
        assert!(start_frame.payload.is_none());

        let next_fut = stream.next();
        tokio::pin!(next_fut);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut next_fut)
                .await
                .is_err(),
            "stream should be pending awaiting updates"
        );
        // Sequence break (expected 0, received 2) terminates the waiting stream.
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(2, 6, 1))
            .await
            .unwrap();
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), next_fut)
            .await
            .expect("waiting stream wakes promptly on sequence break")
            .expect("stream yields error item")
            .expect_err("sequence break yields ABORTED");
        assert_eq!(status.code(), tonic::Code::Aborted);
        assert!(stream.next().await.is_none());

        // 2. Mid-drain termination inside `pending_before_start`: buffer two
        // cp-7 txs ahead of cp-6, release cp-6, read the start tick and tx1,
        // then trigger a gap before reading tx2; the next poll must yield
        // ABORTED via `check_terminated()` instead of rendering tx2.
        let (service, channels, _registry) = validator_rpc_service();
        channels
            .next_untouched_checkpoint
            .fetch_max(7, std::sync::atomic::Ordering::SeqCst);
        let mut stream = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(0, 6, 1))
            .await
            .unwrap();
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(1, 7, 1))
            .await
            .unwrap();
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(2, 7, 2))
            .await
            .unwrap();
        // Drive until tx1 and tx2 are buffered in `pending_before_start`.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), stream.next())
                .await
                .is_err()
        );
        channels
            .checkpoint_sender
            .send(dummy_locally_built_cp(6, 51, 1, 1))
            .unwrap();
        let start_frame = stream.next().await.unwrap().unwrap();
        assert!(start_frame.payload.is_none());
        let tx1_frame = stream.next().await.unwrap().unwrap();
        assert!(tx1_frame.payload.is_some());
        // Trigger a sequence break while tx2 is still sitting in `pending_before_start`.
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(5, 7, 1))
            .await
            .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while channels
            .active_tx_and_event_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            assert!(
                Instant::now() < deadline,
                "subscriber was not evicted on gap"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("mid-drain eviction yields promptly")
            .expect("stream yields error item")
            .expect_err("mid-drain eviction aborts before rendering tx2");
        assert_eq!(status.code(), tonic::Code::Aborted);
        assert!(stream.next().await.is_none());

        // 3. `subscribe_events` aborts immediately with ABORTED on SourceGap.
        let (service, channels, _registry) = validator_rpc_service();
        let mut event_stream = service
            .subscribe_events(tonic::Request::new(SubscribeEventsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(0, 6, 1))
            .await
            .unwrap();
        channels
            .executed_tx_sender
            .send(dummy_locally_executed_tx(2, 6, 1))
            .await
            .unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while channels
            .active_tx_and_event_subscribers
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            assert!(
                Instant::now() < deadline,
                "event subscriber was not evicted on gap"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), event_stream.next())
            .await
            .expect("event stream yields status promptly")
            .expect("event stream yields error item")
            .expect_err("event stream yields ABORTED without draining buffered frames");
        assert_eq!(status.code(), tonic::Code::Aborted);
        assert!(event_stream.next().await.is_none());
    }

    #[tokio::test]
    async fn cooperative_stream_yields_across_same_turn_repolls() {
        use crate::metrics::SubscriptionMetrics;
        use futures::StreamExt as _;

        tokio::spawn(async {
            let registry = prometheus::Registry::new();
            let metrics = SubscriptionMetrics::new(&registry).stream_metrics("transaction");

            // Within budget: ready items resolve synchronously in one turn.
            let mut fast = cooperative_with_budget(
                futures::stream::iter([Ok(1u32), Ok(2), Ok(3)]),
                metrics.clone(),
                Duration::from_secs(60),
            );
            std::future::poll_fn(|cx| {
                assert_eq!(
                    fast.as_mut().poll_next(cx).map(|o| o.unwrap().unwrap()),
                    Poll::Ready(1)
                );
                assert_eq!(
                    fast.as_mut().poll_next(cx).map(|o| o.unwrap().unwrap()),
                    Poll::Ready(2)
                );
                assert_eq!(
                    fast.as_mut().poll_next(cx).map(|o| o.unwrap().unwrap()),
                    Poll::Ready(3)
                );
                assert!(matches!(fast.as_mut().poll_next(cx), Poll::Ready(None)));
                Poll::Ready(())
            })
            .await;

            // Exceeding the budget delivers the current item immediately, then
            // exhausts Tokio's coop budget so same-turn re-polls (as in
            // tonic::EncodedBytes + hyper::PipeToSendStream) stay Pending.
            let mut slow = cooperative_with_budget(
                futures::stream::iter([Ok(10u32), Ok(20), Err(tonic::Status::aborted("done"))]),
                metrics,
                Duration::ZERO,
            );
            std::future::poll_fn(|cx| {
                assert_eq!(
                    slow.as_mut().poll_next(cx).map(|o| o.unwrap().unwrap()),
                    Poll::Ready(10)
                );
                assert!(slow.as_mut().poll_next(cx).is_pending());
                // Second poll in the same executor turn must still be Pending.
                assert!(slow.as_mut().poll_next(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            // On the next executor turn, the stream delivers the remaining
            // item, then the terminal error, then ends cleanly.
            assert_eq!(slow.next().await.unwrap().unwrap(), 20);
            assert_eq!(
                slow.next().await.unwrap().unwrap_err().code(),
                tonic::Code::Aborted
            );
            assert!(slow.next().await.is_none());
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn register_distinguishes_at_capacity_from_service_unavailable() {
        let registry = prometheus::Registry::new();
        let (channels, handle) =
            crate::subscription::SubscriptionService::build_for_locally_built_checkpoints(
                &registry,
                Some(25),
                Some(1),
                Some(1),
                Some(SubscriptionTip {
                    checkpoint: 5,
                    network_total_transactions: 50,
                }),
                None,
            );
        let mut service = crate::stub_store::StubStore::new().into_service();
        service.with_subscription_service(handle);

        let _held_stream = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .expect("first subscriber fits within capacity");

        let at_cap = service
            .subscribe_transactions(tonic::Request::new(SubscribeTransactionsRequest::default()))
            .await
            .err()
            .expect("second subscriber exceeds capacity");
        assert_eq!(at_cap.code(), tonic::Code::ResourceExhausted);

        drop(_held_stream);
        drop(channels);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let err = service
                .subscribe_transactions(
                    tonic::Request::new(SubscribeTransactionsRequest::default()),
                )
                .await
                .err();
            if let Some(status) = err
                && status.code() == tonic::Code::Unavailable
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "service did not report UNAVAILABLE after shutdown"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}
