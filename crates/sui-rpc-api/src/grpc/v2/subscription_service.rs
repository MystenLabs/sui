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
//! end: when the subscription actor drops a subscriber (lag or backpressure),
//! the stream simply closes and the client reconnects, backfilling via List.

use std::marker::PhantomData;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Instant;

use bytes::Bytes;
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
use tokio::sync::mpsc;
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
use crate::grpc::v2::ledger_service::get_checkpoint::CheckpointTooLarge;
use crate::grpc::v2::ledger_service::get_checkpoint::render_full_checkpoint;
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
use crate::subscription::SubscriptionCheckpoint;
use crate::subscription::SubscriptionKind;
use crate::subscription::SubscriptionSpec;
use crate::subscription::SubscriptionUpdate;

const SUBSCRIBE_CHECKPOINTS_PATH: &str = "/sui.rpc.v2.SubscriptionService/SubscribeCheckpoints";
const SUBSCRIBE_TRANSACTIONS_PATH: &str = "/sui.rpc.v2.SubscriptionService/SubscribeTransactions";
const SUBSCRIBE_EVENTS_PATH: &str = "/sui.rpc.v2.SubscriptionService/SubscribeEvents";

/// Wire-compatible mirror of `SubscribeCheckpointsResponse` whose `checkpoint`
/// field carries pre-encoded `Checkpoint` protobuf bytes so identical renders
/// skip per-subscriber proto cloning and encoding.
#[derive(prost::Message)]
pub(crate) struct EncodedCheckpointsResponse {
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
    pub(crate) async fn subscribe_checkpoints(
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

        let service = self.clone();
        let max_message_size = service.config.max_checkpoint_message_size();
        let response = Box::pin(async_stream::stream! {
            while let Some(update) = receiver.recv().await {
                let (frame, frame_kind) = match update {
                    SubscriptionUpdate::Matched(matched) => {
                        let cp = matched.checkpoint.summary().sequence_number;
                        let checkpoint = mask_guard
                            .get_or_render(cp, RenderItem::Checkpoint, || {
                                let checkpoint = render_full_checkpoint(
                                    &service,
                                    matched.checkpoint.summary(),
                                    matched.checkpoint.signature(),
                                    matched.checkpoint.contents(),
                                    matched.checkpoint.transactions(),
                                    matched.checkpoint.object_set(),
                                    &read_mask,
                                )?;
                                // A subscription cannot skip a checkpoint, so one whose frame is
                                // too large to send ends the stream. The frame is an
                                // `EncodedCheckpointsResponse`: the cursor in field 1 and the
                                // checkpoint in field 2.
                                let frame_len = prost::encoding::uint64::encoded_len(1, &cp)
                                    + prost::encoding::message::encoded_len(2, &checkpoint);
                                if frame_len > max_message_size {
                                    return Err(CheckpointTooLarge {
                                        sequence_number: cp,
                                        max_message_size,
                                    });
                                }
                                Ok(Bytes::from(checkpoint.encode_to_vec()))
                            })
                            .await;
                        let checkpoint = match checkpoint {
                            Ok(checkpoint) => checkpoint,
                            Err(too_large) => {
                                yield Err(tonic::Status::from(RpcError::from(too_large)));
                                return;
                            }
                        };
                        let frame = EncodedCheckpointsResponse {
                            cursor: Some(cp),
                            checkpoint: Some(checkpoint),
                        };
                        (frame, SubscriptionFrameKind::Payload)
                    }
                    SubscriptionUpdate::WatermarkTick { checkpoint: cp, .. } => (
                        EncodedCheckpointsResponse {
                            cursor: Some(cp),
                            checkpoint: None,
                        },
                        SubscriptionFrameKind::Watermark,
                    ),
                };
                stream_metrics.observe_frame(&frame, frame_kind);
                let yielded_at = Instant::now();
                yield Ok(frame);
                stream_metrics.observe_yield_wait(yielded_at.elapsed());
            }
        });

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

        let service = self.clone();
        let options = QueryOptions::subscription();
        let response = Box::pin(async_stream::stream! {
            let mut boundary: Option<u64> = None;
            let mut entry_checkpoint = None;
            while let Some(update) = receiver.recv().await {
                match update {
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
                                        Ok(Bytes::from(
                                            render_transaction_message(
                                                &service,
                                                checkpoint,
                                                i as usize,
                                                &read_mask,
                                            )
                                            .encode_to_vec(),
                                        ))
                                    },
                                )
                                .await;
                            let payload = match payload {
                                Ok(payload) => payload,
                                Err(too_large) => {
                                    yield Err(tonic::Status::from(RpcError::from(too_large)));
                                    return;
                                }
                            };
                            let frame = EncodedItemResponse {
                                payload: Some(payload),
                                watermark: Some(transaction_item_watermark(
                                    cp,
                                    tx_lo,
                                    i as u64,
                                    boundary,
                                )),
                            };
                            stream_metrics.observe_frame(&frame, SubscriptionFrameKind::Payload);
                            let yielded_at = Instant::now();
                            yield Ok(frame);
                            stream_metrics.observe_yield_wait(yielded_at.elapsed());
                        }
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
                        let yielded_at = Instant::now();
                        yield Ok(frame);
                        stream_metrics.observe_yield_wait(yielded_at.elapsed());
                    }
                }
            }
        });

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

        let service = self.clone();
        let options = QueryOptions::subscription();
        let response = Box::pin(async_stream::stream! {
            let mut boundary: Option<u64> = None;
            let mut entry_checkpoint = None;
            while let Some(update) = receiver.recv().await {
                match update {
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
                                        Ok(Bytes::from(
                                            render_event_message(
                                                &service,
                                                checkpoint,
                                                tx_idx,
                                                ev,
                                                &read_mask,
                                            )
                                            .encode_to_vec(),
                                        ))
                                    },
                                )
                                .await;
                            let payload = match payload {
                                Ok(payload) => payload,
                                Err(too_large) => {
                                    yield Err(tonic::Status::from(RpcError::from(too_large)));
                                    return;
                                }
                            };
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
                            stream_metrics.observe_frame(&frame, SubscriptionFrameKind::Payload);
                            let yielded_at = Instant::now();
                            yield Ok(frame);
                            stream_metrics.observe_yield_wait(yielded_at.elapsed());
                        }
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
                        let yielded_at = Instant::now();
                        yield Ok(frame);
                        stream_metrics.observe_yield_wait(yielded_at.elapsed());
                    }
                }
            }
        });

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

/// Render one `ExecutedTransaction` message from live checkpoint data. The
/// nested-transaction `merge_from` does not set `checkpoint` / `timestamp`
/// (the checkpoint-level merge does), so set them here, along with
/// `balance_changes` which needs the checkpoint's `ObjectSet`.
fn render_transaction_message(
    service: &RpcService,
    checkpoint: &SubscriptionCheckpoint,
    index: usize,
    read_mask: &FieldMaskTree,
) -> ExecutedTransaction {
    let object_set = checkpoint.object_set();
    let tx = &checkpoint.transactions()[index];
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
        message.checkpoint = Some(checkpoint.summary().sequence_number);
    }
    if read_mask.contains(ExecutedTransaction::TIMESTAMP_FIELD) {
        message.timestamp = Some(sui_rpc::proto::timestamp_ms_to_proto(
            checkpoint.summary().timestamp_ms,
        ));
    }
    if read_mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD) {
        message.balance_changes = derive_balance_changes_2(&tx.effects, object_set)
            .into_iter()
            .map(Into::into)
            .collect();
    }
    if read_mask.contains(ExecutedTransaction::TRANSACTION_INDEX_FIELD) {
        message.transaction_index = Some(index as u64);
    }

    message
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

pub(crate) fn compile_transaction_filter(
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

fn render_event_message(
    service: &RpcService,
    checkpoint: &SubscriptionCheckpoint,
    tx_idx: u32,
    ev: u32,
    read_mask: &FieldMaskTree,
) -> ProtoEvent {
    let cp = checkpoint.summary().sequence_number;
    let tx = &checkpoint.transactions()[tx_idx as usize];
    let event = &tx
        .events
        .as_ref()
        .expect("matched event implies events")
        .data[ev as usize];
    let render_context = RenderContext::new(&service.reader, Some(checkpoint.object_set()));
    let mut proto_event = service.render_event_to_proto(event, read_mask, &render_context);
    if read_mask.contains(ProtoEvent::CHECKPOINT_FIELD.name) {
        proto_event.checkpoint = Some(cp);
    }
    if read_mask.contains(ProtoEvent::TRANSACTION_DIGEST_FIELD.name) {
        proto_event.transaction_digest = Some(tx.effects.transaction_digest().base58_encode());
    }
    if read_mask.contains(ProtoEvent::TRANSACTION_INDEX_FIELD.name) {
        proto_event.transaction_index = Some(tx_idx as u64);
    }
    if read_mask.contains(ProtoEvent::EVENT_INDEX_FIELD.name) {
        proto_event.event_index = Some(ev);
    }
    proto_event
}

/// Registers `spec` with the subscription service and interns `read_mask` in the render cache.
async fn register(
    service: &RpcService,
    spec: SubscriptionSpec,
    read_mask: &FieldMaskTree,
) -> Result<
    (
        mpsc::Receiver<SubscriptionUpdate>,
        SubscriptionStreamMetrics,
        MaskGuard,
    ),
    tonic::Status,
> {
    let kind = spec.kind;
    let (receiver, stream_metrics) = register_subscription(service, spec).await?;
    let state = service
        .subscription_service
        .as_ref()
        .expect("register_subscription checked the subscription service");
    let mask_guard = state.render_cache.register_mask(kind, read_mask);
    Ok((receiver, stream_metrics, mask_guard))
}

/// Registers `spec` with the subscription service, without a render cache entry.
pub(crate) async fn register_subscription(
    service: &RpcService,
    spec: SubscriptionSpec,
) -> Result<
    (
        mpsc::Receiver<SubscriptionUpdate>,
        SubscriptionStreamMetrics,
    ),
    tonic::Status,
> {
    let state = service
        .subscription_service
        .as_ref()
        .ok_or_else(|| tonic::Status::unimplemented("subscription service not enabled"))?;
    let kind = spec.kind;
    let receiver = state
        .handle
        .register_subscription(spec)
        .await
        .ok_or_else(|| tonic::Status::unavailable("subscription service is unavailable"))?;
    Ok((receiver, state.handle.stream_metrics(kind)))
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
}
