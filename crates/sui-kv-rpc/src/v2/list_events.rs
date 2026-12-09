// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use prost::Message;
use sui_inverted_index::ScanStop;
use sui_inverted_index::event_seq;
use sui_kvstore::RowFilter;
use sui_kvstore::TransactionData;
use sui_kvstore::TxSeqDigestData;
use sui_kvstore::tables::transactions::col;
use sui_kvstore::tables::tx_seq_digest;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::merge::Merge;
use sui_rpc::proto::sui::rpc::v2::Event as ProtoEvent;
use sui_rpc::proto::sui::rpc::v2::ListEventsRequest;
use sui_rpc::proto::sui::rpc::v2::ListEventsResponse;
use sui_rpc::proto::sui::rpc::v2::QueryEnd;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc_api::ErrorReason;
use sui_rpc_api::RpcError;
use sui_rpc_api::ledger_history::checkpoint_positions::CheckpointPositions;
use sui_rpc_api::ledger_history::cursor::LedgerPoint;
use sui_rpc_api::ledger_history::cursor::Position;
use sui_rpc_api::ledger_history::query_options::IntraTxCoordinate;
use sui_rpc_api::ledger_history::query_options::IntraTxScanBounds;
use sui_rpc_api::ledger_history::query_options::QueryOptions;
use sui_rpc_api::ledger_history::query_options::ResolvedCheckpointRange;
use sui_rpc_api::ledger_history::query_options::ResolvedScan;
use sui_rpc_api::ledger_history::query_options::validate_checkpoint_bounds;
use sui_rpc_api::ledger_history::watermark::RangeEnd;
use sui_rpc_api::ledger_history::watermark::ScanTerminal;
use sui_rpc_api::ledger_history::watermark::advance_covered_bound_before_checkpoint;
use sui_rpc_api::ledger_history::watermark::boundary_watermark;
use sui_rpc_api::ledger_history::watermark::item_watermark;
use sui_rpc_api::proto::google::rpc::bad_request::FieldViolation;
use sui_types::digests::TransactionDigest;
use tracing::Instrument;
use tracing::debug_span;
use tracing::info;

use crate::PackageResolver;
use crate::bigtable_client::BigTableClient;
use crate::config::PipelineStage;
use crate::config::ResolvedStageConfig;
use crate::operation::QueryContext;
use crate::pipeline::InputOrderEmitter;
use crate::pipeline::MissingRow;
use crate::pipeline::RenderAheadError;
use crate::pipeline::ResolvedScanStop;
use crate::pipeline::ResolvedWatermarked;
use crate::pipeline::SeekUnit;
use crate::pipeline::Watermarked;
use crate::pipeline::pipelined_chunks;
use crate::pipeline::pipelined_keyed_batches;
use crate::pipeline::render_ahead;
use crate::pipeline::resolve_scan_watermarks;
use crate::pipeline::take_items;
use crate::render::render_json;
use crate::request_cache::CacheFetcher;

const EVENT_READ_MASK_DEFAULT: &str = sui_rpc_api::read_mask_defaults::EVENT;

pub(crate) type ListEventsStream = BoxStream<'static, Result<ListEventsResponse, RpcError>>;

fn event_resolution(wants_json: bool) -> &'static str {
    if wants_json { "json" } else { "no_json" }
}

pub(crate) async fn list_events(
    ctx: QueryContext,
    request: ListEventsRequest,
) -> Result<ListEventsStream, RpcError> {
    let started = Instant::now();
    let filtered = request.filter.is_some();
    let client: BigTableClient = ctx.client().clone();
    let resolver: crate::PackageResolver = ctx.package_resolver().clone();
    let checkpoint_hi_exclusive = ctx.checkpoint_hi_exclusive();
    let lh = ctx.ledger_history();
    let endpoint = lh.list_events();
    let tx_seq_digest_stage = ctx.stage(PipelineStage::TxSeqDigest);
    let transactions_stage = ctx.stage(PipelineStage::Transactions);

    let (start_checkpoint, end_checkpoint) = (request.start_checkpoint, request.end_checkpoint);
    validate_checkpoint_bounds(start_checkpoint, end_checkpoint)?;
    let positions = CheckpointPositions::from_events_request(&request)?;
    let read_mask = Arc::new(validate_event_read_mask(request.read_mask)?);
    let options = QueryOptions::events_from_proto(
        request.options.as_ref(),
        endpoint.default_limit_items,
        endpoint.max_limit_items,
    )?;
    // Compiled before the range resolves, so an invalid filter is `InvalidArgument` even for a
    // request that leaves nothing to scan.
    let filter_query = request
        .filter
        .as_ref()
        .map(|filter| ctx.event_filter_query(filter))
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
    let wants_json = read_mask.contains(ProtoEvent::JSON_FIELD.name);
    let resolution = event_resolution(wants_json);

    let (event_range, range_end) =
        resolve_event_range(&client, checkpoint_range, &positions, &options)
            .instrument(debug_span!("resolve_event_range"))
            .await?;
    let exhaustion = event_range.exhaustion;
    let entry_checkpoint = event_range.entry_checkpoint;
    let event_bounds = event_range.bounds;
    let scan_tx_seqs = event_bounds.tx_range();
    let scan_start_tx_seq = scan_tx_seqs.as_ref().map(|range| range.start);
    let scan_end_tx_seq = scan_tx_seqs.map(|range| range.end);

    if event_range.is_empty() {
        info!(
            client_ip = ctx.client_identity().client_ip_field(),
            upstream_request_id = ctx.client_identity().upstream_request_id.as_deref(),
            start_checkpoint,
            end_checkpoint,
            scan_start_tx_seq,
            scan_end_tx_seq,
            filtered,
            wants_json,
            limit_items,
            ?ordering,
            emitted = 0,
            elapsed_ms = started.elapsed().as_millis(),
            "list_events: empty range"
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

    let spec = ctx.event_bitmap_spec();
    let scan_budget = ctx.ledger_history().bitmap_bucket_budget_event();
    let frontier_to_position: fn(u64) -> IntraTxCoordinate = if filtered {
        |seq| IntraTxCoordinate::from(event_seq::decode_event_seq(seq))
    } else {
        IntraTxCoordinate::start_of_tx
    };

    // Stage A: stream of EventRefs. Filtered requests discover event positions
    // through the event bitmap. Unfiltered requests scan tx_seq_digest rows and
    // expand each row's event_count into concrete EventRefs.
    let event_ref_stream: BoxStream<
        'static,
        Result<Watermarked<EventRef, IntraTxCoordinate>, ScanStop>,
    > = if let Some(query) = filter_query {
        client
            .eval_bitmap_query_stream(
                query,
                event_seq::packed_range(event_bounds.lo, event_bounds.hi),
                spec,
                options.scan_direction(),
                scan_budget,
                ctx.bitmap_skip_policy(),
                ctx.watermark_pacing(exhaustion),
                ctx.bitmap_scan_observer(),
            )
            .map_ok(|m| {
                m.map_item(|seq| EventRef {
                    position: IntraTxCoordinate::from(event_seq::decode_event_seq(seq)),
                    tx_seq_digest: None,
                })
                .map_watermark(|seq| IntraTxCoordinate::from(event_seq::decode_event_seq(seq)))
            })
            .boxed()
    } else {
        unfiltered_event_refs(
            client.clone(),
            event_bounds,
            options.clone(),
            endpoint.max_limit_items as usize,
        )
    };
    let ref_stream = take_items(event_ref_stream, limit_items);

    // Stage B (filtered path only): enrich refs with tx_seq_digest. The
    // unfiltered path already populates `tx_seq_digest` from point lookups,
    // so we skip this stage there.
    let ref_with_digest_stream: BoxStream<
        'static,
        Result<Watermarked<EventRef, IntraTxCoordinate>, ScanStop>,
    > = if filtered {
        pipelined_chunks(
            ref_stream,
            tx_seq_digest_stage.max_seeks_per_read,
            tx_seq_digest_stage.concurrency,
            tx_seq_digest_stage.min_seeks_per_split_read,
            // A transaction's events share its `tx_seq_digest` row, so they
            // count as one key and are never split between reads.
            SeekUnit::BucketRun {
                group: |event: &EventRef| tx_seq_digest::forward_bucket_id(event.position.tx_seq),
                key: |event: &EventRef| event.position.tx_seq,
                max_keys_per_read: tx_seq_digest_stage
                    .max_keys_per_read
                    .expect("tx-seq-digest reads have a key cap"),
            },
            {
                let client = client.clone();
                move |refs| {
                    let client = client.clone();
                    async move {
                        attach_tx_seq_digests(client, refs)
                            .await
                            .map(|s| s.map_err(ScanStop::Fault).boxed())
                            .map_err(ScanStop::Fault)
                    }
                }
            },
        )
    } else {
        ref_stream
    };

    // Stage C: Watermarked<EventRef> -> Watermarked<(EventRef, Arc<TransactionData>)>.
    let tx_ref_stream =
        event_transactions(ref_with_digest_stream, client.clone(), transactions_stage);

    let event_stream = resolve_scan_watermarks(
        tx_ref_stream,
        client.event_wm_resolver(direction),
        frontier_to_position,
    );

    // Stage D: render. Spawned render tasks are admitted up to this endpoint's
    // render-ahead bound. Admitted tasks run freely while their results remain
    // ordered, and frontier watermarks pass through unchanged.
    //
    // Package resolution uses the server-global `PackageResolver`, backed by
    // a cross-request LRU over the raw BigTable client. It is intentionally
    // outside this request's downstream BigTable semaphore: tying a global
    // cache miss to one request's budget would let that request's budget stall
    // unrelated requests waiting on the same package. The admission bound
    // limits this request's concurrent render/package-resolution attempts.
    //
    // TODO: add global single-flight dedupe around package cache misses so
    // concurrent requests for the same uncached package share one BigTable
    // fetch.
    let mut rendered_stream = render_ahead(event_stream, endpoint.render_ahead, {
        let resolver = resolver.clone();
        let read_mask = read_mask.clone();
        move |(event_ref, tx)| {
            let resolver = resolver.clone();
            let read_mask = read_mask.clone();
            async move {
                let render_started = Instant::now();
                let rendered =
                    render_event(event_ref, &tx, &read_mask, &resolver, wants_json).await?;
                Ok::<_, RpcError>((rendered, render_started.elapsed()))
            }
        }
    });

    Ok(async_stream::try_stream! {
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
                Ok(ResolvedWatermarked::Item((rendered, render_elapsed))) => {
                    let item_checkpoint = rendered.checkpoint_number;
                    covered_checkpoint_bound = advance_covered_bound_before_checkpoint(
                        covered_checkpoint_bound,
                        item_checkpoint,
                        entry_checkpoint,
                        &options,
                    );
                    let watermark = item_watermark(
                        Position::Events {
                            tx_seq: rendered.position.tx_seq,
                            event_index: rendered.position.index,
                            public_position: LedgerPoint::event(
                                item_checkpoint,
                                rendered.tx_offset as u64,
                                rendered.position.index,
                            ),
                        },
                        direction,
                        covered_checkpoint_bound,
                    );
                    emitted += 1;
                    ctx.observe_response_render(resolution, render_elapsed);
                    let mut response = event_item_response(rendered.event, watermark);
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
                    let watermark = event_frontier_watermark(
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
            wants_json,
            limit_items,
            ?ordering,
            emitted,
            ?terminal_reason,
            elapsed_ms = started.elapsed().as_millis(),
            "list_events: done"
        );
    }
    .boxed())
}

fn watermark_response(watermark: Watermark) -> ListEventsResponse {
    let mut response = ListEventsResponse::default();
    response.watermark = Some(watermark);
    response
}

fn event_item_response(event: ProtoEvent, watermark: Watermark) -> ListEventsResponse {
    let mut response = ListEventsResponse::default();
    response.event = Some(event);
    response.watermark = Some(watermark);
    response
}

/// Stage B: for filtered refs (no `tx_seq_digest`), dedupe tx_seqs in the
/// chunk, fetch their digests via one multi-get, and emit enriched refs in
/// input ref-index order. A single arriving digest can release multiple
/// refs (multiple events from one tx).
async fn attach_tx_seq_digests(
    client: BigTableClient,
    refs: Vec<EventRef>,
) -> Result<BoxStream<'static, Result<EventRef, anyhow::Error>>, anyhow::Error> {
    if refs.is_empty() {
        return Ok(futures::stream::empty().boxed());
    }

    let mut unique_seqs: Vec<u64> = refs.iter().map(|p| p.position.tx_seq).collect();
    unique_seqs.sort_unstable();
    unique_seqs.dedup();
    // tx_seq -> indices of refs sharing that tx_seq, so a single arriving
    // digest can release all dependent refs at once.
    let mut indices_by_seq: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, p) in refs.iter().enumerate() {
        indices_by_seq.entry(p.position.tx_seq).or_default().push(i);
    }

    let digest_stream = client.resolve_tx_digests_stream(unique_seqs).await?;
    Ok(async_stream::try_stream! {
        // Keyed by ref index so the emitter releases in input-ref order.
        let input_indices: Vec<usize> = (0..refs.len()).collect();
        let mut emitter: InputOrderEmitter<usize, EventRef> =
            InputOrderEmitter::new(input_indices);
        futures::pin_mut!(digest_stream);
        while let Some(row) = digest_stream.next().await {
            let row = row?;
            let idxs = indices_by_seq
                .remove(&row.tx_sequence_number)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "list_events: unexpected transaction digest row {}",
                        row.tx_sequence_number
                    )
                })?;
            for idx in idxs {
                let mut p = refs[idx];
                p.tx_seq_digest = Some(row);
                for v in emitter.push(
                    idx,
                    p,
                    "list_events: transaction digest lookup for selected event",
                )? {
                    yield v;
                }
            }
        }
        for v in emitter.finish("list_events: missing selected event transaction digest")? {
            yield v;
        }
    }
    .boxed())
}

/// Stage C's output: each event with its transaction's row.
type EventTransactions = BoxStream<
    'static,
    Result<Watermarked<(EventRef, Arc<TransactionData>), IntraTxCoordinate>, ScanStop>,
>;

/// Stage C: emit each event, in input order, with the `transactions` row of
/// its transaction, read with the columns events are rendered from.
///
/// The reads are planned in transactions, not events: each event lists its
/// transaction's digest as its one key of [`pipelined_keyed_batches`], so a
/// read carries up to `max-seeks-per-read` transactions the request has not
/// already read or started reading. An event whose transaction an earlier event
/// already covers adds nothing to a read's size, so a transaction is read once
/// however many events, reads or bursts its events span. Bursts close at
/// `concurrency × max-seeks-per-read` events.
fn event_transactions(
    events: BoxStream<'static, Result<Watermarked<EventRef, IntraTxCoordinate>, ScanStop>>,
    client: BigTableClient,
    transactions_stage: ResolvedStageConfig,
) -> EventTransactions {
    let keyed_events = events
        .map(|frame| -> Result<_, ScanStop> {
            Ok(match frame? {
                Watermarked::Item(event) => {
                    let digest = transaction_digest(&event)?;
                    Watermarked::Item((event, vec![digest]))
                }
                Watermarked::Watermark(position) => Watermarked::Watermark(position),
            })
        })
        .boxed();
    let fetcher: Arc<dyn CacheFetcher<TransactionDigest, Arc<TransactionData>>> =
        Arc::new(EventTransactionFetcher {
            client,
            column_filter: BigTableClient::column_filter(&[col::EVENTS, col::CHECKPOINT_NUMBER]),
        });
    pipelined_keyed_batches(
        keyed_events,
        transactions_stage.max_seeks_per_read,
        transactions_stage.concurrency,
        transactions_stage.min_seeks_per_split_read,
        fetcher,
        MissingRow::Error,
    )
    .map(|frame| -> Result<_, ScanStop> {
        Ok(match frame? {
            Watermarked::Item((event, transactions)) => {
                // `transactions` holds the row of every key the event listed:
                // its transaction's.
                let digest = transaction_digest(&event)?;
                Watermarked::Item((event, transactions[&digest].clone()))
            }
            Watermarked::Watermark(position) => Watermarked::Watermark(position),
        })
    })
    .boxed()
}

/// The digest of `event`'s transaction. Every ref reaching stage C carries
/// its `tx_seq_digest` row: unfiltered discovery reads it, and stage B
/// attaches it to filtered refs.
fn transaction_digest(event: &EventRef) -> Result<TransactionDigest, anyhow::Error> {
    event.tx_seq_digest.map(|row| row.digest).ok_or_else(|| {
        anyhow::anyhow!(
            "list_events: selected event {}/{} is missing transaction digest",
            event.position.tx_seq,
            event.position.index
        )
    })
}

/// Reads `transactions` rows with the columns events are rendered from.
struct EventTransactionFetcher {
    client: BigTableClient,
    column_filter: RowFilter,
}

#[async_trait::async_trait]
impl CacheFetcher<TransactionDigest, Arc<TransactionData>> for EventTransactionFetcher {
    async fn fetch(
        &self,
        digests: Vec<TransactionDigest>,
    ) -> Result<
        BoxStream<'static, Result<(TransactionDigest, Arc<TransactionData>), RpcError>>,
        RpcError,
    > {
        let stream = self
            .client
            .get_transactions_stream(digests, Some(self.column_filter.clone()))
            .await?;
        Ok(stream
            .map(|row| {
                row.map(|(digest, tx)| (digest, Arc::new(tx)))
                    .map_err(RpcError::from)
            })
            .boxed())
    }
}

/// Carries the rendered `Event` plus the checkpoint, position in its
/// checkpoint, and event position the main loop needs to update the
/// watermark.
struct RenderedEvent {
    event: ProtoEvent,
    checkpoint_number: u64,
    /// The index of the event's transaction in its checkpoint.
    tx_offset: u32,
    position: IntraTxCoordinate,
}

async fn render_event(
    event_ref: EventRef,
    tx: &TransactionData,
    read_mask: &FieldMaskTree,
    resolver: &PackageResolver,
    wants_json: bool,
) -> Result<RenderedEvent, RpcError> {
    // Stage C requires every ref's `tx_seq_digest` row (see `transaction_digest`).
    let tx_offset = event_ref
        .tx_seq_digest
        .map(|row| row.tx_offset)
        .ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                format!(
                    "list_events: selected event {}/{} is missing its transaction index",
                    event_ref.position.tx_seq, event_ref.position.index
                ),
            )
        })?;
    let tx_events = tx.events.as_ref().ok_or_else(|| {
        RpcError::new(
            tonic::Code::Internal,
            format!(
                "list_events: selected event {}/{} transaction {} has no events column",
                event_ref.position.tx_seq, event_ref.position.index, tx.digest
            ),
        )
    })?;
    let event = tx_events
        .data
        .get(event_ref.position.index as usize)
        .ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                format!(
                    "list_events: selected event {}/{} index out of range for transaction {}",
                    event_ref.position.tx_seq, event_ref.position.index, tx.digest
                ),
            )
        })?;

    let mut proto_event = ProtoEvent::merge_from(event, read_mask);
    if wants_json {
        proto_event.json = render_json(resolver, &event.type_, &event.contents)
            .await
            .map(Box::new);
    }

    // The event's ledger position rides on the `Event` message itself rather
    // than the response frame; populate each position field only when the read
    // mask requests it. Authenticated-stream clients that need to reconstruct
    // the `EventCommitment` leaf ask for these paths.
    if read_mask.contains(ProtoEvent::CHECKPOINT_FIELD.name) {
        proto_event.checkpoint = Some(tx.checkpoint_number);
    }
    if read_mask.contains(ProtoEvent::TRANSACTION_DIGEST_FIELD.name) {
        proto_event.transaction_digest = Some(tx.digest.to_string());
    }
    if read_mask.contains(ProtoEvent::TRANSACTION_INDEX_FIELD.name) {
        proto_event.transaction_index = Some(tx_offset as u64);
    }
    if read_mask.contains(ProtoEvent::EVENT_INDEX_FIELD.name) {
        proto_event.event_index = Some(event_ref.position.index);
    }

    Ok(RenderedEvent {
        event: proto_event,
        checkpoint_number: tx.checkpoint_number,
        tx_offset,
        position: event_ref.position,
    })
}

fn end_response(watermark: Watermark, reason: QueryEndReason) -> ListEventsResponse {
    let mut end = QueryEnd::default();
    end.reason = Some(reason as i32);

    let mut response = ListEventsResponse::default();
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
) -> Result<(ListEventsResponse, QueryEndReason), RpcError> {
    let terminal = range_end.terminal();
    let reason = terminal.reason()?;
    Ok((
        end_response(terminal.into_watermark(covered_checkpoint_bound), reason),
        reason,
    ))
}

/// The Boundary watermark of an event scan frontier at `position`, placed as
/// `frontier` (see [`ResolvedScanStop`]).
fn event_frontier_watermark(
    options: &QueryOptions,
    entry_checkpoint: u64,
    covered_checkpoint_bound: &mut Option<u64>,
    position: IntraTxCoordinate,
    frontier: LedgerPoint,
) -> Watermark {
    *covered_checkpoint_bound = advance_covered_bound_before_checkpoint(
        *covered_checkpoint_bound,
        frontier.checkpoint,
        entry_checkpoint,
        options,
    );
    boundary_watermark(
        Position::Events {
            tx_seq: position.tx_seq,
            event_index: position.index,
            public_position: frontier,
        },
        *covered_checkpoint_bound,
    )
}

fn terminal_response_from_scan_stop(
    stop: ResolvedScanStop<IntraTxCoordinate>,
    options: &QueryOptions,
    entry_checkpoint: u64,
    covered_checkpoint_bound: &mut Option<u64>,
) -> Result<ListEventsResponse, RpcError> {
    let (position, frontier) = stop.into_scan_limit()?;
    let terminal = ScanTerminal::ScanLimit {
        watermark: event_frontier_watermark(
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

/// A reference to a single event from the bitmap scan or tx_seq_digest lookup,
/// carrying just enough to look up the concrete event after a bulk tx fetch.
/// Unfiltered discovery already reads tx_seq_digest rows to enumerate real
/// events, so those rows are carried forward instead of being fetched again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EventRef {
    position: IntraTxCoordinate,
    tx_seq_digest: Option<TxSeqDigestData>,
}

/// Range-scan `tx_seq_digest` across the tx range covered by `bounds`,
/// using each row's `event_count` to enumerate real event coordinates per tx
/// without touching the tx body. This direct driver source speaks the terminal
/// [`ScanStop`] type because it is its own single-source merge.
///
/// The scan stops reading after the row that brings the in-bounds events read
/// so far to `options.limit_items`. The caller takes this stream through
/// [`take_items`] with that same limit, which ends the page at its last item
/// without polling for another, so neither the rows past that row nor the
/// stream's end after it (natural, or the SCAN_LIMIT stop of a clamped range)
/// is ever observed.
fn unfiltered_event_refs(
    client: BigTableClient,
    bounds: IntraTxScanBounds,
    options: QueryOptions,
    source_limit: usize,
) -> BoxStream<'static, Result<Watermarked<EventRef, IntraTxCoordinate>, ScanStop>> {
    async_stream::try_stream! {
        let Some(tx_range) = bounds.tx_range() else {
            return;
        };
        let (scan_range, scan_limited, frontier_tx) =
            clamp_tx_scan_range(tx_range, source_limit, &options);
        let page_items = options.limit_items;
        let mut events_read = 0usize;
        let rows = client
            .scan_tx_seq_digests_stream_until(
                scan_range,
                options.scan_direction(),
                source_limit,
                move |row| {
                    events_read += in_bounds_event_count(row, bounds);
                    events_read >= page_items
                },
            )
            .await
            .map_err(|e| ScanStop::Fault(anyhow::Error::new(e)))?;

        futures::pin_mut!(rows);
        while let Some(row) = rows.next().await {
            for event_ref in expand_event_refs(row?, bounds, &options) {
                yield Watermarked::Item(event_ref);
            }
        }

        if scan_limited {
            Err(ScanStop::ScanLimit {
                scan_frontier: frontier_tx,
            })?;
        }
    }
    .boxed()
}

fn clamp_tx_scan_range(
    tx_range: std::ops::Range<u64>,
    source_limit: usize,
    options: &QueryOptions,
) -> (std::ops::Range<u64>, bool, u64) {
    let source_limit = source_limit as u64;
    if options.is_ascending() {
        let end = tx_range
            .start
            .saturating_add(source_limit)
            .min(tx_range.end);
        (tx_range.start..end, end < tx_range.end, end)
    } else {
        let start = tx_range
            .end
            .saturating_sub(source_limit)
            .max(tx_range.start);
        (start..tx_range.end, start > tx_range.start, start)
    }
}

fn expand_event_refs(
    row: TxSeqDigestData,
    bounds: IntraTxScanBounds,
    options: &QueryOptions,
) -> Vec<EventRef> {
    if row.event_count == 0 {
        return Vec::new();
    }

    let mut refs = Vec::with_capacity(row.event_count as usize);
    if options.is_ascending() {
        for index in 0..row.event_count {
            push_event_ref_if_in_bounds(&mut refs, row, index, bounds);
        }
    } else {
        for index in (0..row.event_count).rev() {
            push_event_ref_if_in_bounds(&mut refs, row, index, bounds);
        }
    }
    refs
}

/// How many event refs [`expand_event_refs`] makes of `row`: its events
/// within `bounds`.
fn in_bounds_event_count(row: &TxSeqDigestData, bounds: IntraTxScanBounds) -> usize {
    (0..row.event_count)
        .filter(|&index| bounds.contains(event_position(row, index)))
        .count()
}

fn push_event_ref_if_in_bounds(
    refs: &mut Vec<EventRef>,
    row: TxSeqDigestData,
    index: u32,
    bounds: IntraTxScanBounds,
) {
    let position = event_position(&row, index);
    if !bounds.contains(position) {
        return;
    }
    refs.push(EventRef {
        position,
        tx_seq_digest: Some(row),
    });
}

fn event_position(row: &TxSeqDigestData, index: u32) -> IntraTxCoordinate {
    IntraTxCoordinate {
        tx_seq: row.tx_sequence_number,
        index,
    }
}

fn validate_event_read_mask(read_mask: Option<FieldMask>) -> Result<FieldMaskTree, RpcError> {
    let read_mask = read_mask.unwrap_or_else(|| FieldMask::from_str(EVENT_READ_MASK_DEFAULT));
    read_mask.validate::<ProtoEvent>().map_err(|path| {
        FieldViolation::new("read_mask")
            .with_description(format!("invalid read_mask path: {path}"))
            .with_reason(ErrorReason::FieldInvalid)
    })?;
    Ok(FieldMaskTree::from(read_mask))
}

/// Resolve the explicit event-coordinate scan window from the logical checkpoint
/// bounds, narrowed to the request's `positions`, along with where the scan
/// ends (see [`ResolvedScan::range_end`]). Filtered scans are additionally
/// bounded at runtime by the per-request bitmap bucket budget; that limit
/// surfaces as SCAN_LIMIT, not as an up-front cp-range clamp.
async fn resolve_event_range(
    client: &BigTableClient,
    cp_range: ResolvedCheckpointRange,
    positions: &CheckpointPositions,
    options: &QueryOptions,
) -> Result<(ResolvedScan<IntraTxCoordinate>, RangeEnd), RpcError> {
    let boundary = client
        .checkpoint_tx_boundaries(positions.boundary_checkpoints(&cp_range.range))
        .await?;
    let window = positions.event_window(&cp_range.range, boundary)?;
    let resolved = ResolvedScan::<IntraTxCoordinate>::resolve(cp_range, window.clone(), options)?;
    let range_end = resolved.range_end(&window, options, |position, point| Position::Events {
        tx_seq: position.tx_seq,
        event_index: position.index,
        public_position: point,
    });
    Ok((resolved, range_end))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sui_kvstore::testing::MockBigtableServer;
    use sui_kvstore::testing::insert_checkpoint_rows;
    use sui_types::digests::TransactionDigest;

    use super::*;
    use crate::AlphaFeatures;
    use crate::StageConfig;
    use crate::bigtable_client::stage;
    use crate::config::StagesConfig;
    use crate::served_height::ServedHeight;
    use crate::v2::test_utils::query_context_with_mock_and_registry as metric_context;
    use crate::v2::test_utils::{
        ascending_options, assert_list_metric_absent, list_counter, list_histogram,
        query_context_with_registry, start_kv_rpc_with_request_concurrency,
        unparseable_event_filter,
    };
    use move_core_types::ident_str;
    use sui_rpc::proto::sui::rpc::v2 as proto;
    use sui_rpc_api::ledger_history::cursor::CursorToken;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;
    use sui_types::{base_types::ObjectID, event::Event, gas_coin::GAS};

    /// A filter that does not compile is `InvalidArgument` even when the request leaves nothing
    /// to scan: a window starting past the tip, or an `after` cursor past it.
    #[tokio::test]
    async fn unparseable_filter_is_invalid_with_nothing_to_scan() {
        // The ledger holds checkpoint 0, so the request's range resolves and only its filter
        // can make it fail.
        let (ctx, _registry, mock, server) = metric_context("list_events", 1).await;
        let checkpoint = TestCheckpointBuilder::new(0)
            .start_transaction(1)
            .finish_transaction()
            .build_checkpoint();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let after_past_tip = CursorToken::boundary(Position::Events {
            tx_seq: 1_000_000,
            event_index: 0,
            public_position: LedgerPoint::checkpoint_start(1_000),
        })
        .encode();
        for (start_checkpoint, after) in [(Some(1_000), None), (None, Some(after_past_tip))] {
            let mut options = ascending_options();
            options.after = after;
            let mut request = ListEventsRequest::default();
            request.read_mask = Some(FieldMask::from_paths(["event_type"]));
            request.start_checkpoint = start_checkpoint;
            request.options = Some(options);
            request.filter = Some(unparseable_event_filter());
            let status = match list_events(ctx.clone(), request).await {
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

    fn resolution(request: &mut ListEventsRequest, path: &str) -> &'static str {
        request.read_mask = Some(FieldMask::from_paths([path]));
        let mask = validate_event_read_mask(request.read_mask.take()).unwrap();
        event_resolution(mask.contains(ProtoEvent::JSON_FIELD.name))
    }

    async fn assert_event_metrics(count: usize) {
        let event = Event::new(
            &ObjectID::ZERO,
            ident_str!("metrics"),
            TestCheckpointBuilder::derive_address(1),
            GAS::type_(),
            vec![],
        );
        let checkpoint = TestCheckpointBuilder::new(0)
            .start_transaction(1)
            .with_events(vec![event.clone(); count])
            .finish_transaction()
            .build_checkpoint();
        let (ctx, registry, mock, server) = metric_context("list_events", 1).await;
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let mut request = ListEventsRequest::default();
        request.read_mask = Some(FieldMask::from_paths(["event_type"]));
        request.options = Some(ascending_options());
        request.options.as_mut().unwrap().limit = (count == 2).then_some(2);
        let mask = validate_event_read_mask(request.read_mask.clone()).unwrap();
        let expected = ProtoEvent::merge_from(&event, &mask);
        let mut responses = list_events(ctx, request).await.unwrap();
        if count == 1 {
            let responses = responses.try_collect::<Vec<_>>().await.unwrap();
            let families = registry.gather();
            for (name, sample_count) in [
                ("kv_rpc_response_render_latency_ms", 1),
                ("kv_rpc_response_page_bytes", 1),
                ("kv_rpc_stream_first_frame_latency_ms", 1),
                ("kv_rpc_stream_frame_yield_wait_ms", responses.len() as u64),
            ] {
                let histogram = list_histogram(&families, name, "list_events", "no_json");
                assert_eq!(histogram.get_sample_count(), sample_count);
            }
            let page_bytes = list_histogram(
                &families,
                "kv_rpc_response_page_bytes",
                "list_events",
                "no_json",
            );
            assert_eq!(
                page_bytes.get_sample_sum(),
                responses
                    .iter()
                    .filter(|response| response.event.is_some())
                    .map(|response| response.encoded_len() as f64)
                    .sum::<f64>()
            );
            let watermark_frames = list_counter(
                &families,
                "kv_rpc_stream_watermark_frames_total",
                "list_events",
            );
            assert_eq!(watermark_frames.value(), (responses.len() - 1) as f64);
            let final_poll = list_histogram(
                &families,
                "kv_rpc_final_stream_poll_wait_ms",
                "list_events",
                "no_json",
            );
            assert_eq!(final_poll.get_sample_count(), responses.len() as u64);
        } else {
            let first = responses.try_next().await.unwrap().unwrap();
            assert_eq!(first.event, Some(expected.clone()));
            let second = responses.try_next().await.unwrap().unwrap();
            assert_eq!(second.event, Some(expected));
            tokio::task::yield_now().await;
            drop(responses);
            let families = registry.gather();
            for (name, sample_count) in [
                ("kv_rpc_response_render_latency_ms", 2),
                ("kv_rpc_response_page_bytes", 2),
                ("kv_rpc_stream_first_frame_latency_ms", 1),
                ("kv_rpc_stream_frame_yield_wait_ms", 1),
            ] {
                let histogram = list_histogram(&families, name, "list_events", "no_json");
                assert_eq!(histogram.get_sample_count(), sample_count);
            }
            assert_list_metric_absent(&families, "kv_rpc_stream_watermark_frames_total");
            let final_poll = list_histogram(
                &families,
                "kv_rpc_final_stream_poll_wait_ms",
                "list_events",
                "no_json",
            );
            assert_eq!(final_poll.get_sample_count(), 2);
        }
        server.abort();
    }

    #[test]
    fn resolution_uses_validated_read_mask_predicate() {
        let mut request = ListEventsRequest::default();
        for (path, expected) in [("event_type", "no_json"), ("json", "json")] {
            assert_eq!(resolution(&mut request, path), expected);
        }
    }

    #[test]
    fn resolution_is_independent_of_filter_and_non_json_fields() {
        let mut event_type_filter = proto::EventTypeFilter::default();
        event_type_filter.event_type = Some("0x2::observability::ArbitraryEvent".to_owned());
        let mut literal = proto::EventLiteral::default();
        literal.predicate = Some(proto::event_literal::Predicate::EventType(
            event_type_filter,
        ));
        let mut request = ListEventsRequest::default();
        let filter = request.filter.insert(proto::EventFilter::default());
        filter.terms.push(proto::EventTerm::default());
        filter.terms[0].literals.push(literal);
        for (path, expected) in [
            ("event_type", "no_json"),
            ("checkpoint", "no_json"),
            ("transaction_digest", "no_json"),
            ("json", "json"),
        ] {
            assert_eq!(resolution(&mut request, path), expected);
        }
    }

    #[tokio::test]
    async fn list_events_metric_coverage_excludes_discarded_render_ahead_items() {
        assert_event_metrics(1).await;
        assert_event_metrics(2).await;
    }

    /// A checkpoint of three transactions with three events each.
    fn three_transactions_of_three_events() -> sui_types::full_checkpoint_content::Checkpoint {
        let event = Event::new(
            &ObjectID::ZERO,
            ident_str!("chunks"),
            TestCheckpointBuilder::derive_address(1),
            GAS::type_(),
            vec![],
        );
        let mut builder = TestCheckpointBuilder::new(0);
        for sender in 1..=3 {
            builder = builder
                .start_transaction(sender)
                .with_events(vec![event.clone(); 3])
                .finish_transaction();
        }
        builder.build_checkpoint()
    }

    #[tokio::test]
    async fn reads_each_transaction_once_when_its_events_span_bursts() {
        // The test stages take bursts of at most 2 events (1 slot,
        // `max-seeks-per-read` 2), so bursts end inside these 3-event
        // transactions; each transaction's row is still read once.
        let checkpoint = three_transactions_of_three_events();
        let (ctx, _registry, mock, server) = metric_context("list_events", 1).await;
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let mut request = ListEventsRequest::default();
        request.read_mask = Some(FieldMask::from_paths(["event_type"]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = list_events(ctx, request)
            .await
            .expect("construct event stream")
            .try_collect()
            .await
            .expect("collect event stream");
        server.abort();

        assert_eq!(
            responses.iter().filter(|r| r.event.is_some()).count(),
            9,
            "every event is returned"
        );
        let mut reads_per_transaction = HashMap::new();
        for call in mock.read_rows_calls().await {
            if call.table == sui_kvstore::tables::transactions::NAME {
                for key in call.row_keys {
                    *reads_per_transaction.entry(key).or_insert(0usize) += 1;
                }
            }
        }
        assert_eq!(reads_per_transaction.len(), 3, "{reads_per_transaction:?}");
        assert!(
            reads_per_transaction.values().all(|&reads| reads == 1),
            "a transaction's row was read more than once: {reads_per_transaction:?}"
        );
    }

    #[tokio::test]
    async fn reads_count_transactions_not_events() {
        // Nine events of three transactions, all ready at once. With
        // `max-seeks-per-read` 2 and 4 slots, the first burst (8 events) needs
        // the 3 transactions, read as 1 + 2; the ninth event's transaction is
        // already claimed, so its burst reads nothing.
        let checkpoint = three_transactions_of_three_events();
        let (ctx, _registry, mock, server) = metric_context("list_events", 1).await;
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let events: Vec<EventRef> = checkpoint
            .transactions
            .iter()
            .enumerate()
            .flat_map(|(tx_seq, transaction)| {
                let row = TxSeqDigestData {
                    tx_sequence_number: tx_seq as u64,
                    digest: transaction.transaction.digest(),
                    event_count: 3,
                    tx_offset: 0,
                    checkpoint_number: 0,
                };
                (0..3).map(move |index| EventRef {
                    position: IntraTxCoordinate {
                        tx_seq: row.tx_sequence_number,
                        index,
                    },
                    tx_seq_digest: Some(row),
                })
            })
            .collect();
        let stage = ResolvedStageConfig {
            max_seeks_per_read: 2,
            concurrency: 4,
            min_seeks_per_split_read: None,
            max_keys_per_read: None,
        };

        let upstream = futures::stream::iter(events.clone())
            .map(|event| Ok(Watermarked::Item(event)))
            .boxed();
        let emitted: Vec<(EventRef, TransactionDigest)> =
            event_transactions(upstream, ctx.client().clone(), stage)
                .map_ok(|frame| match frame {
                    Watermarked::Item((event, transaction)) => (event, transaction.digest),
                    Watermarked::Watermark(_) => panic!("no watermark was sent"),
                })
                .try_collect()
                .await
                .expect("read event transactions");
        server.abort();

        let expected: Vec<(EventRef, TransactionDigest)> = events
            .iter()
            .map(|event| (*event, event.tx_seq_digest.unwrap().digest))
            .collect();
        assert_eq!(
            emitted, expected,
            "each event, in order, with its own transaction"
        );
        let mut read_sizes: Vec<usize> = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.table == sui_kvstore::tables::transactions::NAME)
            .map(|call| call.row_keys.len())
            .collect();
        read_sizes.sort();
        assert_eq!(read_sizes, [1, 2]);
    }

    /// With one BigTable permit per request, an unfiltered listing whose dense `tx_seq_digest`
    /// scan feeds more transaction reads than the `transactions` stage runs at once still
    /// completes, in order, and stops at its item limit: the scan's permit is released when the
    /// scan stops at the row that fills the page, not when the stage that waits on later reads
    /// gets around to taking the scan's last rows.
    #[tokio::test]
    async fn unfiltered_listing_completes_with_one_permit() {
        const OPERATION: &str = "list_events";
        const EVENTS_PER_TRANSACTION: u8 = 2;
        // Ends inside the third of four transactions, past the events the `transactions`
        // stage takes before it waits for its first read to be consumed. The last event is
        // its transaction's second, so the read its first event started has ended before the
        // last event is handed over and every transaction read counts as completed.
        const LIMIT_ITEMS: u32 = 6;
        let mock = MockBigtableServer::new();
        let (addr, mock_server) = mock.start().await.expect("start mock BigTable");
        let event = |sender: u8, index: u8| {
            Event::new(
                &ObjectID::ZERO,
                ident_str!("one_permit"),
                TestCheckpointBuilder::derive_address(sender),
                GAS::type_(),
                vec![sender, index],
            )
        };
        let mut builder = TestCheckpointBuilder::new(0);
        for sender in 1..=4 {
            builder = builder
                .start_transaction(sender)
                .with_events(
                    (0..EVENTS_PER_TRANSACTION)
                        .map(|index| event(sender, index))
                        .collect(),
                )
                .finish_transaction();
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
        let mut request = ListEventsRequest::default();
        request.start_checkpoint = Some(0);
        request.end_checkpoint = Some(1);
        request.read_mask = Some(FieldMask::from_paths([
            "contents",
            "transaction_digest",
            "event_index",
        ]));
        let mut options = ascending_options();
        options.limit = Some(LIMIT_ITEMS);
        request.options = Some(options);

        let responses: Vec<_> = tokio::time::timeout(Duration::from_secs(5), async {
            list_events(ctx, request)
                .await
                .expect("construct ListEvents stream")
                .try_collect()
                .await
                .expect("collect ListEvents stream")
        })
        .await
        .expect("ListEvents hung with one permit");

        let listed: Vec<(String, u32, Vec<u8>)> = responses
            .iter()
            .filter_map(|response| response.event.as_ref())
            .map(|event| {
                (
                    event.transaction_digest.clone().expect("digest requested"),
                    event.event_index.expect("event index requested"),
                    event
                        .contents
                        .as_ref()
                        .and_then(|contents| contents.value.clone())
                        .expect("contents requested")
                        .to_vec(),
                )
            })
            .collect();
        let expected: Vec<(String, u32, Vec<u8>)> = checkpoint
            .transactions
            .iter()
            .enumerate()
            .flat_map(|(position, transaction)| {
                let sender = position as u8 + 1;
                let digest = transaction.transaction.digest().to_string();
                (0..EVENTS_PER_TRANSACTION)
                    .map(move |index| (digest.clone(), index as u32, vec![sender, index]))
            })
            .take(LIMIT_ITEMS as usize)
            .collect();
        assert_eq!(listed, expected, "every event up to the limit, in order");
        assert_eq!(
            responses
                .last()
                .and_then(|response| response.end.as_ref())
                .and_then(|end| end.reason),
            Some(QueryEndReason::ItemLimit as i32),
        );
        let reads = |stage_label, outcome| {
            kv_rpc
                .metrics
                .bigtable_limiter
                .reads_finished
                .with_label_values(&[OPERATION, stage_label, outcome])
                .get()
        };
        // The scan stops at the third of its four rows, which fills the page, so it is dropped
        // before its response ends. The limit's events span three transactions, each read once.
        assert_eq!(
            (
                reads(stage::TX_SEQ_DIGEST, "completed"),
                reads(stage::TX_SEQ_DIGEST, "cancelled"),
                reads(stage::TRANSACTIONS, "completed"),
            ),
            (0, 1, 3),
        );
        mock_server.abort();
    }

    /// Events emitted by each transaction of [`sparse_event_checkpoint`]: most emit none, and
    /// transaction 3's three events alone fill a page of [`SPARSE_PAGE_ITEMS`].
    const SPARSE_EVENT_COUNTS: [u8; 14] = [1, 0, 0, 3, 0, 0, 0, 1, 0, 2, 0, 0, 1, 0];
    const SPARSE_PAGE_ITEMS: u32 = 3;

    /// A checkpoint whose `i`-th transaction emits `SPARSE_EVENT_COUNTS[i]` events, the event
    /// at `index` with contents `[i, index]`.
    fn sparse_event_checkpoint() -> sui_types::full_checkpoint_content::Checkpoint {
        let mut builder = TestCheckpointBuilder::new(0);
        for (tx, &event_count) in SPARSE_EVENT_COUNTS.iter().enumerate() {
            let tx = tx as u8;
            builder = builder.start_transaction(tx);
            if event_count > 0 {
                builder = builder.with_events(
                    (0..event_count)
                        .map(|index| {
                            Event::new(
                                &ObjectID::ZERO,
                                ident_str!("sparse"),
                                TestCheckpointBuilder::derive_address(tx),
                                GAS::type_(),
                                vec![tx, index],
                            )
                        })
                        .collect(),
                );
            }
            builder = builder.finish_transaction();
        }
        builder.build_checkpoint()
    }

    /// Every frame of an unfiltered listing of at most `limit` events in `ordering`, resumed
    /// after `cursor` if set.
    async fn list_unfiltered(
        ctx: &QueryContext,
        ordering: proto::Ordering,
        limit: u32,
        cursor: Option<prost::bytes::Bytes>,
    ) -> Vec<ListEventsResponse> {
        let mut options = proto::QueryOptions::default();
        options.limit = Some(limit);
        options.ordering = Some(ordering as i32);
        if ordering == proto::Ordering::Ascending {
            options.after = cursor;
        } else {
            options.before = cursor;
        }
        let mut request = ListEventsRequest::default();
        request.read_mask = Some(FieldMask::from_paths([
            "contents",
            "transaction_digest",
            "event_index",
        ]));
        request.options = Some(options);
        list_events(ctx.clone(), request)
            .await
            .expect("construct ListEvents stream")
            .try_collect()
            .await
            .expect("collect ListEvents stream")
    }

    /// The `[tx, index]` contents of [`sparse_event_checkpoint`]'s event in `frame`.
    fn sparse_event_key(frame: &ListEventsResponse) -> Option<(u8, u8)> {
        let event = frame.event.as_ref()?;
        let contents = event
            .contents
            .as_ref()
            .and_then(|contents| contents.value.as_ref())
            .expect("contents requested");
        Some((contents[0], contents[1]))
    }

    /// Pages of an unfiltered listing, each resumed from the previous page's cursor, are the
    /// frames of an unlimited listing from the same cursor up to the page's limit, and together
    /// list every event once, in order. The pages need more transactions than they hold events,
    /// and some resume inside transaction 3, whose events fill a page though only some of them
    /// are left to list.
    #[tokio::test]
    async fn unfiltered_pages_join_into_the_whole_listing() {
        let (ctx, _registry, mock, server) = metric_context("list_events", 1).await;
        insert_checkpoint_rows(&mock, &sparse_event_checkpoint()).await;
        let cases = [
            (
                proto::Ordering::Ascending,
                vec![
                    vec![(0, 0), (3, 0), (3, 1)],
                    vec![(3, 2), (7, 0), (9, 0)],
                    vec![(9, 1), (12, 0)],
                ],
            ),
            (
                proto::Ordering::Descending,
                vec![
                    vec![(12, 0), (9, 1), (9, 0)],
                    vec![(7, 0), (3, 2), (3, 1)],
                    vec![(3, 0), (0, 0)],
                ],
            ),
        ];
        for (ordering, expected_pages) in cases {
            let whole = list_unfiltered(&ctx, ordering, 100, None).await;
            let mut pages = Vec::new();
            let mut listed = Vec::new();
            let mut cursor = None;
            loop {
                let page = list_unfiltered(&ctx, ordering, SPARSE_PAGE_ITEMS, cursor.clone()).await;
                // The same listing without the page's limit, cut after the page's last item.
                let mut expected = list_unfiltered(&ctx, ordering, 100, cursor).await;
                let last_item = expected
                    .iter()
                    .enumerate()
                    .filter(|(_, frame)| frame.event.is_some())
                    .nth(SPARSE_PAGE_ITEMS as usize - 1)
                    .map(|(position, _)| position);
                if let Some(last_item) = last_item {
                    expected.truncate(last_item + 1);
                    let mut end = QueryEnd::default();
                    end.reason = Some(QueryEndReason::ItemLimit as i32);
                    expected[last_item].end = Some(end);
                }
                assert_eq!(page, expected, "{ordering:?} page {}", pages.len());

                pages.push(page.iter().filter_map(sparse_event_key).collect::<Vec<_>>());
                listed.extend(page.iter().filter_map(|frame| frame.event.clone()));
                if last_item.is_none() {
                    break;
                }
                cursor = page
                    .last()
                    .and_then(|frame| frame.watermark.as_ref())
                    .and_then(|watermark| watermark.cursor.clone());
                assert!(cursor.is_some(), "{ordering:?}: a full page has a cursor");
            }
            assert_eq!(pages, expected_pages, "{ordering:?}");
            let whole_events: Vec<_> = whole
                .iter()
                .filter_map(|frame| frame.event.clone())
                .collect();
            assert_eq!(listed, whole_events, "{ordering:?}");
        }
        server.abort();
    }

    /// `kv_rpc_bigtable_reads_finished_total` for `tx_seq_digest` reads that ended with
    /// `outcome`.
    fn tx_seq_digest_reads_finished(registry: &prometheus::Registry, outcome: &str) -> u64 {
        registry
            .gather()
            .iter()
            .filter(|family| family.name() == "kv_rpc_bigtable_reads_finished_total")
            .flat_map(|family| family.get_metric())
            .filter(|metric| {
                let has = |name: &str, value: &str| {
                    metric
                        .get_label()
                        .iter()
                        .any(|label| label.name() == name && label.value() == value)
                };
                has("stage", stage::TX_SEQ_DIGEST) && has("outcome", outcome)
            })
            .map(|metric| metric.get_counter().value() as u64)
            .sum()
    }

    /// The unfiltered scan reads up to the row that brings the events it has read within its
    /// bounds to the page's item limit, and no further: its stream ends after that row, every
    /// in-bounds event of which it forwards, and the scan is dropped before its response ends.
    /// Transaction 3's events alone would fill the page, but only those within the bounds
    /// count, and zero-event rows count nothing. The scan still asks for its whole range.
    #[tokio::test]
    async fn unfiltered_scan_stops_at_the_row_that_fills_the_page() {
        let (ctx, registry, mock, server) = metric_context("list_events", 1).await;
        insert_checkpoint_rows(&mock, &sparse_event_checkpoint()).await;
        let event = |tx_seq, index| IntraTxCoordinate { tx_seq, index };
        let cases = [
            (
                proto::Ordering::Ascending,
                IntraTxScanBounds {
                    lo: Bound::Included(event(3, 1)),
                    hi: Bound::Excluded(IntraTxCoordinate::start_of_tx(14)),
                },
                3..14,
                vec![(3, 1), (3, 2), (7, 0)],
            ),
            (
                proto::Ordering::Descending,
                IntraTxScanBounds {
                    lo: Bound::Included(IntraTxCoordinate::start_of_tx(0)),
                    hi: Bound::Excluded(event(9, 1)),
                },
                0..10,
                vec![(9, 0), (7, 0), (3, 2), (3, 1), (3, 0)],
            ),
        ];
        for (ordering, bounds, scan_range, expected) in cases {
            let mut request = proto::QueryOptions::default();
            request.limit = Some(SPARSE_PAGE_ITEMS);
            request.ordering = Some(ordering as i32);
            let options = QueryOptions::events_from_proto(Some(&request), 10, 100).unwrap();
            let finished_before = (
                tx_seq_digest_reads_finished(&registry, "completed"),
                tx_seq_digest_reads_finished(&registry, "cancelled"),
            );
            mock.clear_read_rows_calls().await;

            let refs = tokio::time::timeout(
                Duration::from_secs(5),
                unfiltered_event_refs(ctx.client().clone(), bounds, options, 100)
                    .map_ok(|frame| match frame {
                        Watermarked::Item(event_ref) => {
                            (event_ref.position.tx_seq, event_ref.position.index)
                        }
                        Watermarked::Watermark(_) => panic!("the scan sends no watermark"),
                    })
                    .try_collect::<Vec<_>>(),
            )
            .await
            .expect("the scan ends");
            let Ok(refs) = refs else {
                panic!("{ordering:?}: the scan stopped with an error");
            };
            assert_eq!(refs, expected, "{ordering:?}");

            let scans: Vec<_> = mock
                .read_rows_calls()
                .await
                .into_iter()
                .filter(|call| call.table == tx_seq_digest::NAME)
                .collect();
            assert_eq!(scans.len(), 1, "{ordering:?}: {scans:?}");
            assert_eq!(
                scans[0].rows_limit,
                (scan_range.end - scan_range.start) as i64,
                "{ordering:?}"
            );
            assert_eq!(
                (
                    tx_seq_digest_reads_finished(&registry, "completed"),
                    tx_seq_digest_reads_finished(&registry, "cancelled"),
                ),
                (finished_before.0, finished_before.1 + 1),
                "{ordering:?}: the scan is dropped before its response ends"
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn empty_ledger_metric_coverage_records_event_terminal_frame_metrics() {
        let (ctx, registry, server) = query_context_with_registry("list_events", 0).await;
        let mut request = ListEventsRequest::default();
        request.read_mask = Some(FieldMask::from_paths(["event_type"]));
        request.options = Some(ascending_options());

        let responses: Vec<_> = list_events(ctx, request)
            .await
            .expect("construct event stream")
            .try_collect()
            .await
            .expect("collect event stream");
        server.abort();

        assert_eq!(responses.len(), 1, "empty ledger has one terminal frame");
        let response = &responses[0];
        assert!(response.event.is_none(), "terminal frame has no payload");
        assert_eq!(
            response.end.as_ref().and_then(|end| end.reason),
            Some(QueryEndReason::LedgerTip as i32),
        );
        let watermark = response
            .watermark
            .as_ref()
            .expect("ledger exhaustion proves a terminal boundary");
        let expected_cursor = CursorToken::boundary(Position::Events {
            tx_seq: 0,
            event_index: 0,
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
            let histogram = list_histogram(&families, name, "list_events", "no_json");
            assert_eq!(histogram.get_sample_count(), 1);
        }
        let watermark_frames = list_counter(
            &families,
            "kv_rpc_stream_watermark_frames_total",
            "list_events",
        );
        assert_eq!(watermark_frames.value(), 1.0);
    }
    use std::ops::Bound;
    use sui_rpc_api::ledger_history::query_options::Ordering;

    fn options(ordering: Ordering) -> QueryOptions {
        let mut request = sui_rpc::proto::sui::rpc::v2::QueryOptions::default();
        request.ordering = Some(match ordering {
            Ordering::Ascending => 0,
            Ordering::Descending => 1,
        });

        QueryOptions::events_from_proto(Some(&request), 100, 100).unwrap()
    }

    fn tx_row(tx_sequence_number: u64, event_count: u32) -> TxSeqDigestData {
        TxSeqDigestData {
            tx_sequence_number,
            digest: TransactionDigest::new([tx_sequence_number as u8; 32]),
            event_count,
            tx_offset: 0,
            checkpoint_number: 7,
        }
    }
    fn event_refs(refs: &[EventRef]) -> Vec<(u64, u32)> {
        refs.iter()
            .map(|r| {
                let row = r.tx_seq_digest.expect("unfiltered refs carry digest row");
                assert_eq!(row.tx_sequence_number, r.position.tx_seq);
                assert!(row.event_count > r.position.index);
                (r.position.tx_seq, r.position.index)
            })
            .collect()
    }

    #[test]
    fn expand_event_refs_skips_zero_event_transactions() {
        let row = tx_row(10, 0);
        let refs = expand_event_refs(
            row,
            IntraTxScanBounds::from_range(
                IntraTxCoordinate::start_of_tx(10)..IntraTxCoordinate::start_of_tx(11),
            ),
            &options(Ordering::Ascending),
        );
        assert!(refs.is_empty());
    }

    #[test]
    fn expand_event_refs_applies_ascending_bounds() {
        let row = tx_row(10, 4);
        let refs = expand_event_refs(
            row,
            IntraTxScanBounds {
                lo: Bound::Included(IntraTxCoordinate {
                    tx_seq: 10,
                    index: 1,
                }),
                hi: Bound::Excluded(IntraTxCoordinate {
                    tx_seq: 10,
                    index: 3,
                }),
            },
            &options(Ordering::Ascending),
        );
        assert_eq!(event_refs(&refs), vec![(10, 1), (10, 2)]);
        assert_eq!(
            refs.iter().map(|r| r.position).collect::<Vec<_>>(),
            vec![
                IntraTxCoordinate {
                    tx_seq: 10,
                    index: 1
                },
                IntraTxCoordinate {
                    tx_seq: 10,
                    index: 2
                },
            ]
        );
    }

    #[test]
    fn expand_event_refs_applies_descending_bounds() {
        let row = tx_row(10, 4);
        let refs = expand_event_refs(
            row,
            IntraTxScanBounds {
                lo: Bound::Included(IntraTxCoordinate {
                    tx_seq: 10,
                    index: 1,
                }),
                hi: Bound::Excluded(IntraTxCoordinate {
                    tx_seq: 10,
                    index: 4,
                }),
            },
            &options(Ordering::Descending),
        );
        assert_eq!(event_refs(&refs), vec![(10, 3), (10, 2), (10, 1)]);
    }

    #[test]
    fn clamp_tx_scan_range_limits_ascending_frontier() {
        let options = options(Ordering::Ascending);
        assert_eq!(clamp_tx_scan_range(10..20, 4, &options), (10..14, true, 14));
        assert_eq!(
            clamp_tx_scan_range(10..14, 4, &options),
            (10..14, false, 14)
        );
    }

    #[test]
    fn clamp_tx_scan_range_limits_descending_frontier() {
        let options = options(Ordering::Descending);
        assert_eq!(clamp_tx_scan_range(10..20, 4, &options), (16..20, true, 16));
        assert_eq!(
            clamp_tx_scan_range(16..20, 4, &options),
            (16..20, false, 16)
        );
    }
}
