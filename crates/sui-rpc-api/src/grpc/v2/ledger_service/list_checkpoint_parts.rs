// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `sui.rpc.v2beta.LedgerService.ListCheckpointParts`: `ListCheckpoints`, with each checkpoint
//! sent as a stream of parts.
//!
//! The listing scans checkpoints as `ListCheckpoints` does, and shares its cursors, range, filter
//! and pruning rules. Each blocking chunk worker scans for the next checkpoints and renders parts
//! until it holds a checkpoint part target size's worth, then returns; the stream schedules the
//! next worker before sending the finished chunk. A chunk therefore holds a bounded number of
//! bytes however large its checkpoints are, and a slow client holds no worker. A checkpoint split
//! across chunks keeps its contents and read position in the scan state between them.
//!
//! A `resume_token` takes the place of the start cursor in the listing's direction. One that
//! resumes partway through a checkpoint first finishes that checkpoint, then continues the scan
//! past it.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures::stream::BoxStream;
use prost::Message as _;
use sui_inverted_index::BitmapQuery;
use sui_inverted_index::ScanDirection;
use sui_rpc::proto::sui::rpc::v2::QueryEnd;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsResponse;
use tokio_util::sync::CancellationToken;

use crate::RpcError;
use crate::RpcService;
use crate::error::CheckpointNotFoundError;
use crate::grpc::v2beta::checkpoint_parts::PartsReadMask;
use crate::grpc::v2beta::checkpoint_parts::StoredCheckpointParts;
use crate::grpc::v2beta::checkpoint_parts::check_part_cursor_mask;
use crate::grpc::v2beta::checkpoint_parts::decode_resume_token;
use crate::grpc::v2beta::checkpoint_parts::invalid_resume_token;
use crate::grpc::v2beta::checkpoint_parts::part_resume_token;
use crate::grpc::v2beta::checkpoint_parts::part_watermark;
use crate::grpc::v2beta::checkpoint_parts::validate_parts_read_mask;
use crate::grpc::v2beta::checkpoint_parts::watermark_resume_token;
use crate::ledger_history::cursor::CursorToken;
use crate::ledger_history::cursor::PartCursor;
use crate::ledger_history::cursor::Position;
use crate::ledger_history::cursor::ResumePoint;
use crate::ledger_history::cursor::ResumeToken;
use crate::ledger_history::filter::transaction_filter_to_query;
use crate::ledger_history::query_options::Ordering;
use crate::ledger_history::query_options::QueryOptions;
use crate::ledger_history::query_options::below_serving_floor;
use crate::ledger_history::query_options::validate_checkpoint_bounds;
use crate::ledger_history::watermark::ScanTerminal;
use crate::ledger_history::watermark::boundary_cursor_cp;
use crate::metrics::ListRequestMetrics;
use crate::metrics::ListStreamMetrics;

use super::bitmap_scan::LedgerBitmapKind;
use super::bitmap_scan::TX_BITMAP_BUCKET_SIZE;
use super::bitmap_scan::drain_bitmap_hits_with_budget;
use super::chunked_scan::ChunkArgs;
use super::chunked_scan::ChunkedScan;
use super::chunked_scan::ScanChunkDone;
use super::chunked_scan::cancelled;
use super::chunked_scan::spawn_list_chunk;
use super::ledger_read::checkpoint_hi_exclusive;
use super::ledger_read::pruned_or;
use super::list_checkpoints::CheckpointScanState;
use super::list_checkpoints::resolve_checkpoint_scan;
use super::list_checkpoints::scan_checkpoint_chunk;
use super::query_end::ListStreamFrame;
use super::query_end::drive_ledger_list_stream;
use super::query_end::finish_scan_terminal;
use super::query_end::query_end;

const METHOD: &str = "list_checkpoint_parts";

pub(crate) type ListCheckpointPartsStream =
    BoxStream<'static, Result<ListCheckpointPartsResponse, RpcError>>;

pub(crate) async fn list_checkpoint_parts(
    service: RpcService,
    request: ListCheckpointPartsRequest,
) -> Result<ListCheckpointPartsStream, RpcError> {
    let started = Instant::now();
    let start_checkpoint = request.start_checkpoint;
    let end_checkpoint = request.end_checkpoint;
    let filtered = request.filter.is_some();
    validate_checkpoint_bounds(start_checkpoint, end_checkpoint)?;
    let mask = Arc::new(validate_parts_read_mask(request.read_mask)?);
    let request_metrics = ListRequestMetrics::new(
        service
            .list_metrics
            .as_ref()
            .map(|metrics| metrics.stream_metrics(METHOD, mask.resolution())),
        started,
    );
    let ledger_history = service.config.ledger_history();
    let endpoint = ledger_history.list_checkpoint_parts();
    let bitmap_bucket_scan_budget = ledger_history.bitmap_bucket_scan_budget();
    let chunk_bucket_scan_budget = ledger_history.chunk_bucket_scan_budget();
    let options = QueryOptions::checkpoints_from_proto(
        request.options.as_ref(),
        endpoint.default_limit_items,
        endpoint.max_limit_items,
    )?;
    let filter_query = request
        .filter
        .as_ref()
        .map(|filter| {
            transaction_filter_to_query(filter, ledger_history.max_bitmap_filter_literals())
        })
        .transpose()?;
    let resume = request
        .resume_token
        .map(|bytes| {
            let token = decode_resume_token(&bytes)?;
            if token.ordering != options.ordering {
                return Err(invalid_resume_token(
                    "was issued for a listing in the other ordering".to_owned(),
                ));
            }
            if options.has_start_cursor() {
                let cursor = match options.ordering {
                    Ordering::Ascending => "options.after",
                    Ordering::Descending => "options.before",
                };
                return Err(invalid_resume_token(format!(
                    "takes the place of {cursor}, so a request cannot set both"
                )));
            }
            if let ResumePoint::Partway { checkpoint, cursor } = token.point {
                let in_bounds = start_checkpoint.is_none_or(|start| checkpoint >= start)
                    && end_checkpoint.is_none_or(|end| checkpoint < end)
                    && options.cursors_admit_checkpoint(checkpoint);
                if !in_bounds {
                    return Err(invalid_resume_token(format_args!(
                        "resumes partway through checkpoint {checkpoint}, outside the request's \
                         bounds"
                    )));
                }
                // A token past the tip, which the listing hands back for a retry, must also
                // name a point this read mask can resume.
                check_part_cursor_mask(&mask, checkpoint, cursor.position)?;
            }
            Ok(RequestResume { token, bytes })
        })
        .transpose()?;
    let limit_items = options.limit_items;
    let ordering = options.ordering;
    let initial_state = PartsState::Open {
        start_checkpoint,
        end_checkpoint,
        filter_query,
        resume,
    };

    let chunk_metrics = request_metrics.chunk_metrics();
    Ok(drive_ledger_list_stream(
        METHOD,
        started,
        filtered,
        ordering,
        request_metrics,
        move || {
            ChunkedScan::new(
                initial_state,
                limit_items,
                endpoint.chunk_max,
                bitmap_bucket_scan_budget,
                move |state, args: ChunkArgs| {
                    let service = service.clone();
                    let mask = mask.clone();
                    let options = options.clone();
                    spawn_list_chunk(chunk_metrics.clone(), move |metrics| {
                        next_parts_chunk(
                            &service,
                            &mask,
                            &options,
                            state,
                            args,
                            chunk_bucket_scan_budget,
                            metrics,
                        )
                    })
                },
            )
        },
        move |terminal: PartsTerminal, covered_checkpoint_bound| {
            finish_scan_terminal(terminal.scan, covered_checkpoint_bound, |watermark| {
                let resume_token = match terminal.resume_token {
                    Some(resume_token) => resume_token,
                    None => watermark_resume_token(ordering, &watermark)?.encode(),
                };
                Ok(frame(watermark, resume_token))
            })
        },
    ))
}

impl ListStreamFrame for ListCheckpointPartsResponse {
    fn watermark_checkpoint(&self) -> Option<u64> {
        self.watermark
            .as_ref()
            .and_then(|watermark| watermark.checkpoint)
    }

    fn is_data(&self) -> bool {
        self.part.is_some()
    }

    fn set_end(&mut self, end: QueryEnd) {
        self.end = Some(end);
    }

    fn ends_page(&self) -> bool {
        self.end.is_some()
    }
}

/// A request's `resume_token`, decoded, with its bytes.
struct RequestResume {
    token: ResumeToken,
    bytes: Bytes,
}

enum PartsState {
    /// The listing's window is not resolved yet.
    Open {
        start_checkpoint: Option<u64>,
        end_checkpoint: Option<u64>,
        filter_query: Option<BitmapQuery>,
        resume: Option<RequestResume>,
    },
    Listing(Box<PartsListing>),
}

/// A listing between chunks.
struct PartsListing {
    /// The scan for the checkpoints after `pending`, `None` once it is done.
    scan: Option<CheckpointScanState>,
    /// Checkpoints found and not started yet, in scan order.
    pending: VecDeque<u64>,
    /// The checkpoint partway sent.
    current: Option<StoredCheckpointParts>,
    covered_checkpoint_bound: Option<u64>,
    /// Bytes the request can still read from the store.
    read_budget: usize,
    terminal: PartsTerminal,
}

/// Why a listing ended so far, and the resume token of its final frame when it is not the one
/// its watermark names.
struct PartsTerminal {
    scan: ScanTerminal,
    /// The request's own token, which the final frame of an ascending listing returns unchanged
    /// when the token resumes at or past this server's tip.
    resume_token: Option<Bytes>,
}

type PartsChunk = ScanChunkDone<PartsState, ListCheckpointPartsResponse, PartsTerminal>;

fn next_parts_chunk(
    service: &RpcService,
    mask: &PartsReadMask,
    options: &QueryOptions,
    state: PartsState,
    args: ChunkArgs,
    chunk_scan_budget: usize,
    metrics: Option<&ListStreamMetrics>,
) -> Result<PartsChunk, RpcError> {
    let cancel = &args.cancel;
    let mut listing = match state {
        PartsState::Open {
            start_checkpoint,
            end_checkpoint,
            filter_query,
            resume,
        } => open_listing(
            service,
            options,
            start_checkpoint,
            end_checkpoint,
            filter_query,
            resume,
            cancel,
        )?,
        PartsState::Listing(listing) => *listing,
    };
    let target_size = service.config.checkpoint_part_target_size();
    let mut items = Vec::new();
    let mut size = 0;
    let mut completed = 0;
    let mut remaining_scan_budget = args.scan_budget;
    // A chunk scans once, as a `ListCheckpoints` chunk does: a scan that stops short of the
    // chunk's item limit has run out of window or of scan budget.
    let mut scanned = false;
    let mut read_budget_spent = false;
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if let Some(checkpoint) = listing.current.as_mut() {
            let sequence_number = checkpoint.sequence_number();
            let render_started = metrics.map(|_| Instant::now());
            let rendered = checkpoint.render_next(service, mask, listing.read_budget)?;
            if let (Some(metrics), Some(render_started)) = (metrics, render_started) {
                metrics.observe_render(render_started.elapsed());
            }
            let is_last = rendered.is_last();
            listing.read_budget = listing
                .read_budget
                .saturating_sub(rendered.store_bytes_read);
            read_budget_spent = listing.read_budget == 0;
            let (watermark, covered) = part_watermark(
                options,
                sequence_number,
                is_last,
                listing.covered_checkpoint_bound,
            );
            listing.covered_checkpoint_bound = covered;
            let resume_token = part_resume_token(options.ordering, sequence_number, rendered.next);
            size += rendered.part.encoded_len();
            let mut response = frame(watermark, resume_token.encode());
            response.part = Some(rendered.part);
            if read_budget_spent {
                // The listing ends with this part, possibly partway through its checkpoint, as
                // it ends at its item limit; the client resumes with the part's token.
                response.end = Some(query_end(QueryEndReason::ItemLimit));
            }
            items.push(response);
            if is_last {
                listing.current = None;
                completed += 1;
            }
            if read_budget_spent || size >= target_size {
                break;
            }
            continue;
        }
        // Start no checkpoint past the request's item limit or the chunk's.
        if completed >= args.remaining_request_item_limit || completed >= args.chunk_item_limit {
            break;
        }
        if let Some(sequence_number) = listing.pending.pop_front() {
            listing.current = Some(open_stored_checkpoint(
                service,
                sequence_number,
                PartCursor::START,
            )?);
            continue;
        }
        if scanned {
            break;
        }
        let Some(scan) = listing.scan.take() else {
            break;
        };
        scanned = true;
        let chunk = scan_checkpoint_chunk(
            service,
            scan,
            options,
            remaining_scan_budget,
            chunk_scan_budget,
            args.chunk_item_limit - completed,
            args.remaining_request_item_limit - completed,
            cancel,
        )?;
        remaining_scan_budget = chunk.remaining_scan_budget;
        listing.scan = chunk.next_state;
        listing.terminal.scan = chunk.terminal;
        listing.pending.extend(chunk.seqs);
        if let Some(watermark) = chunk.scan_watermark {
            // A scan that found nothing reports its progress, and the chunk ends with it.
            if let Some(checkpoint) = watermark.checkpoint {
                listing.covered_checkpoint_bound = Some(checkpoint);
            }
            let resume_token = watermark_resume_token(options.ordering, &watermark)?;
            items.push(frame(watermark, resume_token.encode()));
            break;
        }
    }
    let terminal = PartsTerminal {
        scan: listing.terminal.scan.clone(),
        resume_token: listing.terminal.resume_token.clone(),
    };
    let more = !read_budget_spent
        && (listing.current.is_some() || !listing.pending.is_empty() || listing.scan.is_some());
    Ok(PartsChunk {
        items,
        produced: completed,
        next_state: more.then(|| PartsState::Listing(Box::new(listing))),
        terminal,
        remaining_scan_budget,
    })
}

/// Resolves the listing's window. A `resume_token` takes the place of the start cursor in the
/// listing's direction, and the window starts at its checkpoint; one that resumes partway
/// through that checkpoint opens it, and the scan continues past it.
///
/// The request handler has already checked the token's bounds and read mask.
fn open_listing(
    service: &RpcService,
    options: &QueryOptions,
    start_checkpoint: Option<u64>,
    end_checkpoint: Option<u64>,
    filter_query: Option<BitmapQuery>,
    resume: Option<RequestResume>,
    cancel: &CancellationToken,
) -> Result<PartsListing, RpcError> {
    let mut scan_options = options.clone();
    let mut partway = None;
    let mut past_tip_token = None;
    // One read of the tip, so the token's past-tip check and the window agree on it.
    let checkpoint_hi_exclusive = checkpoint_hi_exclusive(service)?;
    if let Some(RequestResume { token, bytes }) = resume {
        let past_tip = token
            .point
            .checkpoint()
            .is_some_and(|checkpoint| checkpoint >= checkpoint_hi_exclusive);
        if past_tip {
            past_tip_token = Some(bytes);
        }
        // A descending `before` Boundary excludes its checkpoint, so it names the one above.
        // When the window reaches the tip, `resolve_checkpoint_scan` refuses one past the tip as
        // `ListCheckpoints` refuses a `before` cursor there, after the window's own range and
        // serving-floor checks.
        let cursor_checkpoint = match token.point {
            ResumePoint::Exhausted => 0,
            ResumePoint::Start { checkpoint } | ResumePoint::Partway { checkpoint, .. } => {
                boundary_cursor_cp(checkpoint, options.scan_direction())
            }
        };
        scan_options =
            scan_options.with_start_cursor(CursorToken::boundary(Position::Checkpoints {
                checkpoint: cursor_checkpoint,
            }));
        if let ResumePoint::Partway { checkpoint, cursor } = token.point
            && !past_tip
        {
            partway = Some((checkpoint, cursor));
        }
    }
    // The window applies the request's bounds and the serving floor to a resumed checkpoint as
    // to any other.
    let (mut scan, terminal) = resolve_checkpoint_scan(
        service,
        checkpoint_hi_exclusive,
        start_checkpoint,
        end_checkpoint,
        filter_query.clone(),
        &scan_options,
        cancel,
    )?;
    let mut current = None;
    if let Some((checkpoint, cursor)) = partway {
        let opened = open_stored_checkpoint(service, checkpoint, cursor)?;
        let checkpoint_txs = opened.tx_range();
        if let Some(query) = &filter_query
            && !checkpoint_matches(service, query, checkpoint_txs.clone(), cancel)?
        {
            // Pruning removes a checkpoint's index rows with it.
            let floor = service.reader.get_lowest_available_checkpoint()?;
            if checkpoint < floor {
                return Err(below_serving_floor(floor));
            }
            return Err(invalid_resume_token(format_args!(
                "resumes partway through checkpoint {checkpoint}, which does not match the filter"
            )));
        }
        current = Some(opened);
        scan =
            scan.and_then(|scan| scan.after_first_checkpoint(checkpoint, checkpoint_txs, options));
    }
    // An ascending listing ends empty at this server's tip and hands the request's token back
    // for a retry once this server catches up.
    let echoed_token =
        past_tip_token.filter(|_| matches!(terminal.reason(), Ok(QueryEndReason::LedgerTip)));
    Ok(PartsListing {
        scan,
        pending: VecDeque::new(),
        current,
        covered_checkpoint_bound: None,
        read_budget: service.config.checkpoint_parts_read_budget(),
        terminal: PartsTerminal {
            scan: terminal,
            resume_token: echoed_token,
        },
    })
}

/// Opens stored checkpoint `sequence_number` to send its parts from `cursor`. A checkpoint below
/// the serving floor is refused as pruned.
fn open_stored_checkpoint(
    service: &RpcService,
    sequence_number: u64,
    cursor: PartCursor,
) -> Result<StoredCheckpointParts, RpcError> {
    let floor = service.reader.get_lowest_available_checkpoint()?;
    if sequence_number < floor {
        return Err(below_serving_floor(floor));
    }
    let summary = service
        .reader
        .inner()
        .get_checkpoint_by_sequence_number(sequence_number)
        .ok_or_else(|| {
            pruned_or(
                service,
                sequence_number,
                CheckpointNotFoundError::sequence_number(sequence_number).into(),
            )
        })?;
    StoredCheckpointParts::open(service, summary, cursor)
        .map_err(|error| pruned_or(service, sequence_number, error))
}

/// Whether any of a checkpoint's transactions, `tx_range`, satisfies the filter `query`.
fn checkpoint_matches(
    service: &RpcService,
    query: &BitmapQuery,
    tx_range: Range<u64>,
    cancel: &CancellationToken,
) -> Result<bool, RpcError> {
    if tx_range.is_empty() {
        return Ok(false);
    }
    // One checkpoint spans at most a few buckets of each leaf, so the scan needs no budget.
    let hits = drain_bitmap_hits_with_budget(
        service.clone(),
        LedgerBitmapKind::Transaction,
        TX_BITMAP_BUCKET_SIZE,
        query.clone(),
        None,
        Some(tx_range),
        ScanDirection::Ascending,
        1,
        usize::MAX,
        cancel,
    )?;
    Ok(!hits.items.is_empty())
}

fn frame(watermark: Watermark, resume_token: Bytes) -> ListCheckpointPartsResponse {
    let mut response = ListCheckpointPartsResponse::default();
    response.watermark = Some(watermark);
    response.resume_token = Some(resume_token);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grpc::v2beta::tests::FULL_MASK;
    use crate::grpc::v2beta::tests::TARGET;
    use crate::grpc::v2beta::tests::checkpoints;
    use crate::grpc::v2beta::tests::mask;
    use crate::grpc::v2beta::tests::service;

    /// A chunk stops rendering once its parts reach the part target size, whatever the size of
    /// its checkpoints, and carries a checkpoint it is partway through to the next chunk.
    #[test]
    fn chunks_hold_about_one_target_size_of_parts() {
        let service = service(TARGET);
        let mask = mask(FULL_MASK);
        let options = QueryOptions::checkpoints_from_proto(None, 10, 50).unwrap();
        let mut state = PartsState::Open {
            start_checkpoint: None,
            end_checkpoint: None,
            filter_query: None,
            resume: None,
        };
        let mut produced = 0;
        let mut chunk_sizes = Vec::new();
        let mut parts = 0;
        let mut checkpoint_split_across_chunks = false;
        loop {
            let done = next_parts_chunk(
                &service,
                &mask,
                &options,
                state,
                ChunkArgs {
                    scan_budget: 1_024,
                    chunk_item_limit: 16,
                    remaining_request_item_limit: options.limit_items - produced,
                    cancel: CancellationToken::new(),
                },
                256,
                None,
            )
            .unwrap();
            let sizes = done
                .items
                .iter()
                .filter_map(|frame| frame.part.as_ref())
                .map(|part| part.encoded_len())
                .collect::<Vec<_>>();
            // Every part but the chunk's last fits below the target.
            assert!(sizes[..sizes.len() - 1].iter().sum::<usize>() < TARGET);
            parts += sizes.len();
            chunk_sizes.push(sizes.iter().sum::<usize>());
            produced += done.produced;
            let Some(next_state) = done.next_state else {
                break;
            };
            if let PartsState::Listing(listing) = &next_state {
                checkpoint_split_across_chunks |= listing.current.is_some();
            }
            state = next_state;
        }
        assert_eq!(produced, checkpoints().len());
        assert!(chunk_sizes.len() > 2, "{chunk_sizes:?}");
        assert!(parts > chunk_sizes.len(), "small checkpoints share chunks");
        assert!(checkpoint_split_across_chunks);
    }
}
