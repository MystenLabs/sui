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
//! stream with a gRPC status (`RESOURCE_EXHAUSTED` for slow consumers,
//! `ABORTED` for source gaps or lag, `UNAVAILABLE` on shutdown), and the client
//! reconnects and backfills via List.

use futures::Stream;
use mysten_common::ZipDebugEqIteratorExt;
use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;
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
use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsResponse;
use sui_rpc::proto::sui::rpc::v2::SubscribeEventsRequest;
use sui_rpc::proto::sui::rpc::v2::SubscribeEventsResponse;
use sui_rpc::proto::sui::rpc::v2::SubscribeTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::SubscribeTransactionsResponse;
use sui_rpc::proto::sui::rpc::v2::TransactionFilter;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc::proto::sui::rpc::v2::subscription_service_server::SubscriptionService;
use sui_types::balance_change::derive_balance_changes_2;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::full_checkpoint_content::LocallyExecutedTransaction;
use tonic::codegen::BoxStream;

use crate::RpcError;
use crate::RpcService;
use crate::grpc::v2::render::RenderContext;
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

#[tonic::async_trait]
impl SubscriptionService for RpcService {
    async fn subscribe_checkpoints(
        &self,
        request: tonic::Request<SubscribeCheckpointsRequest>,
    ) -> Result<tonic::Response<BoxStream<SubscribeCheckpointsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let read_mask = read_mask_defaults::validate_read_mask::<Checkpoint>(
            request.read_mask,
            read_mask_defaults::CHECKPOINT,
        )?;
        let query = compile_transaction_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics) = register(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Checkpoints,
                query,
            },
        )
        .await?;

        let service = self.clone();
        let yield_metrics = stream_metrics.clone();
        let response = cooperative(
            async_stream::stream! {
                let status = loop {
                    let update = match receiver.recv().await {
                        Ok(update) => update,
                        Err(reason) => break termination_status(reason),
                    };
                    let mut response = SubscribeCheckpointsResponse::default();
                    let frame_kind = match update {
                        SubscriptionUpdate::Matched(matched) => {
                            let cp = matched.checkpoint.summary().sequence_number;
                            response.cursor = Some(cp);
                            response.checkpoint = Some(render_checkpoint_message(
                                &service,
                                &matched.checkpoint,
                                &read_mask,
                            ));
                            SubscriptionFrameKind::Payload
                        }
                        SubscriptionUpdate::WatermarkTick { checkpoint: cp, .. } => {
                            response.cursor = Some(cp);
                            SubscriptionFrameKind::Watermark
                        }
                        SubscriptionUpdate::ExecutedTransaction { .. } => {
                            unreachable!("checkpoint subscriptions only receive checkpoint updates")
                        }
                    };
                    stream_metrics.observe_frame(&response, frame_kind);
                    yield Ok(response);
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
    ) -> Result<tonic::Response<BoxStream<SubscribeTransactionsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let read_mask = read_mask_defaults::validate_read_mask::<ExecutedTransaction>(
            request.read_mask,
            read_mask_defaults::TRANSACTION,
        )?;
        let query = compile_transaction_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics) = register(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Transactions,
                query,
            },
        )
        .await?;

        let service = self.clone();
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
                                let mut response = SubscribeTransactionsResponse::default();
                                response.transaction = Some(render_executed_transaction_message(
                                    &service,
                                    &checkpoint.transactions()[i as usize],
                                    checkpoint.object_set(),
                                    cp,
                                    Some(checkpoint.summary().timestamp_ms),
                                    Some(i as u64),
                                    &read_mask,
                                ));
                                response.watermark = Some(transaction_item_watermark(
                                    cp,
                                    tx_lo,
                                    i as u64,
                                    boundary,
                                ));
                                stream_metrics.observe_frame(
                                    &response,
                                    SubscriptionFrameKind::Payload,
                                );
                                yield Ok(response);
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
                            let mut response = SubscribeTransactionsResponse::default();
                            response.watermark =
                                Some(transaction_tick_watermark(cp, tx_hi, boundary));
                            stream_metrics.observe_frame(
                                &response,
                                SubscriptionFrameKind::Watermark,
                            );
                            yield Ok(response);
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
                            let mut response = SubscribeTransactionsResponse::default();
                            response.transaction = Some(render_executed_transaction_message(
                                &service,
                                &transaction.transaction,
                                &transaction.object_set,
                                transaction.checkpoint,
                                None,
                                None,
                                &read_mask,
                            ));
                            response.watermark = Some(transaction_tick_watermark(
                                tip.checkpoint,
                                tip.network_total_transactions,
                                boundary,
                            ));
                            stream_metrics.observe_frame(
                                &response,
                                SubscriptionFrameKind::Payload,
                            );
                            yield Ok(response);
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
    ) -> Result<tonic::Response<BoxStream<SubscribeEventsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let read_mask = read_mask_defaults::validate_read_mask::<ProtoEvent>(
            request.read_mask,
            read_mask_defaults::EVENT,
        )?;
        let query = compile_event_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics) = register(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Events,
                query,
            },
        )
        .await?;

        let service = self.clone();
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
                                let proto_event = render_event_message(
                                    &service,
                                    tx,
                                    checkpoint.object_set(),
                                    cp,
                                    Some(tx_idx as u64),
                                    ev,
                                    &read_mask,
                                );
                                let mut response = SubscribeEventsResponse::default();
                                response.event = Some(proto_event);
                                response.watermark = Some(event_item_watermark(
                                    cp,
                                    tx_lo,
                                    tx_idx as u64,
                                    ev,
                                    boundary,
                                ));
                                stream_metrics.observe_frame(
                                    &response,
                                    SubscriptionFrameKind::Payload,
                                );
                                yield Ok(response);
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
                            let mut response = SubscribeEventsResponse::default();
                            response.watermark = Some(event_tick_watermark(cp, tx_hi, boundary));
                            stream_metrics.observe_frame(
                                &response,
                                SubscriptionFrameKind::Watermark,
                            );
                            yield Ok(response);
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
                                let proto_event = render_event_message(
                                    &service,
                                    &transaction.transaction,
                                    &transaction.object_set,
                                    transaction.checkpoint,
                                    None,
                                    ev,
                                    &read_mask,
                                );
                                let mut response = SubscribeEventsResponse::default();
                                response.event = Some(proto_event);
                                response.watermark = Some(event_tick_watermark(
                                    tip.checkpoint,
                                    tip.network_total_transactions,
                                    boundary,
                                ));
                                stream_metrics
                                    .observe_frame(&response, SubscriptionFrameKind::Payload);
                                yield Ok(response);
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
        SubscriptionTerminationReason::SlowConsumer => {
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
) -> Result<(SubscriptionReceiver, SubscriptionStreamMetrics), tonic::Status> {
    let handle = service
        .subscription_service_handle
        .as_ref()
        .ok_or_else(|| tonic::Status::unimplemented("subscription service not enabled"))?;
    let kind = spec.kind;
    let receiver = handle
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
    let stream_metrics = handle.stream_metrics(kind);
    Ok((receiver, stream_metrics))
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
        assert!(frame0.transaction.is_none());
        assert_eq!(frame0.watermark.as_ref().unwrap().checkpoint, Some(6));

        let frame1 = stream.next().await.unwrap().unwrap();
        let got1 = frame1.transaction.unwrap();
        assert_eq!(got1.digest.as_deref(), Some(d1.as_str()));
        assert_eq!(got1.checkpoint, Some(7));
        assert_eq!(got1.timestamp, None);
        assert_eq!(got1.transaction_index, None);
        assert_eq!(frame1.watermark.as_ref().unwrap().checkpoint, Some(6));

        let frame2 = stream.next().await.unwrap().unwrap();
        let got2 = frame2.transaction.unwrap();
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
        // subscriber channel (`slow_consumer` termination).
        let slow_consumer = registry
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
                        .any(|l| l.name() == "reason" && l.value() == "slow_consumer")
            })
            .map(|metric| metric.get_counter().value() as u64)
            .sum::<u64>();
        assert_eq!(slow_consumer, 0);
    }

    #[tokio::test]
    async fn executed_tx_eviction_aborts_stream_immediately_with_grpc_status() {
        use futures::StreamExt as _;

        // SlowConsumer: overflow the per-tx channel without polling, then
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
                "subscriber was not evicted as slow_consumer"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("stream yields status promptly")
            .expect("stream yields error item")
            .expect_err("slow consumer yields error status without draining 4096 buffered frames");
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
        assert!(start_frame.transaction.is_none());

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
        assert!(start_frame.transaction.is_none());
        let tx1_frame = stream.next().await.unwrap().unwrap();
        assert!(tx1_frame.transaction.is_some());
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
