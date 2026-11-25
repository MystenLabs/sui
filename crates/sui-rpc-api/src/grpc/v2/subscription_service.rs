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

use mysten_common::ZipDebugEqIteratorExt;
use std::collections::VecDeque;
use std::sync::Arc;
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
use tokio::sync::mpsc;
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
use crate::subscription::SubscriptionCheckpoint;
use crate::subscription::SubscriptionKind;
use crate::subscription::SubscriptionSpec;
use crate::subscription::SubscriptionUpdate;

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
        let response = Box::pin(async_stream::stream! {
            while let Some(update) = receiver.recv().await {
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
                let yielded_at = Instant::now();
                yield Ok(response);
                stream_metrics.observe_yield_wait(yielded_at.elapsed());
            }
        });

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
        let response = Box::pin(async_stream::stream! {
            let mut boundary: Option<u64> = None;
            let mut entry_checkpoint = None;
            let mut pending_before_start: VecDeque<Arc<LocallyExecutedTransaction>> =
                VecDeque::new();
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
                            let mut response = SubscribeTransactionsResponse::default();
                            response.transaction = Some(render_transaction_message(
                                &service,
                                checkpoint,
                                i as usize,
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
                            let yielded_at = Instant::now();
                            yield Ok(response);
                            stream_metrics.observe_yield_wait(yielded_at.elapsed());
                        }
                    }
                    SubscriptionUpdate::ExecutedTransaction {
                        transaction,
                        watermark_tip,
                        ..
                    } => {
                        let Some(tip) = watermark_tip else {
                            pending_before_start.push_back(transaction);
                            continue;
                        };
                        record_watermark_tick_coverage(
                            &mut boundary,
                            &mut entry_checkpoint,
                            tip.checkpoint,
                            &options,
                        );
                        let mut response = SubscribeTransactionsResponse::default();
                        response.transaction = Some(render_executed_transaction_message(
                            &service,
                            &transaction.transaction,
                            &transaction.object_set,
                            Some(transaction.checkpoint),
                            None,
                            None,
                            &read_mask,
                        ));
                        response.watermark = Some(transaction_tick_watermark(
                            tip.checkpoint,
                            tip.network_total_transactions,
                            boundary,
                        ));
                        stream_metrics.observe_frame(&response, SubscriptionFrameKind::Payload);
                        let yielded_at = Instant::now();
                        yield Ok(response);
                        stream_metrics.observe_yield_wait(yielded_at.elapsed());
                    }
                    SubscriptionUpdate::WatermarkTick { checkpoint: cp, tx_hi } => {
                        record_watermark_tick_coverage(
                            &mut boundary,
                            &mut entry_checkpoint,
                            cp,
                            &options,
                        );
                        let mut response = SubscribeTransactionsResponse::default();
                        response.watermark = Some(transaction_tick_watermark(cp, tx_hi, boundary));
                        stream_metrics.observe_frame(
                            &response,
                            SubscriptionFrameKind::Watermark,
                        );
                        let yielded_at = Instant::now();
                        yield Ok(response);
                        stream_metrics.observe_yield_wait(yielded_at.elapsed());

                        while let Some(transaction) = pending_before_start.pop_front() {
                            let mut response = SubscribeTransactionsResponse::default();
                            response.transaction = Some(render_executed_transaction_message(
                                &service,
                                &transaction.transaction,
                                &transaction.object_set,
                                Some(transaction.checkpoint),
                                None,
                                None,
                                &read_mask,
                            ));
                            response.watermark =
                                Some(transaction_tick_watermark(cp, tx_hi, boundary));
                            stream_metrics
                                .observe_frame(&response, SubscriptionFrameKind::Payload);
                            let yielded_at = Instant::now();
                            yield Ok(response);
                            stream_metrics.observe_yield_wait(yielded_at.elapsed());
                        }
                    }
                }
            }
        });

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
        let response = Box::pin(async_stream::stream! {
            let mut boundary: Option<u64> = None;
            let mut entry_checkpoint = None;
            let mut pending_before_start: VecDeque<(
                Arc<LocallyExecutedTransaction>,
                ExecutedTransactionMatches,
            )> = VecDeque::new();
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
                            let yielded_at = Instant::now();
                            yield Ok(response);
                            stream_metrics.observe_yield_wait(yielded_at.elapsed());
                        }
                    }
                    SubscriptionUpdate::ExecutedTransaction {
                        transaction,
                        matches,
                        watermark_tip,
                    } => {
                        let Some(tip) = watermark_tip else {
                            pending_before_start.push_back((transaction, matches));
                            continue;
                        };
                        record_watermark_tick_coverage(
                            &mut boundary,
                            &mut entry_checkpoint,
                            tip.checkpoint,
                            &options,
                        );
                        let Some(event_indices) = matches.event_indices(&transaction.transaction)
                        else {
                            continue;
                        };
                        for ev in event_indices {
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
                            let yielded_at = Instant::now();
                            yield Ok(response);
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
                        let mut response = SubscribeEventsResponse::default();
                        response.watermark = Some(event_tick_watermark(cp, tx_hi, boundary));
                        stream_metrics.observe_frame(
                            &response,
                            SubscriptionFrameKind::Watermark,
                        );
                        let yielded_at = Instant::now();
                        yield Ok(response);
                        stream_metrics.observe_yield_wait(yielded_at.elapsed());

                        while let Some((transaction, matches)) = pending_before_start.pop_front() {
                            let Some(event_indices) =
                                matches.event_indices(&transaction.transaction)
                            else {
                                continue;
                            };
                            for ev in event_indices {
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
                                response.watermark =
                                    Some(event_tick_watermark(cp, tx_hi, boundary));
                                stream_metrics
                                    .observe_frame(&response, SubscriptionFrameKind::Payload);
                                let yielded_at = Instant::now();
                                yield Ok(response);
                                stream_metrics.observe_yield_wait(yielded_at.elapsed());
                            }
                        }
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
    render_executed_transaction_message(
        service,
        &checkpoint.transactions()[index],
        checkpoint.object_set(),
        Some(checkpoint.summary().sequence_number),
        Some(checkpoint.summary().timestamp_ms),
        Some(index as u64),
        read_mask,
    )
}

fn render_executed_transaction_message(
    service: &RpcService,
    tx: &sui_types::full_checkpoint_content::ExecutedTransaction,
    object_set: &sui_types::full_checkpoint_content::ObjectSet,
    checkpoint: Option<u64>,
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
        message.checkpoint = checkpoint;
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

async fn register(
    service: &RpcService,
    spec: SubscriptionSpec,
) -> Result<
    (
        mpsc::Receiver<SubscriptionUpdate>,
        SubscriptionStreamMetrics,
    ),
    tonic::Status,
> {
    let handle = service
        .subscription_service_handle
        .as_ref()
        .ok_or_else(|| tonic::Status::unimplemented("subscription service not enabled"))?;
    let kind = spec.kind;
    let receiver = handle
        .register_subscription(spec)
        .await
        .ok_or_else(|| tonic::Status::unavailable("subscription service is unavailable"))?;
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
}
