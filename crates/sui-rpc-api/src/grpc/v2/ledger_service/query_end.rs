// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Instant;

use futures::StreamExt;
use futures::stream::BoxStream;
use sui_rpc::proto::sui::rpc::v2::QueryEnd;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use tokio::task::JoinHandle;
use tracing::info;

use crate::RpcError;
use crate::ledger_history::query_options::Ordering;
use crate::ledger_history::watermark::ScanTerminal;
use crate::metrics::ListRequestMetrics;

use super::chunked_scan::ChunkArgs;
use super::chunked_scan::ChunkedScan;
use super::chunked_scan::ScanChunkDone;

/// A response frame of a ledger List stream.
pub(super) trait ListStreamFrame: prost::Message + Send + 'static {
    /// The checkpoint coverage claim of the frame's watermark, if it makes one.
    fn watermark_checkpoint(&self) -> Option<u64>;

    /// Whether the frame carries a payload, rather than only a watermark.
    fn is_data(&self) -> bool;

    fn set_end(&mut self, end: QueryEnd);

    /// Whether the chunk that produced this frame ended the page with it, before the page's item
    /// limit, as `ListCheckpointParts` does once a request has spent its read budget.
    fn ends_page(&self) -> bool {
        false
    }
}

/// How a List stream that ends below its item limit sends its last frame.
pub(super) enum TerminalAction<F> {
    /// The stream sends `frame` with a `QueryEnd` for `reason`, and ends successfully.
    End { reason: QueryEndReason, frame: F },
    /// The stream sends `frame`, which has no `QueryEnd`, then fails with `error`.
    Fail { frame: F, error: RpcError },
}

/// The last frame of a stream whose scan ended at `terminal`, built by `watermark_frame` from the
/// terminal's watermark. A scan that reached this server's serving floor hands back the watermark
/// at the floor, then fails, since everything below the floor is pruned.
pub(super) fn finish_scan_terminal<F>(
    terminal: ScanTerminal,
    covered_checkpoint_bound: Option<u64>,
    watermark_frame: impl FnOnce(Watermark) -> Result<F, RpcError>,
) -> Result<TerminalAction<F>, RpcError> {
    let reason = terminal.reason();
    let frame = watermark_frame(terminal.into_watermark(covered_checkpoint_bound))?;
    Ok(match reason {
        Ok(reason) => TerminalAction::End { reason, frame },
        Err(error) => TerminalAction::Fail { frame, error },
    })
}

/// Streams the frames of the chunked scan that `make_scan` starts on the stream's first poll.
///
/// Every frame's watermark coverage claim updates the covered checkpoint bound that the scan's
/// terminal watermark claims. Hitting the scan's item limit takes precedence over the scan's
/// terminal, including a terminal that would fail the stream: the frame that completes the last
/// item ends the page with `ITEM_LIMIT`, as does a frame that ends the page early
/// ([`ListStreamFrame::ends_page`]). Otherwise `finish_terminal` turns the scan's terminal and
/// the covered checkpoint bound into the stream's last frame, or into an error that fails the
/// stream before it sends one. Only a stream that ends successfully records its query end and
/// logs its completion.
pub(super) fn drive_ledger_list_stream<Frame, State, Spawn, Terminal>(
    method: &'static str,
    started: Instant,
    filtered: bool,
    ordering: Ordering,
    mut request_metrics: ListRequestMetrics,
    make_scan: impl FnOnce() -> ChunkedScan<State, Frame, Spawn, Terminal> + Send + 'static,
    finish_terminal: impl FnOnce(Terminal, Option<u64>) -> Result<TerminalAction<Frame>, RpcError>
    + Send
    + 'static,
) -> BoxStream<'static, Result<Frame, RpcError>>
where
    Frame: ListStreamFrame,
    State: Send + 'static,
    Terminal: Send + 'static,
    Spawn: FnMut(
            State,
            ChunkArgs,
        ) -> JoinHandle<Result<ScanChunkDone<State, Frame, Terminal>, RpcError>>
        + Send
        + 'static,
{
    async_stream::try_stream! {
        let mut scan = make_scan();
        let limit_items = scan.limit_items();
        let mut covered_checkpoint_bound = None;
        let mut page_ended = false;
        while let Some(mut frame) = scan.next_item().await? {
            if let Some(checkpoint) = frame.watermark_checkpoint() {
                covered_checkpoint_bound = Some(checkpoint);
            }
            if frame.ends_page() || (scan.produced() == limit_items && scan.exhausted()) {
                page_ended = true;
                frame.set_end(query_end(QueryEndReason::ItemLimit));
                request_metrics.finish_success(
                    QueryEndReason::ItemLimit,
                    filtered.then(|| scan.bitmap_buckets_evaluated()),
                );
            }
            request_metrics.observe_frame(&frame, frame.is_data());
            let yield_started = request_metrics.yield_clock();
            yield frame;
            request_metrics.observe_yield_wait(yield_started);
        }

        let produced = scan.produced();
        let bitmap_buckets_evaluated = filtered.then(|| scan.bitmap_buckets_evaluated());
        let terminal = scan.into_terminal().expect("query emits terminal state");
        // A page that fills its item limit, or that a frame ended early, already ended with its
        // last frame.
        let terminal_reason = if page_ended || produced == limit_items {
            QueryEndReason::ItemLimit
        } else {
            match finish_terminal(terminal, covered_checkpoint_bound)? {
                TerminalAction::End { reason, mut frame } => {
                    frame.set_end(query_end(reason));
                    request_metrics.observe_frame(&frame, false);
                    request_metrics.finish_success(reason, bitmap_buckets_evaluated);
                    let yield_started = request_metrics.yield_clock();
                    yield frame;
                    request_metrics.observe_yield_wait(yield_started);
                    reason
                }
                TerminalAction::Fail { frame, error } => {
                    request_metrics.observe_frame(&frame, false);
                    let yield_started = request_metrics.yield_clock();
                    yield frame;
                    request_metrics.observe_yield_wait(yield_started);
                    Err::<(), _>(error)?;
                    return;
                }
            }
        };
        info!(
            filtered,
            limit_items,
            ?ordering,
            emitted = produced,
            ?terminal_reason,
            elapsed_ms = started.elapsed().as_millis(),
            "{}: done",
            method
        );
    }
    .boxed()
}

pub(super) fn query_end(reason: QueryEndReason) -> QueryEnd {
    let mut end = QueryEnd::default();
    end.reason = Some(reason as i32);
    end
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::VecDeque;

    use prometheus::Registry;
    use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
    use sui_rpc::proto::sui::rpc::v2::ListTransactionsResponse;
    use sui_rpc::proto::sui::rpc::v2beta::CheckpointPart;
    use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsResponse;

    use crate::ledger_history::cursor::CursorKind;
    use crate::ledger_history::cursor::LedgerPoint;
    use crate::ledger_history::cursor::Position;
    use crate::ledger_history::query_options::RangeExhaustion;
    use crate::metrics::ListApiMetrics;

    use super::*;

    const SCAN_BUDGET: usize = 100;

    /// One chunk a scripted scan worker returns.
    struct ScriptedChunk<F, T> {
        items: Vec<F>,
        produced: usize,
        terminal: T,
        buckets_evaluated: usize,
    }

    fn chunk<F, T>(items: Vec<F>, produced: usize, terminal: T) -> ScriptedChunk<F, T> {
        ScriptedChunk {
            items,
            produced,
            terminal,
            buckets_evaluated: 0,
        }
    }

    /// Drives `chunks`, which the scan's workers return in order, to completion with metrics
    /// recorded on `registry`. Every chunk but the last leaves state to continue from.
    async fn drive<F, T>(
        registry: &Registry,
        filtered: bool,
        limit_items: usize,
        chunks: Vec<Result<ScriptedChunk<F, T>, RpcError>>,
        finish_terminal: impl FnOnce(T, Option<u64>) -> Result<TerminalAction<F>, RpcError>
        + Send
        + 'static,
    ) -> Vec<Result<F, RpcError>>
    where
        F: ListStreamFrame,
        T: Send + 'static,
    {
        let handles = ListApiMetrics::new(registry).stream_metrics("list_test", "test");
        let started = Instant::now();
        let mut chunks = VecDeque::from(chunks);
        drive_ledger_list_stream(
            "list_test",
            started,
            filtered,
            Ordering::Ascending,
            ListRequestMetrics::new(Some(handles), started),
            move || {
                ChunkedScan::new(
                    0usize,
                    limit_items,
                    1,
                    SCAN_BUDGET,
                    move |state, args: ChunkArgs| {
                        let chunk = chunks
                            .pop_front()
                            .expect("the scan asks only for scripted chunks");
                        let more = !chunks.is_empty();
                        tokio::spawn(async move {
                            chunk.map(|chunk| ScanChunkDone {
                                items: chunk.items,
                                produced: chunk.produced,
                                next_state: more.then_some(state + 1),
                                terminal: chunk.terminal,
                                remaining_scan_budget: args.scan_budget - chunk.buckets_evaluated,
                            })
                        })
                    },
                )
            },
            finish_terminal,
        )
        .collect()
        .await
    }

    fn unreachable_terminal<F, T>(_: T, _: Option<u64>) -> Result<TerminalAction<F>, RpcError> {
        panic!("a page that fills its item limit does not finish its scan terminal")
    }

    fn watermark(checkpoint: u64) -> Watermark {
        let mut watermark = Watermark::default();
        watermark.checkpoint = Some(checkpoint);
        watermark
    }

    fn transaction_frame(checkpoint: u64) -> ListTransactionsResponse {
        let mut transaction = ExecutedTransaction::default();
        transaction.digest = Some(format!("transaction-{checkpoint}"));
        let mut frame = ListTransactionsResponse::default();
        frame.transaction = Some(transaction);
        frame.watermark = Some(watermark(checkpoint));
        frame
    }

    fn watermark_frame(watermark: Watermark) -> ListTransactionsResponse {
        let mut frame = ListTransactionsResponse::default();
        frame.watermark = Some(watermark);
        frame
    }

    fn part_frame(checkpoint: u64, is_last: bool) -> ListCheckpointPartsResponse {
        let mut part = CheckpointPart::default();
        part.sequence_number = Some(checkpoint);
        part.is_last = Some(is_last);
        let mut frame = ListCheckpointPartsResponse::default();
        frame.part = Some(part);
        frame.watermark = Some(watermark(checkpoint));
        frame
    }

    fn scan_limit() -> ScanTerminal {
        ScanTerminal::ScanLimit {
            watermark: watermark(40),
        }
    }

    fn serving_floor() -> ScanTerminal {
        ScanTerminal::from_range_exhaustion(
            RangeExhaustion::ServingFloor {
                floor_checkpoint: 3,
            },
            Position::Transactions {
                tx_seq: 30,
                public_position: LedgerPoint::checkpoint_start(3),
            },
            LedgerPoint::checkpoint_start(3),
            None,
        )
    }

    fn natural_range(exhaustion: RangeExhaustion) -> ScanTerminal {
        ScanTerminal::from_range_exhaustion(
            exhaustion,
            Position::Transactions {
                tx_seq: 80,
                public_position: LedgerPoint::checkpoint_start(8),
            },
            LedgerPoint::checkpoint_start(8),
            Some(7),
        )
    }

    /// The `QueryEnd` reason of each of `frames`, none of which failed.
    fn end_reasons<F>(
        frames: &[Result<F, RpcError>],
        end: impl Fn(&F) -> Option<&QueryEnd>,
    ) -> Vec<Option<QueryEndReason>> {
        frames
            .iter()
            .map(|frame| end(frame.as_ref().expect("a successful frame")).map(QueryEnd::reason))
            .collect()
    }

    /// The `list_query_ends_total` samples, by reason label.
    fn query_ends(registry: &Registry) -> BTreeMap<String, f64> {
        registry
            .gather()
            .iter()
            .filter(|family| family.name() == "list_query_ends_total")
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let reason = metric
                    .get_label()
                    .iter()
                    .find(|label| label.name() == "reason")
                    .expect("reason label")
                    .value()
                    .to_owned();
                (reason, metric.get_counter().value())
            })
            .collect()
    }

    fn counter_total(registry: &Registry, name: &str) -> f64 {
        registry
            .gather()
            .iter()
            .filter(|family| family.name() == name)
            .flat_map(|family| family.get_metric())
            .map(|metric| metric.get_counter().value())
            .sum()
    }

    /// The sample count and sum of histogram `name`.
    fn histogram(registry: &Registry, name: &str) -> (u64, f64) {
        registry
            .gather()
            .iter()
            .filter(|family| family.name() == name)
            .flat_map(|family| family.get_metric())
            .map(|metric| {
                let histogram = metric.get_histogram();
                (histogram.get_sample_count(), histogram.get_sample_sum())
            })
            .fold((0, 0.0), |(count, sum), (c, s)| (count + c, sum + s))
    }

    /// The status of the error that ends `frames`.
    fn final_error<F: std::fmt::Debug>(frames: &mut Vec<Result<F, RpcError>>) -> tonic::Status {
        tonic::Status::from(
            frames
                .pop()
                .expect("a failed stream sends its error")
                .expect_err("the stream fails"),
        )
    }

    /// Every part frame records its page bytes, and the last part of the checkpoint that reaches
    /// the item limit ends the page with `ITEM_LIMIT`.
    #[tokio::test]
    async fn non_last_parts_count_in_the_page_and_the_last_part_ends_it_at_the_item_limit() {
        let registry = Registry::new();
        let frames = drive(
            &registry,
            false,
            2,
            vec![
                Ok(chunk(
                    vec![part_frame(0, true), part_frame(1, false)],
                    1,
                    scan_limit(),
                )),
                Ok(chunk(vec![part_frame(1, true)], 1, scan_limit())),
            ],
            unreachable_terminal,
        )
        .await;
        assert_eq!(
            end_reasons(&frames, |frame| frame.end.as_ref()),
            [None, None, Some(QueryEndReason::ItemLimit)]
        );
        assert_eq!(histogram(&registry, "list_response_page_bytes").0, 3);
        assert_eq!(counter_total(&registry, "list_watermark_frames_total"), 0.0);
        assert_eq!(
            query_ends(&registry),
            BTreeMap::from([("item_limit".to_owned(), 1.0)])
        );
    }

    /// A page that fills its item limit ends with `ITEM_LIMIT` on its last item whatever its scan
    /// terminal, including one that fails the stream below the item limit.
    #[tokio::test]
    async fn item_limit_takes_precedence_over_the_scan_terminal() {
        for terminal in [scan_limit(), serving_floor()] {
            let registry = Registry::new();
            let frames = drive(
                &registry,
                false,
                2,
                vec![Ok(chunk(
                    vec![transaction_frame(5), transaction_frame(6)],
                    2,
                    terminal,
                ))],
                unreachable_terminal,
            )
            .await;
            assert_eq!(
                end_reasons(&frames, |frame| frame.end.as_ref()),
                [None, Some(QueryEndReason::ItemLimit)]
            );
            assert_eq!(counter_total(&registry, "list_watermark_frames_total"), 0.0);
            assert_eq!(
                query_ends(&registry),
                BTreeMap::from([("item_limit".to_owned(), 1.0)])
            );
        }
    }

    /// Below the item limit, the scan terminal's watermark frame ends the page with the terminal's
    /// reason. A cursor bound claims the coverage of the frames before it.
    #[tokio::test]
    async fn below_the_item_limit_the_scan_terminal_ends_the_page() {
        for (terminal, reason, label, claimed_checkpoint) in [
            (scan_limit(), QueryEndReason::ScanLimit, "scan_limit", 40),
            (
                natural_range(RangeExhaustion::LedgerTip),
                QueryEndReason::LedgerTip,
                "ledger_tip",
                7,
            ),
            (
                natural_range(RangeExhaustion::CheckpointBound),
                QueryEndReason::CheckpointBound,
                "checkpoint_bound",
                7,
            ),
            (
                natural_range(RangeExhaustion::CursorBound {
                    kind: CursorKind::Boundary,
                }),
                QueryEndReason::CursorBound,
                "cursor_bound",
                6,
            ),
        ] {
            let registry = Registry::new();
            let frames = drive(
                &registry,
                false,
                3,
                vec![Ok(chunk(
                    vec![transaction_frame(5), transaction_frame(6)],
                    2,
                    terminal,
                ))],
                |terminal, covered| {
                    finish_scan_terminal(terminal, covered, |watermark| {
                        Ok(watermark_frame(watermark))
                    })
                },
            )
            .await;
            assert_eq!(
                end_reasons(&frames, |frame| frame.end.as_ref()),
                [None, None, Some(reason)],
                "{label}"
            );
            let terminal_frame = frames[2].as_ref().unwrap();
            assert!(terminal_frame.transaction.is_none(), "{label}");
            assert_eq!(
                terminal_frame.watermark.as_ref().unwrap().checkpoint,
                Some(claimed_checkpoint),
                "{label}"
            );
            assert_eq!(histogram(&registry, "list_response_page_bytes").0, 2);
            assert_eq!(counter_total(&registry, "list_watermark_frames_total"), 1.0);
            assert_eq!(
                query_ends(&registry),
                BTreeMap::from([(label.to_owned(), 1.0)])
            );
        }
    }

    /// A failing terminal sends the frames before it and one watermark frame without an end, then
    /// fails the stream, which records no query end.
    #[tokio::test]
    async fn failing_terminal_sends_its_watermark_frame_then_fails() {
        let registry = Registry::new();
        let mut frames = drive(
            &registry,
            true,
            3,
            vec![Ok(chunk(
                vec![transaction_frame(5), transaction_frame(6)],
                2,
                serving_floor(),
            ))],
            |terminal, covered| {
                finish_scan_terminal(terminal, covered, |watermark| {
                    Ok(watermark_frame(watermark))
                })
            },
        )
        .await;
        assert_eq!(final_error(&mut frames).code(), tonic::Code::OutOfRange);
        assert_eq!(
            end_reasons(&frames, |frame| frame.end.as_ref()),
            [None, None, None]
        );
        let floor_frame = frames[2].as_ref().unwrap();
        assert!(floor_frame.transaction.is_none());
        assert_eq!(floor_frame.watermark.as_ref().unwrap().checkpoint, Some(3));
        assert_eq!(counter_total(&registry, "list_watermark_frames_total"), 1.0);
        assert!(query_ends(&registry).is_empty());
        assert_eq!(histogram(&registry, "list_bitmap_buckets_evaluated").0, 0);
    }

    /// A terminal that cannot be turned into a frame fails the stream without a terminal frame or
    /// a query end.
    #[tokio::test]
    async fn terminal_error_fails_without_a_terminal_frame() {
        let registry = Registry::new();
        let mut frames = drive(
            &registry,
            false,
            3,
            vec![Ok(chunk(vec![transaction_frame(5)], 1, scan_limit()))],
            |_, _| {
                Err(RpcError::new(
                    tonic::Code::Internal,
                    "terminal cannot be rendered",
                ))
            },
        )
        .await;
        let status = final_error(&mut frames);
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "terminal cannot be rendered");
        assert_eq!(end_reasons(&frames, |frame| frame.end.as_ref()), [None]);
        assert_eq!(counter_total(&registry, "list_watermark_frames_total"), 0.0);
        assert!(query_ends(&registry).is_empty());
    }

    /// A filtered stream records the bitmap buckets its scan evaluated when it ends, at its item
    /// limit or at its scan terminal; an unfiltered stream records none.
    #[tokio::test]
    async fn only_filtered_streams_record_bitmap_buckets_evaluated() {
        for filtered in [false, true] {
            for (limit_items, label) in [(1, "item_limit"), (2, "scan_limit")] {
                let registry = Registry::new();
                let mut scripted = chunk(vec![transaction_frame(5)], 1, scan_limit());
                scripted.buckets_evaluated = 4;
                let frames = drive(
                    &registry,
                    filtered,
                    limit_items,
                    vec![Ok(scripted)],
                    |terminal, covered| {
                        finish_scan_terminal(terminal, covered, |watermark| {
                            Ok(watermark_frame(watermark))
                        })
                    },
                )
                .await;
                assert!(frames.iter().all(Result::is_ok));
                assert_eq!(
                    query_ends(&registry),
                    BTreeMap::from([(label.to_owned(), 1.0)])
                );
                assert_eq!(
                    histogram(&registry, "list_bitmap_buckets_evaluated"),
                    if filtered { (1, 4.0) } else { (0, 0.0) },
                    "filtered: {filtered}, {label}"
                );
            }
        }
    }

    /// A worker error ends the stream after the frames of the chunks before it, with no terminal
    /// frame and no query end.
    #[tokio::test]
    async fn worker_error_fails_the_stream_after_earlier_chunks() {
        let registry = Registry::new();
        let mut frames = drive(
            &registry,
            false,
            5,
            vec![
                Ok(chunk(vec![transaction_frame(7)], 1, scan_limit())),
                Err(RpcError::new(tonic::Code::Internal, "injected scan fault")),
            ],
            |terminal, covered| {
                finish_scan_terminal(terminal, covered, |watermark| {
                    Ok(watermark_frame(watermark))
                })
            },
        )
        .await;
        let status = final_error(&mut frames);
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "injected scan fault");
        assert_eq!(frames.len(), 1);
        let first = frames[0].as_ref().unwrap();
        assert_eq!(
            first
                .transaction
                .as_ref()
                .and_then(|transaction| transaction.digest.as_deref()),
            Some("transaction-7")
        );
        assert!(first.end.is_none());
        assert_eq!(counter_total(&registry, "list_watermark_frames_total"), 0.0);
        assert!(query_ends(&registry).is_empty());
    }
}
