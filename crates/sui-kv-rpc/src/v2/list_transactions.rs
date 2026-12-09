// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use prost::Message;
use sui_inverted_index::ScanStop;
use sui_kvstore::TransactionData;
use sui_kvstore::TxSeqDigestData;
use sui_kvstore::tables::tx_seq_digest;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::ListTransactionsRequest;
use sui_rpc::proto::sui::rpc::v2::ListTransactionsResponse;
use sui_rpc::proto::sui::rpc::v2::QueryEnd;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc_api::RpcError;
use sui_rpc_api::ledger_history::checkpoint_positions::CheckpointPositions;
use sui_rpc_api::ledger_history::cursor::LedgerPoint;
use sui_rpc_api::ledger_history::cursor::Position;
use sui_rpc_api::ledger_history::query_options::QueryOptions;
use sui_rpc_api::ledger_history::query_options::ResolvedCheckpointRange;
use sui_rpc_api::ledger_history::query_options::ResolvedScan;
use sui_rpc_api::ledger_history::query_options::validate_checkpoint_bounds;
use sui_rpc_api::ledger_history::watermark::RangeEnd;
use sui_rpc_api::ledger_history::watermark::ScanTerminal;
use sui_rpc_api::ledger_history::watermark::advance_covered_bound_before_checkpoint;
use sui_rpc_api::ledger_history::watermark::boundary_watermark;
use sui_rpc_api::ledger_history::watermark::item_watermark;
use sui_types::digests::TransactionDigest;
use tracing::Instrument;
use tracing::debug_span;
use tracing::info;

use crate::bigtable_client::BigTableClient;
use crate::config::PipelineStage;
use crate::object_cache::ObjectMap;
use crate::operation::QueryContext;
use crate::pipeline::InputOrderEmitter;
use crate::pipeline::RenderAheadError;
use crate::pipeline::ResolvedScanStop;
use crate::pipeline::ResolvedWatermarked;
use crate::pipeline::SeekUnit;
use crate::pipeline::Watermarked;
use crate::pipeline::pipelined_chunks;
use crate::pipeline::render_ahead;
use crate::pipeline::resolve_scan_watermarks;
use crate::pipeline::take_items;
use crate::render::transaction_to_response;
use crate::resolve;
use crate::resolve::compute_object_keys;
use crate::resolve::needs_transaction_objects;
use crate::resolve::transaction_columns;
use crate::v2::get_transaction::validate_read_mask;

pub(crate) type ListTransactionsStream =
    BoxStream<'static, Result<ListTransactionsResponse, RpcError>>;
type TransactionWithObjectsStreamItem = (u64, u32, Box<TransactionData>, ObjectMap);
enum TransactionListItem {
    Digest(TxSeqDigestData),
    Full(TransactionWithObjectsStreamItem),
}

enum RenderedTransactionItem {
    Digest(TxSeqDigestData),
    Full {
        tx_seq: u64,
        checkpoint: u64,
        tx_offset: u32,
        executed: Box<ExecutedTransaction>,
        render_elapsed: Duration,
    },
}

pub(crate) async fn list_transactions(
    ctx: QueryContext,
    request: ListTransactionsRequest,
) -> Result<ListTransactionsStream, RpcError> {
    let started = Instant::now();
    let filtered = request.filter.is_some();
    let client: BigTableClient = ctx.client().clone();
    let resolver: crate::PackageResolver = ctx.package_resolver().clone();
    let checkpoint_hi_exclusive = ctx.checkpoint_hi_exclusive();
    let lh = ctx.ledger_history();
    let endpoint = lh.list_transactions();
    let tx_seq_digest_stage = ctx.stage(PipelineStage::TxSeqDigest);
    let transactions_stage = ctx.stage(PipelineStage::Transactions);
    let objects_stage = ctx.stage(PipelineStage::Objects);

    let (start_checkpoint, end_checkpoint) = (request.start_checkpoint, request.end_checkpoint);
    validate_checkpoint_bounds(start_checkpoint, end_checkpoint)?;
    let positions = CheckpointPositions::from_transactions_request(&request)?;
    let read_mask = validate_read_mask(request.read_mask)?;
    let needs_objects = needs_transaction_objects(&read_mask);
    let render_transaction_contents = should_render_transaction_contents(&read_mask);
    let resolution = transaction_resolution(needs_objects, render_transaction_contents);
    let options = QueryOptions::transactions_from_proto(
        request.options.as_ref(),
        endpoint.default_limit_items,
        endpoint.max_limit_items,
    )?;
    // Compiled before the range resolves, so an invalid filter is `InvalidArgument` even for a
    // request that leaves nothing to scan.
    let filter_query = request
        .filter
        .as_ref()
        .map(|filter| ctx.transaction_filter_query(filter))
        .transpose()?;
    let checkpoint_range = ResolvedCheckpointRange::from_request(
        start_checkpoint,
        end_checkpoint,
        checkpoint_hi_exclusive,
        &options,
    )?;
    let limit_items = options.limit_items;
    let ordering = options.ordering;
    let direction = options.scan_direction();

    let (tx_range, range_end) = resolve_tx_range(&client, checkpoint_range, &positions, &options)
        .instrument(debug_span!("resolve_tx_range"))
        .await?;
    let exhaustion = tx_range.exhaustion;
    let entry_checkpoint = tx_range.entry_checkpoint;
    let tx_range = tx_range.range();
    let (scan_start_tx_seq, scan_end_tx_seq) = (tx_range.start, tx_range.end);

    if tx_range.is_empty() {
        info!(
            client_ip = ctx.client_identity().client_ip_field(),
            upstream_request_id = ctx.client_identity().upstream_request_id.as_deref(),
            start_checkpoint,
            end_checkpoint,
            scan_start_tx_seq,
            scan_end_tx_seq,
            filtered,
            limit_items,
            ?ordering,
            elapsed_ms = started.elapsed().as_millis(),
            "list_transactions: empty range"
        );
        // An empty scan still surfaces its terminal cursor. Its natural end claims the window's
        // edge, which the cursor that left nothing to scan vouches for, unless the window itself
        // is empty.
        let response = range_end_response(range_end, None)?.0;
        return Ok(async_stream::try_stream! {
            ctx.inc_stream_watermark_frames();
            ctx.observe_stream_first_frame_latency(resolution, started.elapsed());
            let yield_started = Instant::now();
            yield response;
            ctx.observe_stream_frame_yield_wait(resolution, yield_started.elapsed());
        }
        .boxed());
    }

    // Stage 1: discover tx_seq_digest rows for the requested response.
    // Filtered requests are sparse bitmap hits and still use chunked
    // multi_get lookups. Unfiltered requests scan the dense tx_seq_digest
    // keyspace directly, bounded by limit_items.
    let digest_stream: BoxStream<'static, Result<Watermarked<TxSeqDigestData>, ScanStop>> =
        if let Some(query) = filter_query {
            let spec = ctx.tx_bitmap_spec();
            let scan_budget = ctx.ledger_history().bitmap_bucket_budget_tx();
            let seq_stream = client.eval_bitmap_query_stream(
                query,
                tx_range.clone(),
                spec,
                options.scan_direction(),
                scan_budget,
                ctx.bitmap_skip_policy(),
                ctx.watermark_pacing(exhaustion),
                ctx.bitmap_scan_observer(),
            );
            let seq_stream = take_items(seq_stream, limit_items);
            pipelined_chunks(
                seq_stream,
                tx_seq_digest_stage.max_seeks_per_read,
                tx_seq_digest_stage.concurrency,
                tx_seq_digest_stage.min_seeks_per_split_read,
                SeekUnit::BucketRun {
                    group: |seq: &u64| tx_seq_digest::forward_bucket_id(*seq),
                    key: |seq: &u64| *seq,
                    max_keys_per_read: tx_seq_digest_stage
                        .max_keys_per_read
                        .expect("tx-seq-digest reads have a key cap"),
                },
                {
                    let client = client.clone();
                    move |seqs| {
                        let client = client.clone();
                        async move {
                            fetch_tx_seq_digests(client, seqs)
                                .await
                                .map(|s| s.map_err(ScanStop::Fault).boxed())
                                .map_err(ScanStop::Fault)
                        }
                    }
                },
            )
        } else {
            scan_tx_seq_digests(client.clone(), tx_range.clone(), limit_items, &options).await?
        };

    let transaction_stream: BoxStream<'static, Result<Watermarked<TransactionListItem>, ScanStop>> =
        if render_transaction_contents {
            let columns: Arc<[&'static str]> = transaction_columns(&read_mask).into();

            // Stage 3: Watermarked<TxSeqDigestData> ->
            // Watermarked<(tx_seq, TransactionData)>.
            let tx_stream = pipelined_chunks(
                digest_stream,
                transactions_stage.max_seeks_per_read,
                transactions_stage.concurrency,
                transactions_stage.min_seeks_per_split_read,
                SeekUnit::Item,
                {
                    let client = client.clone();
                    let columns = columns.clone();
                    move |rows| {
                        let client = client.clone();
                        let columns = columns.clone();
                        async move {
                            fetch_transactions(client, columns, rows)
                                .await
                                .map(|s| s.map_err(ScanStop::Fault).boxed())
                                .map_err(ScanStop::Fault)
                        }
                    }
                },
            );

            // Stage 4: + ObjectMap. Object refs are precomputed per Item; Frontier
            // watermarks pass through pipelined_keyed_batches unchanged.
            resolve::with_object_maps(
                tx_stream,
                client.clone(),
                objects_stage,
                needs_objects,
                |(_, _, tx): &(u64, u32, TransactionData)| {
                    compute_object_keys(tx).into_iter().collect()
                },
            )
            .map_ok(|marked| {
                marked.map_item(|((seq, offset, tx), objects)| {
                    TransactionListItem::Full((seq, offset, Box::new(tx), objects))
                })
            })
            .boxed()
        } else {
            digest_stream
                .map_ok(|marked| marked.map_item(TransactionListItem::Digest))
                .boxed()
        };
    let transaction_stream = resolve_scan_watermarks(
        transaction_stream,
        client.tx_wm_resolver(direction),
        std::convert::identity,
    );
    let mut rendered_stream = render_ahead(transaction_stream, endpoint.render_ahead, {
        let read_mask = read_mask.clone();
        let resolver = resolver.clone();
        move |item| {
            let read_mask = read_mask.clone();
            let resolver = resolver.clone();
            async move {
                Ok::<_, RpcError>(match item {
                    TransactionListItem::Digest(row) => RenderedTransactionItem::Digest(row),
                    TransactionListItem::Full((tx_seq, tx_offset, tx_data, objects)) => {
                        let checkpoint = tx_data.checkpoint_number;
                        let render_started = Instant::now();
                        let executed =
                            transaction_to_response(*tx_data, &read_mask, &objects, &resolver)
                                .await?;
                        RenderedTransactionItem::Full {
                            tx_seq,
                            checkpoint,
                            tx_offset,
                            executed: Box::new(executed),
                            render_elapsed: render_started.elapsed(),
                        }
                    }
                })
            }
        }
    });

    Ok(async_stream::try_stream! {
        let mut emitted = 0usize;
        let mut first_frame_emitted = false;
        let mut covered_checkpoint_bound: Option<u64> = None;
        let terminal_reason = loop {
            let Some(item) = ctx
                .next_response_item(resolution, &mut rendered_stream)
                .await
            else {
                let (response, reason) = range_end_response(range_end, covered_checkpoint_bound)?;
                ctx.inc_stream_watermark_frames();
                if !first_frame_emitted {
                    ctx.observe_stream_first_frame_latency(resolution, started.elapsed());
                }
                let yield_started = Instant::now();
                yield response;
                ctx.observe_stream_frame_yield_wait(resolution, yield_started.elapsed());
                break reason;
            };
            match item {
                Ok(ResolvedWatermarked::Item(item)) => {
                    let (tx_seq, item_checkpoint, tx_offset) = match &item {
                        RenderedTransactionItem::Digest(row) => {
                            (row.tx_sequence_number, row.checkpoint_number, row.tx_offset)
                        }
                        RenderedTransactionItem::Full {
                            tx_seq,
                            checkpoint,
                            tx_offset,
                            ..
                        } => (*tx_seq, *checkpoint, *tx_offset),
                    };
                    covered_checkpoint_bound = advance_covered_bound_before_checkpoint(
                        covered_checkpoint_bound,
                        item_checkpoint,
                        entry_checkpoint,
                        &options,
                    );
                    let watermark = item_watermark(
                        Position::Transactions {
                            tx_seq,
                            public_position: LedgerPoint::transaction(
                                item_checkpoint,
                                tx_offset as u64,
                            ),
                        },
                        direction,
                        covered_checkpoint_bound,
                    );
                    let mut response = match item {
                        RenderedTransactionItem::Digest(row) => {
                            let render_started = Instant::now();
                            let response =
                                transaction_response_from_tx_seq_digest(row, &read_mask, watermark);
                            ctx.observe_response_render(resolution, render_started.elapsed());
                            response
                        }
                        RenderedTransactionItem::Full {
                            tx_offset,
                            executed,
                            render_elapsed,
                            ..
                        } => {
                            ctx.observe_response_render(resolution, render_elapsed);
                            transaction_item_response(
                                watermark,
                                *executed,
                                tx_offset,
                                &read_mask,
                            )
                        }
                    };
                    emitted += 1;
                    let item_limit = emitted == limit_items;
                    if item_limit {
                        let mut end = QueryEnd::default();
                        end.reason = Some(QueryEndReason::ItemLimit as i32);
                        response.end = Some(end);
                    }
                    ctx.observe_response_page_bytes(resolution, response.encoded_len());
                    if !first_frame_emitted {
                        ctx.observe_stream_first_frame_latency(resolution, started.elapsed());
                        first_frame_emitted = true;
                    }
                    let yield_started = Instant::now();
                    yield response;
                    ctx.observe_stream_frame_yield_wait(resolution, yield_started.elapsed());
                    if item_limit {
                        break QueryEndReason::ItemLimit;
                    }
                }
                Ok(ResolvedWatermarked::Watermark { position, frontier }) => {
                    let watermark = transaction_frontier_watermark(
                        &options,
                        entry_checkpoint,
                        &mut covered_checkpoint_bound,
                        position,
                        frontier,
                    );
                    let response = watermark_response(watermark);
                    ctx.inc_stream_watermark_frames();
                    if !first_frame_emitted {
                        ctx.observe_stream_first_frame_latency(resolution, started.elapsed());
                        first_frame_emitted = true;
                    }
                    let yield_started = Instant::now();
                    yield response;
                    ctx.observe_stream_frame_yield_wait(resolution, yield_started.elapsed());
                }
                Err(RenderAheadError::Upstream(stop)) => {
                    let response = terminal_response_from_scan_stop(
                        stop,
                        &options,
                        entry_checkpoint,
                        &mut covered_checkpoint_bound,
                    )?;
                    ctx.inc_stream_watermark_frames();
                    if !first_frame_emitted {
                        ctx.observe_stream_first_frame_latency(resolution, started.elapsed());
                    }
                    let yield_started = Instant::now();
                    yield response;
                    ctx.observe_stream_frame_yield_wait(resolution, yield_started.elapsed());
                    break QueryEndReason::ScanLimit;
                }
                Err(RenderAheadError::Render(error)) => Err(error)?,
            }
        };

        info!(
            client_ip = ctx.client_identity().client_ip_field(),
            upstream_request_id = ctx.client_identity().upstream_request_id.as_deref(),
            start_checkpoint,
            end_checkpoint,
            scan_start_tx_seq,
            scan_end_tx_seq,
            filtered,
            limit_items,
            ?ordering,
            emitted,
            ?terminal_reason,
            elapsed_ms = started.elapsed().as_millis(),
            "list_transactions: done"
        );
    }
    .boxed())
}

/// Wrap a constructed `Watermark` as a progress-only wire frame.
fn watermark_response(watermark: Watermark) -> ListTransactionsResponse {
    let mut response = ListTransactionsResponse::default();
    response.watermark = Some(watermark);
    response
}

/// The Boundary watermark of a transaction scan frontier at `position`,
/// placed as `frontier` (see [`ResolvedScanStop`]).
fn transaction_frontier_watermark(
    options: &QueryOptions,
    entry_checkpoint: u64,
    covered_checkpoint_bound: &mut Option<u64>,
    position: u64,
    frontier: LedgerPoint,
) -> Watermark {
    *covered_checkpoint_bound = advance_covered_bound_before_checkpoint(
        *covered_checkpoint_bound,
        frontier.checkpoint,
        entry_checkpoint,
        options,
    );
    boundary_watermark(
        Position::Transactions {
            tx_seq: position,
            public_position: frontier,
        },
        *covered_checkpoint_bound,
    )
}

fn terminal_response_from_scan_stop(
    stop: ResolvedScanStop<u64>,
    options: &QueryOptions,
    entry_checkpoint: u64,
    covered_checkpoint_bound: &mut Option<u64>,
) -> Result<ListTransactionsResponse, RpcError> {
    let (position, frontier) = stop.into_scan_limit()?;
    let terminal = ScanTerminal::ScanLimit {
        watermark: transaction_frontier_watermark(
            options,
            entry_checkpoint,
            covered_checkpoint_bound,
            position,
            frontier,
        ),
    };
    let reason = terminal.reason()?;
    Ok(end_response(
        terminal.into_watermark(*covered_checkpoint_bound),
        reason,
    ))
}

async fn scan_tx_seq_digests(
    client: BigTableClient,
    range: std::ops::Range<u64>,
    limit: usize,
    options: &QueryOptions,
) -> Result<BoxStream<'static, Result<Watermarked<TxSeqDigestData>, ScanStop>>, RpcError> {
    let rows = client
        .scan_tx_seq_digests_stream(range, options.scan_direction(), limit)
        .await?;
    Ok(rows
        .map_ok(Watermarked::Item)
        .map_err(ScanStop::Fault)
        .boxed())
}

async fn fetch_tx_seq_digests(
    client: BigTableClient,
    seqs: Vec<u64>,
) -> Result<BoxStream<'static, Result<TxSeqDigestData, anyhow::Error>>, anyhow::Error> {
    if seqs.is_empty() {
        return Ok(futures::stream::empty().boxed());
    }
    // The permit lives inside the stream returned by `BigTableClient::
    // resolve_tx_digests_stream` and drops with that stream — propagated
    // through to the stream we return below.
    let digest_stream = client.resolve_tx_digests_stream(seqs.clone()).await?;
    Ok(async_stream::try_stream! {
        let mut emitter: InputOrderEmitter<u64, TxSeqDigestData> =
            InputOrderEmitter::new(seqs);
        futures::pin_mut!(digest_stream);
        while let Some(row) = digest_stream.next().await {
            let row = row?;
            for v in emitter.push(
                row.tx_sequence_number,
                row,
                "list_transactions: transaction digest lookup",
            )? {
                yield v;
            }
        }
        for v in emitter.finish("list_transactions: missing selected transaction digest")? {
            yield v;
        }
    }
    .boxed())
}

async fn fetch_transactions(
    client: BigTableClient,
    columns: Arc<[&'static str]>,
    rows: Vec<TxSeqDigestData>,
) -> Result<BoxStream<'static, Result<(u64, u32, TransactionData), anyhow::Error>>, anyhow::Error> {
    if rows.is_empty() {
        return Ok(futures::stream::empty().boxed());
    }
    let column_filter = BigTableClient::column_filter(&columns);
    let digests: Vec<TransactionDigest> = rows.iter().map(|row| row.digest).collect();
    // Map each digest back to its (tx_sequence_number, within-checkpoint offset)
    // so the output can carry them alongside the tx body as it arrives.
    let meta_by_digest: HashMap<TransactionDigest, (u64, u32)> = rows
        .iter()
        .map(|row| (row.digest, (row.tx_sequence_number, row.tx_offset)))
        .collect();
    let tx_stream = client
        .get_transactions_stream(digests.clone(), Some(column_filter))
        .await?;
    Ok(async_stream::try_stream! {
        let mut emitter: InputOrderEmitter<TransactionDigest, (u64, u32, TransactionData)> =
            InputOrderEmitter::new(digests);
        futures::pin_mut!(tx_stream);
        while let Some(row) = tx_stream.next().await {
            let (digest, tx) = row?;
            let (seq, offset) = meta_by_digest.get(&digest).copied().ok_or_else(|| {
                anyhow::anyhow!("list_transactions: unexpected transaction body row {digest}")
            })?;
            for v in emitter.push(
                digest,
                (seq, offset, tx),
                "list_transactions: transaction body lookup",
            )? {
                yield v;
            }
        }
        for v in emitter.finish("list_transactions: missing selected transaction body")? {
            yield v;
        }
    }
    .boxed())
}

fn transaction_resolution(needs_objects: bool, render_transaction_contents: bool) -> &'static str {
    match (needs_objects, render_transaction_contents) {
        (true, _) => "full_objects",
        (false, true) => "full",
        (false, false) => "digest",
    }
}

fn should_render_transaction_contents(read_mask: &FieldMaskTree) -> bool {
    // `digest`, `checkpoint`, and `transaction_index` are all available from the
    // tx_seq_digest index row, so a mask limited to them skips the full
    // transaction fetch.
    let paths = read_mask.to_field_mask().paths;
    paths.is_empty()
        || paths.len() > 3
        || paths.iter().any(|path| {
            path != ExecutedTransaction::DIGEST_FIELD.name
                && path != ExecutedTransaction::CHECKPOINT_FIELD.name
                && path != ExecutedTransaction::TRANSACTION_INDEX_FIELD.name
        })
}

fn transaction_response_from_tx_seq_digest(
    row: TxSeqDigestData,
    read_mask: &FieldMaskTree,
    watermark: Watermark,
) -> ListTransactionsResponse {
    let mut transaction = ExecutedTransaction::default();
    if read_mask.contains(ExecutedTransaction::DIGEST_FIELD.name) {
        transaction.digest = Some(row.digest.to_string());
    }
    if read_mask.contains(ExecutedTransaction::CHECKPOINT_FIELD.name) {
        transaction.checkpoint = Some(row.checkpoint_number);
    }

    transaction_item_response(watermark, transaction, row.tx_offset, read_mask)
}

/// Determine the tx_sequence_number scan window from the logical checkpoint
/// bounds, narrowed to the request's `positions`, along with where the scan
/// ends (see [`ResolvedScan::range_end`]). The checkpoint window is already
/// clamped to indexed history; cursor bounds apply when resolving the scan.
/// Filtered scans are additionally bounded at runtime by the per-request
/// bitmap bucket budget; that limit surfaces as SCAN_LIMIT, not as an
/// up-front cp-range clamp.
async fn resolve_tx_range(
    client: &BigTableClient,
    cp_range: ResolvedCheckpointRange,
    positions: &CheckpointPositions,
    options: &QueryOptions,
) -> Result<(ResolvedScan<u64>, RangeEnd), RpcError> {
    let boundary = client
        .checkpoint_tx_boundaries(positions.boundary_checkpoints(&cp_range.range))
        .await?;
    let window = positions.transaction_window(&cp_range.range, boundary)?;
    let resolved = ResolvedScan::<u64>::resolve(cp_range, window.clone(), options)?;
    let range_end = resolved.range_end(&window, options, |tx_seq, point| Position::Transactions {
        tx_seq,
        public_position: point,
    });
    Ok((resolved, range_end))
}

fn transaction_item_response(
    watermark: Watermark,
    mut transaction: ExecutedTransaction,
    tx_offset: u32,
    read_mask: &FieldMaskTree,
) -> ListTransactionsResponse {
    // The within-checkpoint position rides on the `ExecutedTransaction` rather
    // than the response frame; populate it only when the read mask requests it.
    if read_mask.contains(ExecutedTransaction::TRANSACTION_INDEX_FIELD.name) {
        transaction.transaction_index = Some(tx_offset as u64);
    }

    let mut response = ListTransactionsResponse::default();
    response.transaction = Some(transaction);
    response.watermark = Some(watermark);
    response
}

fn end_response(watermark: Watermark, reason: QueryEndReason) -> ListTransactionsResponse {
    let mut end = QueryEnd::default();
    end.reason = Some(reason as i32);

    let mut response = ListTransactionsResponse::default();
    response.watermark = Some(watermark);
    response.end = Some(end);
    response
}

/// Trailing terminal frame for range exhaustion at `range_end`. Reason and
/// watermark derive from one `ScanTerminal`, so they cannot disagree. Natural
/// completion claims the range end's natural end claim, which is `None` when
/// the window has no checkpoint. Fails only for a terminal that ends with no
/// `QueryEnd` (a serving floor), which this backend never resolves.
fn range_end_response(
    range_end: RangeEnd,
    covered_checkpoint_bound: Option<u64>,
) -> Result<(ListTransactionsResponse, QueryEndReason), RpcError> {
    let terminal = range_end.terminal();
    let reason = terminal.reason()?;
    Ok((
        end_response(terminal.into_watermark(covered_checkpoint_bound), reason),
        reason,
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use sui_kvstore::testing::MockBigtableServer;
    use sui_kvstore::testing::insert_checkpoint_rows;
    use sui_rpc::field::FieldMask;
    use sui_rpc::field::FieldMaskUtil;
    use sui_rpc::proto::sui::rpc::v2::GetTransactionRequest;
    use sui_types::digests::TransactionDigest;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use super::*;
    use crate::AlphaFeatures;
    use crate::StageConfig;
    use crate::bigtable_client::stage;
    use crate::config::StagesConfig;
    use crate::served_height::ServedHeight;
    use crate::v2::get_transaction::get_transaction;
    use sui_inverted_index::ScanDirection;
    use sui_rpc_api::ledger_history::cursor::CursorToken;

    use crate::v2::test_utils::{
        ascending_options, assert_identity_only_object_mask, assert_list_metric_absent,
        canonical_transaction_object_keys, list_counter, list_histogram,
        query_context_with_mock_and_registry, query_context_with_registry, response_object_keys,
        start_kv_rpc_with_request_concurrency, two_transaction_object_checkpoint,
        unparseable_transaction_filter,
    };

    /// With one BigTable permit per request, an unfiltered listing whose dense `tx_seq_digest`
    /// scan feeds more transaction reads than the `transactions` stage runs at once still
    /// completes, in order: the scan's permit is released when its response ends, not when the
    /// stage that waits on later reads gets around to taking the scan's last rows.
    #[tokio::test]
    async fn unfiltered_listing_completes_with_one_permit() {
        const OPERATION: &str = "list_transactions";
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let mut builder = TestCheckpointBuilder::new(0);
        for sender in 1..=4 {
            builder = builder.start_transaction(sender).finish_transaction();
        }
        let checkpoint = builder.build_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        // One transaction per read and one read at a time, so the scan's rows outnumber the
        // reads the stage takes before it waits for the first to be consumed.
        let stages = StagesConfig {
            transactions: Some(StageConfig {
                max_seeks_per_read: Some(1),
                concurrency: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        };
        let kv_rpc =
            start_kv_rpc_with_request_concurrency(addr, stages, AlphaFeatures::default(), 1).await;
        let ctx = kv_rpc
            .query_context(
                OPERATION,
                kv_rpc.limited_client(OPERATION),
                ServedHeight {
                    checkpoint: 0,
                    epoch: 0,
                },
                Default::default(),
            )
            .unwrap();
        let mut request = ListTransactionsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(1);
        request.read_mask = Some(FieldMask::from_paths(["digest", "transaction"]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = tokio::time::timeout(Duration::from_secs(5), async {
            list_transactions(ctx, request)
                .await
                .expect("construct ListTransactions stream")
                .try_collect()
                .await
                .expect("collect ListTransactions stream")
        })
        .await
        .expect("ListTransactions hung with one permit");

        let listed_digests = responses
            .iter()
            .filter_map(|response| response.transaction.as_ref())
            .map(|transaction| {
                assert!(transaction.transaction.is_some(), "contents rendered");
                transaction.digest.clone().expect("digest requested")
            });
        let expected_digests = checkpoint
            .transactions
            .iter()
            .map(|transaction| transaction.transaction.digest().to_string());
        assert!(listed_digests.eq(expected_digests));
        let reads = |stage_label, outcome| {
            kv_rpc
                .metrics
                .bigtable_limiter
                .reads_finished
                .with_label_values(&[OPERATION, stage_label, outcome])
                .get()
        };
        assert_eq!(
            (
                reads(stage::TX_SEQ_DIGEST, "completed"),
                reads(stage::TX_SEQ_DIGEST, "cancelled"),
                reads(stage::TRANSACTIONS, "completed"),
            ),
            (1, 0, checkpoint.transactions.len() as u64),
        );
        mock_server.abort();
    }

    /// A filter that does not compile is `InvalidArgument` even when the request leaves nothing
    /// to scan: a window starting past the tip, or an `after` cursor past it.
    #[tokio::test]
    async fn unparseable_filter_is_invalid_with_nothing_to_scan() {
        // The ledger holds checkpoint 0, so the request's range resolves and only its filter
        // can make it fail.
        let (ctx, _registry, mock, server) =
            query_context_with_mock_and_registry("list_transactions", 1).await;
        let checkpoint = TestCheckpointBuilder::new(0)
            .start_transaction(1)
            .finish_transaction()
            .build_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let after_past_tip = CursorToken::boundary(Position::Transactions {
            tx_seq: 1_000_000,
            public_position: LedgerPoint::checkpoint_start(1_000),
        })
        .encode();
        for (start_checkpoint, after) in [(Some(1_000), None), (None, Some(after_past_tip))] {
            let mut options = ascending_options();
            options.after = after;
            let mut request = ListTransactionsRequest::default();
            request.read_mask = Some(FieldMask::from_paths(["digest"]));
            request.start_checkpoint = start_checkpoint;
            request.options = Some(options);
            request.filter = Some(unparseable_transaction_filter());
            let status = match list_transactions(ctx.clone(), request).await {
                Ok(_) => panic!("accepted with start_checkpoint {start_checkpoint:?}"),
                Err(error) => tonic::Status::from(error),
            };
            assert_eq!(
                status.code(),
                tonic::Code::InvalidArgument,
                "start_checkpoint {start_checkpoint:?}: {status:?}"
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn digest_resolution_records_all_metrics_without_hydration() {
        let outputs = [
            ["digest"].as_slice(),
            ["transaction"].as_slice(),
            ["effects.changed_objects"].as_slice(),
            ["transaction", "effects.changed_objects"].as_slice(),
            ["objects"].as_slice(),
            ["objects.objects.object_id"].as_slice(),
        ]
        .map(|paths| {
            let mask =
                validate_read_mask(Some(FieldMask::from_paths(paths.iter().copied()))).unwrap();
            transaction_resolution(
                needs_transaction_objects(&mask),
                should_render_transaction_contents(&mask),
            )
        });
        assert_eq!(
            outputs,
            [
                "digest",
                "full",
                "full_objects",
                "full_objects",
                "full_objects",
                "full_objects",
            ]
        );
        let method = "list_transactions";
        let (ctx, registry, mock, server) = query_context_with_mock_and_registry(method, 1).await;
        let mut builder = sui_types::test_checkpoint_data_builder::TestCheckpointBuilder::new(0);
        builder = builder.start_transaction(1).finish_transaction();
        builder = builder.start_transaction(2).finish_transaction();
        let checkpoint = builder.build_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let mut request = ListTransactionsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(1);
        request.read_mask = Some(FieldMask::from_paths(["digest"]));
        validate_read_mask(request.read_mask.clone()).unwrap();
        let stream = list_transactions(ctx, request).await.unwrap();
        let responses: Vec<_> = stream.try_collect().await.unwrap();
        let emitted_digests = responses
            .iter()
            .filter_map(|response| response.transaction.as_ref())
            .map(|transaction| transaction.digest.clone().unwrap());
        let expected_digests = checkpoint
            .transactions
            .iter()
            .map(|transaction| transaction.transaction.digest().to_string());
        assert!(emitted_digests.eq(expected_digests));
        let families = registry.gather();
        let data_items = checkpoint.transactions.len() as u64;
        let non_data_frames = responses.len() as u64 - data_items;
        for (name, sample_count) in [
            ("kv_rpc_response_render_latency_ms", data_items),
            ("kv_rpc_response_page_bytes", data_items),
            ("kv_rpc_stream_first_frame_latency_ms", 1),
            ("kv_rpc_stream_frame_yield_wait_ms", responses.len() as u64),
        ] {
            let histogram = list_histogram(&families, name, method, "digest");
            assert_eq!(histogram.get_sample_count(), sample_count);
        }
        let page_bytes = list_histogram(&families, "kv_rpc_response_page_bytes", method, "digest");
        assert_eq!(
            page_bytes.get_sample_sum(),
            responses
                .iter()
                .filter(|response| response.transaction.is_some())
                .map(|response| response.encoded_len() as f64)
                .sum::<f64>()
        );
        let watermark_frames =
            list_counter(&families, "kv_rpc_stream_watermark_frames_total", method);
        assert_eq!(watermark_frames.value(), non_data_frames as f64);
        let final_poll = list_histogram(
            &families,
            "kv_rpc_final_stream_poll_wait_ms",
            method,
            "digest",
        );
        assert_eq!(final_poll.get_sample_count(), responses.len() as u64);
        let calls = mock.read_rows_calls().await;
        assert!(calls.iter().all(|call| {
            call.table != sui_kvstore::tables::transactions::NAME
                && call.table != sui_kvstore::tables::objects::NAME
        }));
        server.abort();
    }

    #[tokio::test]
    async fn list_transaction_objects_match_get_transaction() {
        let (ctx, _registry, mock, server) =
            query_context_with_mock_and_registry("list_transactions", 1).await;
        let checkpoint = two_transaction_object_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let stages = StagesConfig::default();

        for (mask, identity_only) in [
            (FieldMask::from_paths(["objects"]), false),
            (
                FieldMask::from_paths(["objects.objects.object_id", "objects.objects.version"]),
                true,
            ),
        ] {
            if identity_only {
                mock.clear_read_rows_calls().await;
            }
            let mut list_request = ListTransactionsRequest::default();
            list_request.start_checkpoint = Some(0);
            list_request.end_checkpoint = Some(1);
            list_request.read_mask = Some(mask.clone());
            list_request.options = Some(ascending_options());
            let responses = list_transactions(ctx.clone(), list_request)
                .await
                .expect("construct ListTransactions stream")
                .try_collect::<Vec<_>>()
                .await
                .expect("collect ListTransactions stream");
            let listed_transactions = responses
                .into_iter()
                .filter_map(|response| response.transaction)
                .collect::<Vec<_>>();
            assert_eq!(
                listed_transactions.len(),
                checkpoint.transactions.len(),
                "ListTransactions should emit every checkpoint transaction"
            );

            if identity_only {
                let mut actual_object_rows = mock
                    .read_rows_calls()
                    .await
                    .into_iter()
                    .filter(|call| call.table == sui_kvstore::tables::objects::NAME)
                    .flat_map(|call| call.row_keys)
                    .map(|key| key.to_vec())
                    .collect::<Vec<_>>();
                actual_object_rows.sort();
                let mut expected_object_rows = (0..checkpoint.transactions.len())
                    .flat_map(|index| canonical_transaction_object_keys(&checkpoint, index))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .map(|key| sui_kvstore::tables::objects::encode_key(&key))
                    .collect::<Vec<_>>();
                expected_object_rows.sort();
                assert_eq!(actual_object_rows, expected_object_rows);
            }

            for (index, listed_transaction) in listed_transactions.into_iter().enumerate() {
                let mut get_request = GetTransactionRequest::default();
                get_request.digest = Some(
                    checkpoint.transactions[index]
                        .transaction
                        .digest()
                        .to_string(),
                );
                get_request.read_mask = Some(mask.clone());
                let get_transaction = get_transaction(
                    ctx.client().clone(),
                    &stages,
                    crate::v2::test_utils::UNBOUNDED_SERVED_HEIGHT,
                    get_request,
                    ctx.package_resolver(),
                )
                .await
                .expect("GetTransaction should succeed")
                .transaction
                .expect("GetTransaction should return a transaction");

                assert_eq!(listed_transaction, get_transaction);
                assert_eq!(
                    response_object_keys(&listed_transaction),
                    canonical_transaction_object_keys(&checkpoint, index)
                );
                let sibling_created_id =
                    TestCheckpointBuilder::derive_object_id(if index == 0 { 11 } else { 10 });
                assert!(
                    response_object_keys(&listed_transaction)
                        .iter()
                        .all(|key| key.0 != sibling_created_id),
                    "listed transaction object set must exclude its sibling's created object"
                );
                if identity_only {
                    assert_identity_only_object_mask(&listed_transaction);
                }
            }
        }

        server.abort();
    }

    #[tokio::test]
    async fn empty_ledger_metric_coverage_records_transaction_terminal_frame_metrics() {
        let (ctx, registry, server) = query_context_with_registry("list_transactions", 0).await;
        let mut request = ListTransactionsRequest::default();
        request.read_mask = Some(FieldMask::from_paths(["digest"]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = list_transactions(ctx, request)
            .await
            .expect("construct transaction stream")
            .try_collect()
            .await
            .expect("collect transaction stream");
        server.abort();

        assert_eq!(responses.len(), 1, "empty ledger has one terminal frame");
        let response = &responses[0];
        assert!(
            response.transaction.is_none(),
            "terminal frame has no payload"
        );
        assert_eq!(
            response.end.as_ref().and_then(|end| end.reason),
            Some(QueryEndReason::LedgerTip as i32),
        );
        let watermark = response
            .watermark
            .as_ref()
            .expect("ledger exhaustion proves a terminal boundary");
        let expected_cursor = CursorToken::boundary(Position::Transactions {
            tx_seq: 0,
            public_position: LedgerPoint::GENESIS,
        })
        .encode();
        assert_eq!(watermark.cursor.as_ref(), Some(&expected_cursor));
        assert_eq!(watermark.checkpoint, None);
        let families = registry.gather();
        for name in [
            "kv_rpc_response_render_latency_ms",
            "kv_rpc_response_page_bytes",
            "kv_rpc_final_stream_poll_wait_ms",
        ] {
            assert_list_metric_absent(&families, name);
        }
        for name in [
            "kv_rpc_stream_first_frame_latency_ms",
            "kv_rpc_stream_frame_yield_wait_ms",
        ] {
            let histogram = list_histogram(&families, name, "list_transactions", "digest");
            assert_eq!(histogram.get_sample_count(), 1);
        }
        let watermark_frames = list_counter(
            &families,
            "kv_rpc_stream_watermark_frames_total",
            "list_transactions",
        );
        assert_eq!(watermark_frames.value(), 1.0);
    }

    #[test]
    fn scan_limit_terminal_frames_use_transaction_domain_in_both_directions() {
        // The frontier is the placing row's point, or genesis at the ascending genesis frontier
        // no row places, and the cursor carries it. A frontier past the entry checkpoint claims
        // the checkpoint before its own in scan direction.
        for (direction, position, frontier, entry_checkpoint, initial_proof, expected_proof) in [
            (
                ScanDirection::Ascending,
                0,
                LedgerPoint::GENESIS,
                0,
                None,
                None,
            ),
            (
                ScanDirection::Ascending,
                50,
                LedgerPoint::transaction(10, 7),
                10,
                None,
                None,
            ),
            (
                ScanDirection::Descending,
                50,
                LedgerPoint::transaction(10, 7),
                10,
                None,
                None,
            ),
            (
                ScanDirection::Ascending,
                50,
                LedgerPoint::transaction(12, 7),
                10,
                None,
                Some(11),
            ),
            (
                ScanDirection::Descending,
                50,
                LedgerPoint::transaction(8, 7),
                10,
                None,
                Some(9),
            ),
            (
                ScanDirection::Ascending,
                50,
                LedgerPoint::transaction(10, 7),
                10,
                Some(15),
                Some(15),
            ),
            (
                ScanDirection::Descending,
                50,
                LedgerPoint::transaction(10, 7),
                10,
                Some(5),
                Some(5),
            ),
        ] {
            let mut proto_options = ascending_options();
            if !direction.is_ascending() {
                proto_options.ordering =
                    Some(sui_rpc::proto::sui::rpc::v2::Ordering::Descending as i32);
            }
            let options =
                QueryOptions::transactions_from_proto(Some(&proto_options), 10, 100).unwrap();
            let mut covered = initial_proof;
            let response = terminal_response_from_scan_stop(
                ResolvedScanStop::ScanLimit { position, frontier },
                &options,
                entry_checkpoint,
                &mut covered,
            )
            .expect("scan-limit stop");

            assert!(response.transaction.is_none(), "terminal has no payload");
            assert_eq!(
                response.end.as_ref().map(|end| end.reason()),
                Some(QueryEndReason::ScanLimit)
            );
            let watermark = response.watermark.expect("terminal watermark");
            let cursor = Position::Transactions {
                tx_seq: position,
                public_position: frontier,
            };
            assert_eq!(
                CursorToken::decode(watermark.cursor.as_deref().expect("cursor")).unwrap(),
                CursorToken::boundary(cursor)
            );
            assert_eq!(
                watermark.cursor_position,
                Some(frontier.to_ledger_position(&cursor))
            );
            assert_eq!(
                watermark.checkpoint, expected_proof,
                "terminal checkpoint proof must exactly preserve or advance coverage"
            );
            assert_eq!(
                covered, expected_proof,
                "accumulated checkpoint proof must match the emitted watermark"
            );
        }
    }

    fn read_mask(paths: &[&str]) -> FieldMaskTree {
        validate_read_mask(Some(FieldMask::from_paths(paths.iter().copied()))).unwrap()
    }

    fn unwrap_item(response: ListTransactionsResponse) -> ListTransactionsResponse {
        assert!(response.end.is_none(), "expected item frame");
        assert!(response.transaction.is_some(), "expected item frame");
        response
    }

    #[test]
    fn renders_transaction_response_from_tx_seq_digest() {
        let row = TxSeqDigestData {
            tx_sequence_number: 42,
            digest: TransactionDigest::new([7; 32]),
            event_count: 3,
            tx_offset: 5,
            checkpoint_number: 9,
        };
        let wm = || {
            item_watermark(
                Position::Transactions {
                    tx_seq: row.tx_sequence_number,
                    public_position: LedgerPoint::transaction(
                        row.checkpoint_number,
                        row.tx_offset as u64,
                    ),
                },
                ScanDirection::Ascending,
                Some(8),
            )
        };

        let digest_only = unwrap_item(transaction_response_from_tx_seq_digest(
            row,
            &read_mask(&["digest"]),
            wm(),
        ));
        let digest_wm = digest_only.watermark.as_ref().expect("watermark");
        assert_eq!(
            digest_wm.cursor.as_ref(),
            Some(
                &CursorToken::item(Position::Transactions {
                    tx_seq: 42,
                    public_position: LedgerPoint::transaction(9, 5),
                })
                .encode()
            )
        );
        assert_eq!(digest_wm.checkpoint, Some(8));
        let transaction = digest_only.transaction.expect("executed transaction");
        assert_eq!(
            transaction.transaction_index, None,
            "transaction_index must be omitted when the read mask does not request it"
        );
        assert_eq!(transaction.digest, Some(row.digest.to_string()));
        assert_eq!(transaction.checkpoint, None);

        let with_index = unwrap_item(transaction_response_from_tx_seq_digest(
            row,
            &read_mask(&["digest", "transaction_index"]),
            wm(),
        ));
        let transaction = with_index.transaction.expect("executed transaction");
        assert_eq!(
            transaction.transaction_index,
            Some(row.tx_offset as u64),
            "within-checkpoint offset should propagate when requested"
        );
        assert_eq!(transaction.digest, Some(row.digest.to_string()));

        let checkpoint_only = unwrap_item(transaction_response_from_tx_seq_digest(
            row,
            &read_mask(&["checkpoint"]),
            wm(),
        ));
        let transaction = checkpoint_only.transaction.expect("executed transaction");
        assert_eq!(transaction.digest, None);
        assert_eq!(transaction.checkpoint, Some(9));

        let both = unwrap_item(transaction_response_from_tx_seq_digest(
            row,
            &read_mask(&["digest", "checkpoint"]),
            wm(),
        ));
        let transaction = both.transaction.expect("executed transaction");
        assert_eq!(transaction.digest, Some(row.digest.to_string()));
        assert_eq!(transaction.checkpoint, Some(9));
    }
}
