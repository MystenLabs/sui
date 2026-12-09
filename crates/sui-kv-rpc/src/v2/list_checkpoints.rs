// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use futures::stream::BoxStream;
use prost::Message;
use sui_inverted_index::ScanDirection;
use sui_inverted_index::ScanStop;
use sui_kvstore::CheckpointData;
use sui_kvstore::tables;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2::Checkpoint;
use sui_rpc::proto::sui::rpc::v2::ListCheckpointsRequest;
use sui_rpc::proto::sui::rpc::v2::ListCheckpointsResponse;
use sui_rpc::proto::sui::rpc::v2::QueryEnd;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc_api::ErrorReason;
use sui_rpc_api::RpcError;
use sui_rpc_api::ledger_history::cursor::Position;
use sui_rpc_api::ledger_history::query_options::LedgerWindow;
use sui_rpc_api::ledger_history::query_options::QueryOptions;
use sui_rpc_api::ledger_history::query_options::ResolvedCheckpointRange;
use sui_rpc_api::ledger_history::query_options::ResolvedScan;
use sui_rpc_api::ledger_history::query_options::ScanWindow;
use sui_rpc_api::ledger_history::query_options::validate_checkpoint_bounds;
use sui_rpc_api::ledger_history::watermark::RangeEnd;
use sui_rpc_api::ledger_history::watermark::ScanTerminal;
use sui_rpc_api::ledger_history::watermark::advance_covered_bound_before_checkpoint;
use sui_rpc_api::ledger_history::watermark::boundary_cursor_cp;
use sui_rpc_api::ledger_history::watermark::boundary_watermark;
use sui_rpc_api::ledger_history::watermark::item_watermark;
use sui_rpc_api::proto::google::rpc::bad_request::FieldViolation;
use tracing::Instrument;
use tracing::debug_span;
use tracing::info;

use crate::bigtable_client::BigTableClient;
use crate::bigtable_client::stage;
use crate::config::PipelineStage;
use crate::operation::QueryContext;
use crate::pipeline::InputOrderEmitter;
use crate::pipeline::RenderAheadError;
use crate::pipeline::ResolvedScanStop;
use crate::pipeline::ResolvedWatermarked;
use crate::pipeline::SeekUnit;
use crate::pipeline::Watermarked;
use crate::pipeline::dedup_consecutive;
use crate::pipeline::pipelined_chunks;
use crate::pipeline::render_ahead;
use crate::pipeline::resolve_scan_watermarks;
use crate::pipeline::take_items;
use crate::render::render_full_checkpoint;
use crate::resolve;
use crate::resolve::checkpoint_columns;
use crate::resolve::needs_transactions_or_objects;

const READ_MASK_DEFAULT: &str = sui_rpc_api::read_mask_defaults::CHECKPOINT;

pub(crate) type ListCheckpointsStream =
    BoxStream<'static, Result<ListCheckpointsResponse, RpcError>>;
type RenderedCheckpointStream = BoxStream<
    'static,
    Result<
        ResolvedWatermarked<(u64, Checkpoint, Duration)>,
        RenderAheadError<ResolvedScanStop<u64>, RpcError>,
    >,
>;

enum CheckpointListItem {
    Summary(u64, CheckpointData),
    Full(resolve::ResolvedCp),
}

fn checkpoint_resolution(needs_objects: bool, needs_transactions_or_objects: bool) -> &'static str {
    match (needs_objects, needs_transactions_or_objects) {
        (true, _) => "objects",
        (false, true) => "transactions",
        (false, false) => "summary",
    }
}

pub(crate) async fn list_checkpoints(
    ctx: QueryContext,
    request: ListCheckpointsRequest,
) -> Result<ListCheckpointsStream, RpcError> {
    let started = Instant::now();
    let filtered = request.filter.is_some();
    let client: BigTableClient = ctx.client().clone();
    let checkpoint_hi_exclusive = ctx.checkpoint_hi_exclusive();
    let lh = ctx.ledger_history();
    let endpoint = lh.list_checkpoints();
    let checkpoints_stage = ctx.stage(PipelineStage::Checkpoints);
    let transactions_stage = ctx.stage(PipelineStage::Transactions);
    let objects_stage = ctx.stage(PipelineStage::Objects);
    let tx_cp_resolve_stage = ctx.stage(PipelineStage::TxCpResolve);

    validate_checkpoint_bounds(request.start_checkpoint, request.end_checkpoint)?;
    let read_mask = {
        let read_mask = request
            .read_mask
            .unwrap_or_else(|| FieldMask::from_str(READ_MASK_DEFAULT));
        read_mask.validate::<Checkpoint>().map_err(|path| {
            FieldViolation::new("read_mask")
                .with_description(format!("invalid read_mask path: {path}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?;
        Arc::new(FieldMaskTree::from(read_mask))
    };
    let needs_objects = read_mask.contains(Checkpoint::OBJECTS_FIELD);
    let needs_full = needs_transactions_or_objects(&read_mask);
    let resolution = checkpoint_resolution(needs_objects, needs_full);
    let options = QueryOptions::checkpoints_from_proto(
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
        request.start_checkpoint,
        request.end_checkpoint,
        checkpoint_hi_exclusive,
        &options,
    )?;
    let limit_items = options.limit_items;
    let ordering = options.ordering;
    let direction = options.scan_direction();

    let (start_checkpoint, end_checkpoint) = (request.start_checkpoint, request.end_checkpoint);
    let (cp_range, range_end) =
        async { resolve_cp_range(checkpoint_range, start_checkpoint, end_checkpoint, &options) }
            .instrument(debug_span!("resolve_cp_range"))
            .await?;
    let exhaustion = cp_range.exhaustion;
    let entry_checkpoint = cp_range.entry_checkpoint;
    let cp_range = cp_range.range();

    if cp_range.is_empty() {
        info!(
            client_ip = ctx.client_identity().client_ip_field(),
            upstream_request_id = ctx.client_identity().upstream_request_id.as_deref(),
            start_checkpoint,
            end_checkpoint,
            scan_start = cp_range.start,
            scan_end = cp_range.end,
            filtered,
            limit_items,
            ?ordering,
            emitted = 0usize,
            elapsed_ms = started.elapsed().as_millis(),
            "list_checkpoints: empty range"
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

    let cp_columns: Arc<[&'static str]> = checkpoint_columns(&read_mask, needs_full).into();

    // Stage A: discover checkpoint rows for the requested response. Filtered
    // requests use sparse bitmap-eval over transactions and then fetch the
    // deduped checkpoint rows. Unfiltered requests scan the dense checkpoint
    // keyspace directly, bounded by limit_items.
    let cp_data_stream: BoxStream<'static, Result<Watermarked<(u64, CheckpointData)>, ScanStop>> =
        if let Some(query) = filter_query {
            let spec = ctx.tx_bitmap_spec();
            let scan_budget = ctx.ledger_history().bitmap_bucket_budget_tx();
            let tx_range = client.checkpoint_to_tx_range(cp_range.clone()).await?;
            let tx_seq_stream = client.eval_bitmap_query_stream(
                query,
                tx_range,
                spec,
                direction,
                scan_budget,
                ctx.bitmap_skip_policy(),
                ctx.watermark_pacing(exhaustion),
                ctx.bitmap_scan_observer(),
            );
            // Stage A2: resolve tx_seq -> cp_seq, streaming each cp as soon as the
            // scan-order prefix is contiguous, then collapse each checkpoint's
            // (contiguous) transactions to a single cp_seq. Dedup is its own stage
            // rather than a per-chunk mapper because it carries state across chunk
            // boundaries.
            let cp_seq_stream = pipelined_chunks(
                tx_seq_stream,
                tx_cp_resolve_stage.max_seeks_per_read,
                tx_cp_resolve_stage.concurrency,
                tx_cp_resolve_stage.min_seeks_per_split_read,
                SeekUnit::BucketRun {
                    group: |tx_seq: &u64| tables::tx_seq_digest::forward_bucket_id(*tx_seq),
                    key: |tx_seq: &u64| *tx_seq,
                    max_keys_per_read: tx_cp_resolve_stage
                        .max_keys_per_read
                        .expect("tx-cp-resolve reads have a key cap"),
                },
                {
                    let client = client.clone();
                    move |tx_seqs| {
                        let client = client.clone();
                        async move {
                            resolve_checkpoint_seqs(client, tx_seqs)
                                .await
                                .map(|s| s.map_err(ScanStop::Fault).boxed())
                                .map_err(ScanStop::Fault)
                        }
                    }
                },
            );
            let cp_seq_stream = take_items(dedup_consecutive(cp_seq_stream), limit_items);
            // Stage A3: fetch checkpoint rows for the deduped cp_seqs.
            pipelined_chunks(
                cp_seq_stream,
                checkpoints_stage.max_seeks_per_read,
                checkpoints_stage.concurrency,
                checkpoints_stage.min_seeks_per_split_read,
                SeekUnit::Item,
                {
                    let client = client.clone();
                    let columns = cp_columns.clone();
                    move |seqs| {
                        let client = client.clone();
                        let columns = columns.clone();
                        async move {
                            fetch_checkpoint_data(client, columns, seqs)
                                .await
                                .map(|s| s.map_err(ScanStop::Fault).boxed())
                                .map_err(ScanStop::Fault)
                        }
                    }
                },
            )
        } else {
            scan_checkpoint_data(
                client.clone(),
                cp_columns.clone(),
                cp_range.clone(),
                limit_items,
                &options,
            )
            .await?
        };

    let checkpoint_stream: BoxStream<'static, Result<Watermarked<CheckpointListItem>, ScanStop>> =
        if needs_full {
            // Heavy path: needs transactions and/or objects.
            resolve::resolve_checkpoints(
                client.clone(),
                &read_mask,
                transactions_stage,
                objects_stage,
                cp_data_stream,
            )
            .map_ok(|marked| marked.map_item(CheckpointListItem::Full))
            .boxed()
        } else {
            // Summary path: no transaction or object lookups, except the transactions'
            // signatures that contents are rebuilt from.
            let cp_data_stream = if read_mask.contains(Checkpoint::CONTENTS_FIELD) {
                resolve::resolve_checkpoint_contents(
                    client.clone(),
                    transactions_stage,
                    cp_data_stream,
                )
            } else {
                cp_data_stream
            };
            cp_data_stream
                .map_ok(|marked| {
                    marked.map_item(|(seq, data)| CheckpointListItem::Summary(seq, data))
                })
                .boxed()
        };
    let checkpoint_stream = resolve_scan_watermarks(
        checkpoint_stream,
        client.tx_wm_resolver(direction),
        std::convert::identity,
    );

    // Stage E: bounded ordered render-ahead builds the requested Checkpoint shape (CPU-only, with no further IO).
    let rendered_stream = render_ahead(checkpoint_stream, endpoint.render_ahead, {
        let read_mask = read_mask.clone();
        move |item| {
            let read_mask = read_mask.clone();
            async move {
                let item_checkpoint = match &item {
                    CheckpointListItem::Summary(item_checkpoint, _) => *item_checkpoint,
                    CheckpointListItem::Full((item_checkpoint, _, _, _)) => *item_checkpoint,
                };
                let render_started = Instant::now();
                let message = match item {
                    CheckpointListItem::Summary(_, cp_data) => {
                        crate::render::checkpoint_to_response(cp_data, &read_mask)?
                    }
                    CheckpointListItem::Full((_, cp_data, txs, objects)) => {
                        render_full_checkpoint(cp_data, txs, objects, &read_mask)?
                    }
                };
                Ok::<_, RpcError>((item_checkpoint, message, render_started.elapsed()))
            }
        }
    });

    Ok(drive_rendered_checkpoints(
        ctx,
        rendered_stream,
        resolution,
        options,
        range_end,
        entry_checkpoint,
        direction,
        filtered,
        (start_checkpoint, end_checkpoint),
        cp_range,
        started,
    ))
}

/// The response stream of `rendered_stream`. `requested_checkpoints` holds the request's
/// `start_checkpoint` and `end_checkpoint`, and `scan_checkpoints` the checkpoints it scans once
/// its cursors apply; the completion log line reports both.
fn drive_rendered_checkpoints(
    ctx: QueryContext,
    mut rendered_stream: RenderedCheckpointStream,
    resolution: &'static str,
    options: QueryOptions,
    range_end: RangeEnd,
    entry_checkpoint: u64,
    direction: ScanDirection,
    filtered: bool,
    requested_checkpoints: (Option<u64>, Option<u64>),
    scan_checkpoints: Range<u64>,
    started: Instant,
) -> ListCheckpointsStream {
    let (start_checkpoint, end_checkpoint) = requested_checkpoints;
    async_stream::try_stream! {
        let limit_items = options.limit_items;
        let ordering = options.ordering;
        let mut emitted = 0usize;
        let mut first_frame_emitted = false;
        let mut covered_checkpoint_bound: Option<u64> = None;
        let terminal_reason = loop {
            let Some(item) = ctx.next_response_item(resolution, &mut rendered_stream).await else {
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
                Ok(ResolvedWatermarked::Item((
                    item_checkpoint,
                    message,
                    render_duration,
                ))) => {
                    // Checkpoint items are emitted in scan order and deduped, so
                    // emitting this item proves its checkpoint fully covered.
                    covered_checkpoint_bound = Some(item_checkpoint);
                    let watermark = item_watermark(
                        Position::Checkpoints {
                            checkpoint: item_checkpoint,
                        },
                        direction,
                        covered_checkpoint_bound,
                    );
                    ctx.observe_response_render(resolution, render_duration);
                    emitted += 1;
                    let mut response = response_for(watermark, message);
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
                Ok(ResolvedWatermarked::Watermark {
                    position: _,
                    frontier,
                }) => {
                    let watermark = checkpoint_frontier_watermark(
                        frontier.checkpoint,
                        entry_checkpoint,
                        &options,
                        &mut covered_checkpoint_bound,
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
            scan_start = scan_checkpoints.start,
            scan_end = scan_checkpoints.end,
            filtered,
            limit_items,
            ?ordering,
            emitted,
            ?terminal_reason,
            elapsed_ms = started.elapsed().as_millis(),
            "list_checkpoints: done"
        );
    }
    .boxed()
}

/// Convert the checkpoint containing a transaction-space scan frontier into a
/// safe checkpoint-space resume cursor, whose checkpoint is its own ledger
/// point. The containing checkpoint is not fully covered. A coverage candidate
/// before the window's entry checkpoint lies outside the window and is
/// suppressed.
fn checkpoint_frontier_watermark(
    checkpoint_at_frontier: u64,
    entry_checkpoint: u64,
    options: &QueryOptions,
    covered_checkpoint_bound: &mut Option<u64>,
) -> Watermark {
    let direction = options.scan_direction();
    let resume_checkpoint = boundary_cursor_cp(checkpoint_at_frontier, direction);
    let resume_checkpoint = clamp_cp_frontier_past_last(
        Some(resume_checkpoint),
        *covered_checkpoint_bound,
        direction,
    )
    .expect("checkpoint scan frontier is always representable");
    *covered_checkpoint_bound = advance_covered_bound_before_checkpoint(
        *covered_checkpoint_bound,
        checkpoint_at_frontier,
        entry_checkpoint,
        options,
    );
    boundary_watermark(
        Position::Checkpoints {
            checkpoint: resume_checkpoint,
        },
        *covered_checkpoint_bound,
    )
}

fn terminal_response_from_scan_stop(
    stop: ResolvedScanStop<u64>,
    options: &QueryOptions,
    entry_checkpoint: u64,
    covered_checkpoint_bound: &mut Option<u64>,
) -> Result<ListCheckpointsResponse, RpcError> {
    let (_, frontier) = stop.into_scan_limit()?;
    let terminal = ScanTerminal::ScanLimit {
        watermark: checkpoint_frontier_watermark(
            frontier.checkpoint,
            entry_checkpoint,
            options,
            covered_checkpoint_bound,
        ),
    };
    let reason = terminal.reason()?;
    Ok(end_response(
        terminal.into_watermark(*covered_checkpoint_bound),
        reason,
    ))
}

fn watermark_response(watermark: Watermark) -> ListCheckpointsResponse {
    let mut response = ListCheckpointsResponse::default();
    response.watermark = Some(watermark);
    response
}

async fn scan_checkpoint_data(
    client: BigTableClient,
    columns: Arc<[&'static str]>,
    range: std::ops::Range<u64>,
    limit: usize,
    options: &QueryOptions,
) -> Result<BoxStream<'static, Result<Watermarked<(u64, CheckpointData)>, ScanStop>>, RpcError> {
    let column_filter = BigTableClient::column_filter(&columns);
    let rows = client
        .scan_checkpoints_stream(range, options.scan_direction(), limit, Some(column_filter))
        .await?;
    Ok(rows
        .map_ok(Watermarked::Item)
        .map_err(ScanStop::Fault)
        .boxed())
}

async fn fetch_checkpoint_data(
    client: BigTableClient,
    columns: Arc<[&'static str]>,
    seqs: Vec<u64>,
) -> Result<BoxStream<'static, Result<(u64, CheckpointData), anyhow::Error>>, anyhow::Error> {
    if seqs.is_empty() {
        return Ok(stream::empty().boxed());
    }
    let column_filter = BigTableClient::column_filter(&columns);
    let keys: Vec<Vec<u8>> = seqs
        .iter()
        .copied()
        .map(tables::checkpoints::encode_key)
        .collect();
    let rows = client
        .multi_get_stream(
            tables::checkpoints::NAME,
            keys,
            Some(column_filter),
            stage::CHECKPOINTS,
        )
        .await?;

    Ok(async_stream::try_stream! {
        let mut emitter: InputOrderEmitter<u64, (u64, CheckpointData)> =
            InputOrderEmitter::new(seqs);
        futures::pin_mut!(rows);
        while let Some(row) = rows.next().await {
            let (key, cells) = row?;
            let seq = decode_checkpoint_row_key(&key)?;
            let checkpoint = tables::checkpoints::decode(&cells)?;
            for v in emitter.push(
                seq,
                (seq, checkpoint),
                "list_checkpoints: checkpoint lookup",
            )? {
                yield v;
            }
        }
        for v in emitter.finish("list_checkpoints: missing selected checkpoint row")? {
            yield v;
        }
    }
    .boxed())
}

/// Resolve a chunk of `tx_sequence_number`s (already in scan order) to their
/// checkpoint sequence numbers, streaming each cp_seq as soon as the scan-order
/// prefix is contiguously available rather than buffering the whole batch.
/// BigTable multi-get rows arrive unordered, so `InputOrderEmitter` (keyed by
/// the input scan order) releases the contiguous front as rows fill in — the
/// same ordering trick as `fetch_checkpoint_data`. Consecutive duplicates (one
/// checkpoint's multiple transactions) are collapsed downstream by
/// `dedup_consecutive`.
async fn resolve_checkpoint_seqs(
    client: BigTableClient,
    tx_seqs: Vec<u64>,
) -> Result<BoxStream<'static, Result<u64, anyhow::Error>>, anyhow::Error> {
    if tx_seqs.is_empty() {
        return Ok(stream::empty().boxed());
    }
    let rows = client
        .resolve_tx_checkpoints_stream(tx_seqs.clone())
        .await?;
    Ok(async_stream::try_stream! {
        let mut emitter: InputOrderEmitter<u64, u64> = InputOrderEmitter::new(tx_seqs);
        futures::pin_mut!(rows);
        while let Some(row) = rows.next().await {
            let (tx_seq, cp_seq) = row?;
            for cp in emitter.push(tx_seq, cp_seq, "list_checkpoints: tx -> checkpoint resolution")? {
                yield cp;
            }
        }
        for cp in emitter.finish("list_checkpoints: missing tx -> checkpoint row")? {
            yield cp;
        }
    }
    .boxed())
}

fn response_for(watermark: Watermark, message: Checkpoint) -> ListCheckpointsResponse {
    let mut response = ListCheckpointsResponse::default();
    response.checkpoint = Some(message);
    response.watermark = Some(watermark);
    response
}

fn end_response(watermark: Watermark, reason: QueryEndReason) -> ListCheckpointsResponse {
    let mut end = QueryEnd::default();
    end.reason = Some(reason as i32);

    let mut response = ListCheckpointsResponse::default();
    response.watermark = Some(watermark);
    response.end = Some(end);
    response
}

/// Trailing terminal frame for range exhaustion at `range_end`. Reason and
/// watermark derive from one `ScanTerminal`, so they cannot disagree. Natural
/// completion claims the range end's natural end claim, which is `None` when
/// the window has no checkpoint; the cursor is retained either way. Fails only
/// for a terminal that ends with no `QueryEnd` (a serving floor), which this
/// backend never resolves.
fn range_end_response(
    range_end: RangeEnd,
    covered_checkpoint_bound: Option<u64>,
) -> Result<(ListCheckpointsResponse, QueryEndReason), RpcError> {
    let terminal = range_end.terminal();
    let reason = terminal.reason()?;
    Ok((
        end_response(terminal.into_watermark(covered_checkpoint_bound), reason),
        reason,
    ))
}

/// Determine the checkpoint_sequence_number scan window from the logical
/// checkpoint bounds, indexed history, and cursor bounds, along with where
/// the scan ends (see [`ResolvedScan::range_end`]), placed in the window the
/// request's `start_checkpoint` and `end_checkpoint` name. Filtered scans are
/// additionally bounded at runtime by the per-request bitmap bucket budget;
/// that limit surfaces as SCAN_LIMIT, not as an up-front cp-range clamp.
fn resolve_cp_range(
    cp_range: ResolvedCheckpointRange,
    start_checkpoint: Option<u64>,
    end_checkpoint: Option<u64>,
    options: &QueryOptions,
) -> Result<(ResolvedScan<u64>, RangeEnd), RpcError> {
    let range = cp_range.range.clone();
    let ledger = LedgerWindow::checkpoints(&range, start_checkpoint, end_checkpoint);
    let window = ScanWindow::whole_checkpoints(range, ledger);
    let resolved = ResolvedScan::<u64>::resolve(cp_range, window.clone(), options)?;
    let range_end = resolved.range_end(&window, options, |checkpoint, _| Position::Checkpoints {
        checkpoint,
    });
    Ok((resolved, range_end))
}

fn decode_checkpoint_row_key(key: &Bytes) -> Result<u64, RpcError> {
    let bytes: [u8; 8] = key
        .as_ref()
        .try_into()
        .map_err(|_| RpcError::new(tonic::Code::Internal, "invalid checkpoint row key length"))?;
    Ok(u64::from_be_bytes(bytes))
}

/// Clamp a translated cp frontier so the emitted Boundary cursor never
/// causes the client to re-request a checkpoint already delivered as an
/// Item. `ListCheckpoints` dedupes items, so additional matching txs
/// inside an already-delivered cp cannot produce a second item — it is
/// safe (and required) to advance past the last delivered cp even when
/// the tx→cp translation lands on it.
///
///   Ascending:  Item(C) resumes at cp ≥ C+1, so the boundary must be ≥ C+1.
///   Descending: Item(C) resumes at cp < C+1 (i.e. ≤ C), so the boundary
///               must be ≤ C; emitting at C is equivalent to the item's
///               own resume (harmless but redundant).
fn clamp_cp_frontier_past_last(
    cp_frontier: Option<u64>,
    last_cp_seq: Option<u64>,
    direction: ScanDirection,
) -> Option<u64> {
    match (cp_frontier, last_cp_seq) {
        (Some(frontier), Some(last)) if direction.is_ascending() => {
            Some(frontier.max(last.saturating_add(1)))
        }
        (Some(frontier), Some(last)) => Some(frontier.min(last)),
        (Some(frontier), None) => Some(frontier),
        (None, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysten_common::ZipDebugEqIteratorExt;
    use sui_kvstore::testing::ContentsColumns;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_kvstore::testing::checkpoints_with_user_signatures;
    use sui_kvstore::testing::insert_checkpoint_rows;
    use sui_kvstore::testing::insert_checkpoint_rows_with;
    use sui_rpc_api::ledger_history::cursor::CursorToken;
    use sui_rpc_api::ledger_history::cursor::LedgerPoint;
    use sui_rpc_api::ledger_history::query_options::RangeExhaustion;
    use sui_types::messages_checkpoint::CheckpointContents;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use crate::AlphaFeatures;
    use crate::StageConfig;
    use crate::StagesConfig;
    use crate::served_height::ServedHeight;
    use crate::v2::test_utils::{
        LIST_PIPELINE_METRICS, ascending_options, assert_list_metric_absent, list_counter,
        list_histogram, query_context, query_context_with_registry, start_kv_rpc,
        start_kv_rpc_with_request_concurrency, unparseable_transaction_filter,
    };

    /// A listing of contents rebuilds each row's contents from its contents column and its
    /// transactions' signatures: checkpoint 0's row, with two transactions, has only `cs`, and
    /// checkpoint 1's only `c`.
    #[tokio::test]
    async fn listed_contents_are_rebuilt_from_each_rows_contents_column() {
        const OPERATION: &str = "list_checkpoints";
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let checkpoints = checkpoints_with_user_signatures();
        insert_checkpoint_rows_with(&mock, &checkpoints[0], ContentsColumns::OnlyCs).await;
        insert_checkpoint_rows_with(&mock, &checkpoints[1], ContentsColumns::OnlyC).await;
        let kv_rpc = start_kv_rpc(addr, StagesConfig::default(), AlphaFeatures::default()).await;
        let ctx = kv_rpc
            .query_context(
                OPERATION,
                kv_rpc.limited_client(OPERATION),
                ServedHeight {
                    checkpoint: 1,
                    epoch: 0,
                },
                Default::default(),
            )
            .unwrap();
        let mut request = ListCheckpointsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(2);
        request.read_mask = Some(FieldMask::from_paths(["sequence_number", "contents"]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = list_checkpoints(ctx, request)
            .await
            .expect("construct ListCheckpoints stream")
            .try_collect()
            .await
            .expect("collect ListCheckpoints stream");

        let listed: Vec<_> = responses
            .into_iter()
            .filter_map(|response| response.checkpoint)
            .map(|checkpoint| {
                let contents: CheckpointContents = checkpoint
                    .contents
                    .and_then(|contents| contents.bcs)
                    .expect("contents requested")
                    .deserialize()
                    .expect("contents BCS decodes");
                (checkpoint.sequence_number, *contents.digest())
            })
            .collect();
        let expected: Vec<_> = checkpoints
            .iter()
            .map(|checkpoint| {
                (
                    Some(checkpoint.summary.sequence_number),
                    checkpoint.summary.content_digest,
                )
            })
            .collect();
        assert_eq!(listed, expected);
        mock_server.abort();
    }

    /// With one BigTable permit per request, an unfiltered listing that reads transactions
    /// still completes when the dense `checkpoints` scan feeds more transaction reads than the
    /// `transactions` stage runs at once: the scan's permit is released when its response ends,
    /// not when the stage that waits on later reads gets around to taking the scan's end.
    #[tokio::test]
    async fn unfiltered_listing_with_transactions_completes_with_one_permit() {
        const OPERATION: &str = "list_checkpoints";
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let mut builder = TestCheckpointBuilder::new(0);
        for sender in 1..=4 {
            builder = builder.start_transaction(sender).finish_transaction();
        }
        let checkpoint = builder.build_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        // One transaction per read and one read at a time, so the checkpoint's transactions
        // outnumber the reads the stage takes before it waits for the first to be consumed.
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
        let mut request = ListCheckpointsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(1);
        request.read_mask = Some(FieldMask::from_paths([
            "sequence_number",
            "transactions.digest",
        ]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = tokio::time::timeout(Duration::from_secs(5), async {
            list_checkpoints(ctx, request)
                .await
                .expect("construct ListCheckpoints stream")
                .try_collect()
                .await
                .expect("collect ListCheckpoints stream")
        })
        .await
        .expect("ListCheckpoints hung with one permit");

        let listed: Vec<_> = responses
            .into_iter()
            .filter_map(|response| response.checkpoint)
            .collect();
        let [listed] = listed.as_slice() else {
            panic!("expected one checkpoint, got {listed:?}");
        };
        assert_eq!(listed.sequence_number, Some(0));
        let listed_digests = listed
            .transactions
            .iter()
            .map(|transaction| transaction.digest.clone().expect("digest requested"));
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
                reads(stage::CHECKPOINTS, "completed"),
                reads(stage::CHECKPOINTS, "cancelled"),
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
        let (ctx, server) = query_context("list_checkpoints", 10).await;
        let after_past_tip =
            CursorToken::boundary(Position::Checkpoints { checkpoint: 1_000 }).encode();
        for (start_checkpoint, after) in [(Some(1_000), None), (None, Some(after_past_tip))] {
            let mut options = ascending_options();
            options.after = after;
            let mut request = ListCheckpointsRequest::default();
            request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
            request.start_checkpoint = start_checkpoint;
            request.options = Some(options);
            request.filter = Some(unparseable_transaction_filter());
            let status = match list_checkpoints(ctx.clone(), request).await {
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

    #[test]
    fn resolution_uses_validated_read_mask_predicates() {
        let mut masks =
            "sequence_number;transactions.digest;objects;transactions.digest,objects".split(';');
        let actual: [&str; 4] = std::array::from_fn(|_| {
            let mask = FieldMask::from_str(masks.next().unwrap());
            mask.validate::<Checkpoint>()
                .expect("valid checkpoint mask");
            let mask = FieldMaskTree::from(mask);
            let objects = mask.contains(Checkpoint::OBJECTS_FIELD);
            checkpoint_resolution(objects, needs_transactions_or_objects(&mask))
        });
        assert_eq!(actual, ["summary", "transactions", "objects", "objects"]);
    }

    #[tokio::test]
    async fn item_limit_records_complete_metric_matrix_after_render_ahead() {
        let (ctx, registry, server) = query_context_with_registry("list_checkpoints", 10).await;
        let mut proto_options = ascending_options();
        proto_options.limit = Some(3);
        let options = QueryOptions::checkpoints_from_proto(Some(&proto_options), 10, 100).unwrap();
        let rendered_stream = stream::iter([
            Ok::<_, RenderAheadError<ResolvedScanStop<u64>, RpcError>>(ResolvedWatermarked::Item(
                (7, Checkpoint::default(), Duration::from_millis(1)),
            )),
            Ok(ResolvedWatermarked::Item((
                8,
                Checkpoint::default(),
                Duration::from_millis(1),
            ))),
            Ok(ResolvedWatermarked::Item((
                9,
                Checkpoint::default(),
                Duration::from_millis(1),
            ))),
        ])
        .boxed();

        let responses: Vec<_> = drive_rendered_checkpoints(
            ctx,
            rendered_stream,
            checkpoint_resolution(true, true),
            options,
            RangeEnd {
                exhaustion: RangeExhaustion::CheckpointBound,
                position: Position::Checkpoints { checkpoint: 10 },
                cursor_position: LedgerPoint::checkpoint_start(10),
                natural_end_claim: Some(9),
            },
            7,
            ScanDirection::Ascending,
            false,
            (None, None),
            7..10,
            Instant::now(),
        )
        .try_collect()
        .await
        .expect("collect rendered checkpoint responses");
        server.abort();

        assert_eq!(responses.len(), 3, "item limit emits no terminal frame");
        for (index, (response, checkpoint)) in
            responses.iter().zip_debug_eq([7u64, 8, 9]).enumerate()
        {
            assert!(
                response.checkpoint.is_some(),
                "response {index} has payload"
            );
            let watermark = response
                .watermark
                .as_ref()
                .unwrap_or_else(|| panic!("response {index} has watermark"));
            assert_eq!(
                watermark.cursor.as_ref(),
                Some(&CursorToken::item(Position::Checkpoints { checkpoint }).encode())
            );
            assert_eq!(watermark.checkpoint, Some(checkpoint));
            // Ascending, an item frame resumes right after its checkpoint.
            assert_eq!(
                watermark.cursor_position,
                Some(
                    LedgerPoint::checkpoint_start(checkpoint + 1)
                        .to_ledger_position(&Position::Checkpoints { checkpoint })
                )
            );
            if index < 2 {
                assert!(response.end.is_none(), "response {index} is not terminal");
            } else {
                assert_eq!(
                    response.end.as_ref().map(|end| end.reason()),
                    Some(QueryEndReason::ItemLimit)
                );
            }
        }

        let expected_page_bytes = responses
            .iter()
            .map(|response| response.encoded_len() as f64)
            .sum::<f64>();
        let families = registry.gather();
        for (name, count) in [
            ("kv_rpc_response_render_latency_ms", 3),
            ("kv_rpc_stream_frame_yield_wait_ms", 3),
            ("kv_rpc_response_page_bytes", 3),
            ("kv_rpc_stream_first_frame_latency_ms", 1),
            ("kv_rpc_final_stream_poll_wait_ms", 3),
        ] {
            let histogram = list_histogram(&families, name, "list_checkpoints", "objects");
            assert_eq!(histogram.get_sample_count(), count);
        }
        let page_bytes = list_histogram(
            &families,
            "kv_rpc_response_page_bytes",
            "list_checkpoints",
            "objects",
        );
        assert_eq!(page_bytes.get_sample_sum(), expected_page_bytes);
        assert_list_metric_absent(&families, "kv_rpc_stream_watermark_frames_total");
    }

    #[tokio::test]
    async fn empty_range_metric_coverage_records_terminal_frame_metrics() {
        let (ctx, registry, server) = query_context_with_registry("list_checkpoints", 10).await;
        let mut request = ListCheckpointsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(0);
        request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = list_checkpoints(ctx, request)
            .await
            .expect("construct checkpoint stream")
            .try_collect()
            .await
            .expect("collect checkpoint stream");
        server.abort();

        assert_eq!(responses.len(), 1, "empty range has one terminal frame");
        let response = &responses[0];
        assert!(
            response.checkpoint.is_none(),
            "terminal frame has no payload"
        );
        assert_eq!(
            response.end.as_ref().and_then(|end| end.reason),
            Some(QueryEndReason::CheckpointBound as i32),
        );
        let watermark = response
            .watermark
            .as_ref()
            .expect("natural completion proves a terminal boundary");
        let expected_cursor =
            CursorToken::boundary(Position::Checkpoints { checkpoint: 0 }).encode();
        assert_eq!(watermark.cursor.as_ref(), Some(&expected_cursor));
        assert_eq!(watermark.checkpoint, None);
        // The empty window echoes the request's start.
        let start = Position::Checkpoints { checkpoint: 0 };
        assert_eq!(
            watermark.cursor_position,
            Some(LedgerPoint::checkpoint_start(0).to_ledger_position(&start))
        );
        let families = registry.gather();
        for name in LIST_PIPELINE_METRICS {
            match name {
                "kv_rpc_stream_first_frame_latency_ms" | "kv_rpc_stream_frame_yield_wait_ms" => {
                    let histogram = list_histogram(&families, name, "list_checkpoints", "summary");
                    assert_eq!(histogram.get_sample_count(), 1);
                }
                "kv_rpc_stream_watermark_frames_total" => {
                    let counter = list_counter(&families, name, "list_checkpoints");
                    assert_eq!(counter.value(), 1.0);
                }
                _ => assert_list_metric_absent(&families, name),
            }
        }
    }

    #[tokio::test]
    async fn cursor_bounded_empty_range_emits_terminal_cursor_without_false_checkpoint_bound() {
        let (ctx, server) = query_context("test_list_checkpoints_cursor_end", 10).await;
        let mut options = ascending_options();
        options.before =
            Some(CursorToken::boundary(Position::Checkpoints { checkpoint: 0 }).encode());
        let expected_cursor = options.before.clone();
        let mut request = ListCheckpointsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(10);
        request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
        request.options = Some(options);

        let responses: Vec<_> = list_checkpoints(ctx, request)
            .await
            .expect("construct checkpoint stream")
            .try_collect()
            .await
            .expect("collect checkpoint stream");
        server.abort();

        assert_eq!(responses.len(), 1, "empty range has one terminal frame");
        let response = &responses[0];
        assert!(
            response.checkpoint.is_none(),
            "terminal frame has no payload"
        );
        let watermark = response
            .watermark
            .as_ref()
            .expect("cursor truncation carries its resolved boundary cursor");
        assert_eq!(
            watermark.cursor.as_ref(),
            expected_cursor.as_ref(),
            "terminal cursor is the exclusive client boundary"
        );
        assert_eq!(
            watermark.checkpoint, None,
            "cursor truncation must not claim natural checkpoint completion"
        );
        // The bound at the window's start places the terminal there, without a read.
        let start = Position::Checkpoints { checkpoint: 0 };
        assert_eq!(
            watermark.cursor_position,
            Some(LedgerPoint::checkpoint_start(0).to_ledger_position(&start))
        );
        assert_eq!(
            response.end.as_ref().and_then(|end| end.reason),
            Some(QueryEndReason::CursorBound as i32),
        );
    }

    #[test]
    fn scan_limit_terminal_frames_use_checkpoint_domain_in_both_directions() {
        // Frontiers are transaction-lane points; the checkpoint cursor reads only their checkpoint.
        let placed_in = |checkpoint| LedgerPoint::transaction(checkpoint, 7);
        for (
            direction,
            entry_checkpoint,
            frontier,
            initial_proof,
            expected_cursor,
            expected_proof,
        ) in [
            (
                ScanDirection::Ascending,
                0,
                LedgerPoint::GENESIS,
                None,
                0,
                None,
            ),
            (ScanDirection::Ascending, 10, placed_in(10), None, 10, None),
            (ScanDirection::Descending, 10, placed_in(10), None, 11, None),
            (
                ScanDirection::Ascending,
                0,
                placed_in(10),
                Some(5),
                10,
                Some(9),
            ),
            (
                ScanDirection::Descending,
                u64::MAX,
                placed_in(10),
                Some(20),
                11,
                Some(11),
            ),
            (
                ScanDirection::Ascending,
                0,
                placed_in(10),
                Some(15),
                16,
                Some(15),
            ),
            (
                ScanDirection::Descending,
                u64::MAX,
                placed_in(10),
                Some(5),
                5,
                Some(5),
            ),
        ] {
            let mut proto_options = ascending_options();
            if !direction.is_ascending() {
                proto_options.ordering =
                    Some(sui_rpc::proto::sui::rpc::v2::Ordering::Descending as i32);
            }
            let options =
                QueryOptions::checkpoints_from_proto(Some(&proto_options), 10, 100).unwrap();
            let mut covered = initial_proof;
            let response = terminal_response_from_scan_stop(
                // A checkpoint terminal takes its cursor from the frontier's checkpoint alone.
                ResolvedScanStop::ScanLimit {
                    position: 0,
                    frontier,
                },
                &options,
                entry_checkpoint,
                &mut covered,
            )
            .expect("representable checkpoint frontier");

            assert!(response.checkpoint.is_none(), "terminal has no payload");
            assert_eq!(
                response.end.as_ref().map(|end| end.reason()),
                Some(QueryEndReason::ScanLimit)
            );
            let watermark = response.watermark.expect("terminal watermark");
            let cursor = Position::Checkpoints {
                checkpoint: expected_cursor,
            };
            assert_eq!(
                CursorToken::decode(watermark.cursor.as_deref().expect("cursor")).unwrap(),
                CursorToken::boundary(cursor)
            );
            assert_eq!(
                watermark.cursor_position,
                Some(LedgerPoint::checkpoint_start(expected_cursor).to_ledger_position(&cursor)),
                "a checkpoint cursor's coordinate is its own ledger point"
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

    #[test]
    fn backend_fault_and_cancellation_return_status_without_query_end() {
        let options =
            QueryOptions::checkpoints_from_proto(Some(&ascending_options()), 10, 100).unwrap();
        for (stop, expected_code) in [
            (ResolvedScanStop::Cancelled, tonic::Code::Cancelled),
            (
                ResolvedScanStop::Fault(anyhow::anyhow!("injected backend fault")),
                tonic::Code::Internal,
            ),
        ] {
            let mut covered = None;
            let entry_checkpoint = 0;
            let error =
                terminal_response_from_scan_stop(stop, &options, entry_checkpoint, &mut covered)
                    .expect_err("fault/cancellation must not produce a QueryEnd response");
            assert_eq!(error.into_status_proto().code, expected_code as i32);
        }
    }

    #[test]
    fn clamp_passes_through_when_no_item_emitted() {
        assert_eq!(
            clamp_cp_frontier_past_last(Some(10), None, ScanDirection::Ascending),
            Some(10),
        );
        assert_eq!(
            clamp_cp_frontier_past_last(Some(10), None, ScanDirection::Descending),
            Some(10),
        );
    }

    #[test]
    fn clamp_returns_none_when_translation_failed() {
        assert_eq!(
            clamp_cp_frontier_past_last(None, None, ScanDirection::Ascending),
            None,
        );
        assert_eq!(
            clamp_cp_frontier_past_last(None, Some(10), ScanDirection::Ascending),
            None,
        );
        assert_eq!(
            clamp_cp_frontier_past_last(None, Some(10), ScanDirection::Descending),
            None,
        );
    }

    #[test]
    fn clamp_ascending_advances_past_last_emitted_cp() {
        // Frontier behind the last emitted cp — clamp up to last+1 so we
        // don't re-request a cp already delivered.
        assert_eq!(
            clamp_cp_frontier_past_last(Some(5), Some(10), ScanDirection::Ascending),
            Some(11),
        );
        // Frontier exactly at the last emitted cp — same regression
        // shape: clamp to last+1.
        assert_eq!(
            clamp_cp_frontier_past_last(Some(10), Some(10), ScanDirection::Ascending),
            Some(11),
        );
        // Frontier already past last — pass through unchanged.
        assert_eq!(
            clamp_cp_frontier_past_last(Some(20), Some(10), ScanDirection::Ascending),
            Some(20),
        );
    }

    #[test]
    fn clamp_descending_advances_past_last_emitted_cp() {
        // Descending: "advanced" means smaller cp. Frontier > last is
        // behind — clamp down to last (equivalent to the item's own
        // resume in descending).
        assert_eq!(
            clamp_cp_frontier_past_last(Some(20), Some(10), ScanDirection::Descending),
            Some(10),
        );
        // Frontier at last is the boundary case.
        assert_eq!(
            clamp_cp_frontier_past_last(Some(10), Some(10), ScanDirection::Descending),
            Some(10),
        );
        // Frontier already past last (smaller) — pass through.
        assert_eq!(
            clamp_cp_frontier_past_last(Some(5), Some(10), ScanDirection::Descending),
            Some(5),
        );
    }

    #[test]
    fn clamp_ascending_saturates_at_u64_max() {
        // last = u64::MAX means there is no cp past it; saturating_add
        // stays at MAX so we don't wrap into 0 and re-request from the
        // start.
        assert_eq!(
            clamp_cp_frontier_past_last(Some(5), Some(u64::MAX), ScanDirection::Ascending),
            Some(u64::MAX),
        );
    }
}
