// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::ops::Range;

use mysten_common::ZipDebugEqIteratorExt;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::storage::LedgerTxSeqDigest;

use crate::RpcError;
use crate::RpcService;
use crate::ledger_history::cursor::LedgerPoint;
use crate::ledger_history::query_options::below_serving_floor;
use crate::ledger_history::row_placement::RowPlacement;
use crate::reader::index_empty;
use crate::reader::indexes_disabled;

pub(super) fn storage_error(e: impl std::fmt::Display) -> RpcError {
    RpcError::new(tonic::Code::Internal, e.to_string())
}

pub(super) fn checkpoint_hi_exclusive(service: &RpcService) -> Result<u64, RpcError> {
    let indexes = service
        .reader
        .inner()
        .indexes()
        .ok_or_else(indexes_disabled)?;
    let checkpoint = indexes
        .get_highest_indexed_checkpoint_seq_number()
        .map_err(storage_error)?
        .ok_or_else(index_empty)?;
    checkpoint
        .checked_add(1)
        .ok_or_else(|| RpcError::new(tonic::Code::Internal, "checkpoint bound overflow"))
}

pub(super) fn checkpoint_to_tx_boundary(
    service: &RpcService,
    checkpoint: CheckpointSequenceNumber,
) -> Result<u64, RpcError> {
    if checkpoint == 0 {
        return Ok(0);
    }
    service
        .reader
        .inner()
        .get_checkpoint_by_sequence_number(checkpoint - 1)
        .map(|checkpoint| checkpoint.data().network_total_transactions)
        .ok_or_else(|| missing_checkpoint_error(service, checkpoint))
}

/// Classify a missing predecessor summary while resolving the tx boundary of
/// `checkpoint`. Range resolution runs before the serving-floor clamp, so a
/// boundary below the floor lands here first: report it as `OutOfRange`, as
/// `list_checkpoints` does. A boundary at or above the floor needs a summary
/// the store retains, so its absence is `Internal`.
fn missing_checkpoint_error(
    service: &RpcService,
    checkpoint: CheckpointSequenceNumber,
) -> RpcError {
    pruned_or(
        service,
        checkpoint,
        RpcError::new(
            tonic::Code::Internal,
            format!(
                "missing checkpoint {} while resolving tx boundary",
                checkpoint - 1
            ),
        ),
    )
}

/// Classify a read that found no data for `checkpoint` after the serving floor
/// admitted it, reporting a checkpoint now below the floor with
/// [`below_serving_floor`]. See [`classify_miss`].
pub(super) fn pruned_or(
    service: &RpcService,
    checkpoint: CheckpointSequenceNumber,
    error: RpcError,
) -> RpcError {
    classify_miss(
        checkpoint,
        || service.reader.get_lowest_available_checkpoint(),
        error,
    )
}

/// Classify a read that found no data for `checkpoint` after the serving floor
/// admitted it. The pruners advance the floor in the same write that deletes a
/// checkpoint's data, so the floor may have risen past `checkpoint` between
/// the request's floor check and its read. Re-read the floor: a checkpoint now
/// below it was pruned, reported as [`below_serving_floor`] at that floor;
/// otherwise, or if the floor cannot be read, the miss is `error`.
fn classify_miss(
    checkpoint: CheckpointSequenceNumber,
    floor: impl FnOnce() -> Result<u64, RpcError>,
    error: RpcError,
) -> RpcError {
    match floor() {
        Ok(floor) if checkpoint < floor => below_serving_floor(floor),
        _ => error,
    }
}

/// Resolve a half-open checkpoint range to the tx_sequence_number range it
/// spans. Checkpoint 0 resolves to tx_sequence_number 0. An empty checkpoint
/// range can only be of the form [x, x) and maps to an empty transaction
/// range [t, t).
pub(super) fn checkpoint_to_tx_range(
    service: &RpcService,
    checkpoint_range: Range<u64>,
) -> Result<Range<u64>, RpcError> {
    let start = checkpoint_to_tx_boundary(service, checkpoint_range.start)?;
    let end = if checkpoint_range.is_empty() {
        start
    } else {
        checkpoint_to_tx_boundary(service, checkpoint_range.end)?
    };
    Ok(start..end)
}

/// This server's serving floor: the lowest available checkpoint, and the first
/// tx_sequence_number whose checkpoint contents are still retained (the first tx of
/// that checkpoint).
struct LowestAvailable {
    checkpoint: u64,
    tx_seq: u64,
}

/// The serving floor in checkpoint and tx-seq space. This is the perpetual-store
/// pruning floor, NOT the index's own floor — the index prunes *after* the perpetual
/// store, so it can still hold `tx_seq_digest` rows for transactions whose contents
/// are already gone. Serving must be bounded by content availability, matching
/// `get_transaction`.
///
/// The first transaction of the lowest available checkpoint comes from its predecessor's
/// summary. The pruner keeps the summary at its `HighestPruned` watermark, and the floor is at
/// least one above it, so that summary exists, unless the pruner raised the floor and deleted it
/// after the floor was read. The floor is then read again and the new one resolved.
fn lowest_available(service: &RpcService) -> Result<LowestAvailable, RpcError> {
    let mut checkpoint = service.reader.get_lowest_available_checkpoint()?;
    loop {
        if checkpoint == 0 {
            return Ok(LowestAvailable {
                checkpoint,
                tx_seq: 0,
            });
        }
        if let Some(predecessor) = service
            .reader
            .inner()
            .get_checkpoint_by_sequence_number(checkpoint - 1)
        {
            return Ok(LowestAvailable {
                checkpoint,
                tx_seq: predecessor.data().network_total_transactions,
            });
        }
        let floor = service.reader.get_lowest_available_checkpoint()?;
        if floor <= checkpoint {
            return Err(missing_checkpoint_error(service, checkpoint));
        }
        checkpoint = floor;
    }
}

/// Enforce the pruning `floor` on a resolved scan's low end (`start`, tx-seq space).
/// Returns the effective start: unchanged when at/above the floor; clamped up to
/// the floor when the low end was open-ended; or [`below_serving_floor`] when an
/// explicitly requested low end (a `start_checkpoint` or `after` cursor) is below the
/// floor — that data was pruned and is permanently gone.
fn apply_tx_seq_floor(
    start: u64,
    explicit_lower: bool,
    floor: &LowestAvailable,
) -> Result<u64, RpcError> {
    if start >= floor.tx_seq {
        Ok(start)
    } else if explicit_lower {
        Err(below_serving_floor(floor.checkpoint))
    } else {
        Ok(floor.tx_seq)
    }
}

/// The serving floor resolved onto a scan: the effective first scannable
/// transaction and its containing checkpoint, after clamping a resolved
/// scan's low end to the pruning floor.
pub(super) struct ServingFloor {
    pub(super) tx_seq: u64,
    pub(super) checkpoint: u64,
}

/// Whether the request sets its own lower bound: a `start_checkpoint` or an `after` cursor. Data
/// below the serving floor is pruned and permanently gone, so such a bound below the floor is
/// `OutOfRange`, while an open-ended low end is raised to the floor.
fn has_explicit_lower_bound(
    start_checkpoint: Option<u64>,
    options: &crate::ledger_history::query_options::QueryOptions,
) -> bool {
    start_checkpoint.is_some() || options.has_after_cursor()
}

/// Rejects a request with no lower bound of its own whose checkpoint `window` lies wholly below
/// the serving floor: every checkpoint it names is pruned and permanently gone, as for an explicit
/// lower bound below the floor, so the request is `OutOfRange` rather than an empty page. A window
/// reaching the floor passes. [`ResolvedScan::apply_serving_floor`] then raises a remaining scan to
/// the floor, or rejects one that lies wholly below it; a scan the request's cursors alone leave
/// empty is served as an empty page. An empty window names no checkpoint to reject. `floor` is
/// read only when the window could lie below it.
///
/// [`ResolvedScan::apply_serving_floor`]: crate::ledger_history::query_options::ResolvedScan::apply_serving_floor
fn reject_window_below_floor(
    window: &Range<u64>,
    explicit_lower_bound: bool,
    floor: impl FnOnce() -> Result<u64, RpcError>,
) -> Result<(), RpcError> {
    if window.is_empty() || explicit_lower_bound {
        return Ok(());
    }
    let floor = floor()?;
    if window.end <= floor {
        return Err(below_serving_floor(floor));
    }
    Ok(())
}

/// [`reject_window_below_floor`] against this server's serving floor, for the request's resolved
/// checkpoint `window` (half-open, already clamped to the indexed tip).
pub(super) fn reject_window_below_serving_floor(
    service: &RpcService,
    window: &Range<u64>,
    start_checkpoint: Option<u64>,
    options: &crate::ledger_history::query_options::QueryOptions,
) -> Result<(), RpcError> {
    reject_window_below_floor(
        window,
        has_explicit_lower_bound(start_checkpoint, options),
        || service.reader.get_lowest_available_checkpoint(),
    )
}

/// The error for a request whose scan does not resolve. [`ResolvedScan::resolve`] fails only for
/// a descending cursor past the tip, with the retryable `ABOVE_LATEST_AVAILABLE`: the request
/// becomes servable once this server catches up. A request whose lower bound is an explicit
/// `start_checkpoint` below the serving floor never does, since its scan reaches pruned
/// checkpoints, so it fails with the permanent [`below_serving_floor`] instead. An `after` cursor
/// bounds a scan from below itself, so a request with one keeps `resolve_error`. `floor` is read
/// only for a request with a `start_checkpoint` and no `after` cursor.
///
/// [`ResolvedScan::resolve`]: crate::ledger_history::query_options::ResolvedScan::resolve
fn floor_error_or(
    start_checkpoint: Option<u64>,
    has_after_cursor: bool,
    floor: impl FnOnce() -> Result<u64, RpcError>,
    resolve_error: RpcError,
) -> RpcError {
    let Some(start_checkpoint) = start_checkpoint else {
        return resolve_error;
    };
    if has_after_cursor {
        return resolve_error;
    }
    match floor() {
        Ok(floor) if start_checkpoint < floor => below_serving_floor(floor),
        Ok(_) => resolve_error,
        Err(error) => error,
    }
}

/// [`floor_error_or`] against this server's serving floor.
pub(super) fn serving_floor_error_or(
    service: &RpcService,
    start_checkpoint: Option<u64>,
    options: &crate::ledger_history::query_options::QueryOptions,
    resolve_error: RpcError,
) -> RpcError {
    floor_error_or(
        start_checkpoint,
        options.has_after_cursor(),
        || service.reader.get_lowest_available_checkpoint(),
        resolve_error,
    )
}

/// Clamp a resolved scan's low end (`start_tx`, tx-seq space) to the serving
/// floor. Returns the resolved floor only when it actually moved the low end
/// (an implicit-genesis low); an explicitly requested low below the floor
/// (`start_checkpoint` or `after` cursor) errors `OutOfRange` instead, and an
/// untouched low returns `None`. Callers MUST reconcile their interval and
/// watermark metadata from the returned floor through
/// [`ResolvedScan::apply_serving_floor`], so no watermark ever claims pruned,
/// never-scanned checkpoints.
///
/// [`ResolvedScan::apply_serving_floor`]: crate::ledger_history::query_options::ResolvedScan::apply_serving_floor
pub(super) fn clamp_to_serving_floor(
    service: &RpcService,
    start_tx: u64,
    start_checkpoint: Option<u64>,
    options: &crate::ledger_history::query_options::QueryOptions,
) -> Result<Option<ServingFloor>, RpcError> {
    let explicit_lower = has_explicit_lower_bound(start_checkpoint, options);
    let floor = lowest_available(service)?;
    let clamped = apply_tx_seq_floor(start_tx, explicit_lower, &floor)?;
    if clamped == start_tx {
        return Ok(None);
    }
    Ok(Some(ServingFloor {
        tx_seq: clamped,
        checkpoint: floor.checkpoint,
    }))
}

/// Checkpoint-space analogue of [`clamp_to_serving_floor`] for scans that
/// walk checkpoint sequence numbers directly (the unfiltered
/// `list_checkpoints` path). Returns the floor checkpoint only when it
/// actually moves the resolved low end (an implicit-genesis low); an
/// explicitly requested low below the floor (`start_checkpoint` or `after`
/// cursor) errors `OutOfRange` — that data was pruned and is permanently
/// gone — and an untouched low returns `None`.
pub(super) fn clamp_checkpoints_to_serving_floor(
    service: &RpcService,
    start: u64,
    start_checkpoint: Option<u64>,
    options: &crate::ledger_history::query_options::QueryOptions,
) -> Result<Option<u64>, RpcError> {
    let explicit_lower = has_explicit_lower_bound(start_checkpoint, options);
    let floor = service.reader.get_lowest_available_checkpoint()?;
    if start >= floor {
        return Ok(None);
    }
    if explicit_lower {
        return Err(below_serving_floor(floor));
    }
    Ok(Some(floor))
}

pub(super) fn get_tx_seq_digest_multi(
    service: &RpcService,
    tx_seqs: &[u64],
) -> Result<Vec<LedgerTxSeqDigest>, RpcError> {
    if tx_seqs.is_empty() {
        return Ok(Vec::new());
    }

    let indexes = service
        .reader
        .inner()
        .indexes()
        .ok_or_else(indexes_disabled)?;
    indexes
        .ledger_tx_seq_digest_multi_get(tx_seqs)
        .map_err(storage_error)?
        .into_iter()
        .zip_debug_eq(tx_seqs.iter().copied())
        .map(|(row, tx_seq)| row.ok_or_else(|| missing_row_error(service, tx_seq)))
        .collect()
}

pub(super) fn get_tx_seq_digest_rows(
    service: &RpcService,
    range: Range<u64>,
    descending: bool,
    row_limit: usize,
) -> Result<Vec<LedgerTxSeqDigest>, RpcError> {
    if range.is_empty() || row_limit == 0 {
        return Ok(Vec::new());
    }

    let indexes = service
        .reader
        .inner()
        .indexes()
        .ok_or_else(indexes_disabled)?;
    let mut iter = indexes
        .ledger_tx_seq_digest_iter(range.start, range.end, descending)
        .map_err(storage_error)?;
    let mut rows = Vec::with_capacity(row_limit);
    let mut expected = if descending {
        range.end - 1
    } else {
        range.start
    };

    while rows.len() < row_limit {
        match iter.next() {
            Some(result) => {
                let row = result.map_err(storage_error)?;
                if row.tx_sequence_number != expected {
                    return Err(missing_row_error(service, expected));
                }
                rows.push(row);

                if descending {
                    if expected == range.start {
                        break;
                    }
                    expected -= 1;
                } else {
                    expected += 1;
                    if expected >= range.end {
                        break;
                    }
                }
            }
            None => {
                return Err(missing_row_error(service, expected));
            }
        }
    }

    Ok(rows)
}

/// The `tx_seq_digest` row of one transaction.
fn get_tx_seq_digest(service: &RpcService, tx_seq: u64) -> Result<LedgerTxSeqDigest, RpcError> {
    Ok(get_tx_seq_digest_multi(service, &[tx_seq])?
        .into_iter()
        .next()
        .expect("multi-get of one tx_seq returns one row"))
}

/// Place a transaction- or event-lane scan frontier by the one index row `placement` names, or at
/// genesis for `None` (see [`RowPlacement::transaction_boundary`] and
/// [`RowPlacement::event_boundary`]). The point lies in the placing transaction's checkpoint,
/// which bounds the covered range.
pub(super) fn place_frontier(
    service: &RpcService,
    placement: Option<RowPlacement>,
) -> Result<LedgerPoint, RpcError> {
    let Some(placement) = placement else {
        return Ok(LedgerPoint::GENESIS);
    };
    let row = get_tx_seq_digest(service, placement.tx_seq)?;
    Ok(placement.point(row.checkpoint_number, row.tx_offset as u64))
}

/// Classify a missing `tx_seq_digest` row encountered during a scan. The serving
/// floor can advance after a range is resolved (a concurrent prune), so a row
/// missing below the *current* floor was pruned mid-scan — permanently gone,
/// surfaced as [`below_serving_floor`]. A row missing at/above the floor is a genuine
/// inconsistency (`Internal`). A failed floor lookup conservatively reports the
/// latter.
fn missing_row_error(service: &RpcService, tx_seq: u64) -> RpcError {
    match lowest_available(service) {
        Ok(floor) if tx_seq < floor.tx_seq => below_serving_floor(floor.checkpoint),
        _ => missing_tx_seq_digest(tx_seq),
    }
}

fn missing_tx_seq_digest(tx_seq: u64) -> RpcError {
    RpcError::new(
        tonic::Code::Internal,
        format!("missing tx_seq_digest row for tx_seq {tx_seq}"),
    )
}

pub(super) fn remaining_range_after(
    range: Range<u64>,
    position: u64,
    ascending: bool,
) -> Option<Range<u64>> {
    let remaining = if ascending {
        position.saturating_add(1)..range.end
    } else {
        range.start..position
    };
    (!remaining.is_empty()).then_some(remaining)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger_history::query_options::assert_below_serving_floor_error;
    use crate::stub_store::StubStore;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    /// A serving floor at checkpoint 2, whose first transaction is 10.
    const FLOOR: LowestAvailable = LowestAvailable {
        checkpoint: 2,
        tx_seq: 10,
    };

    #[test]
    fn apply_tx_seq_floor_passes_through_at_or_above_floor() {
        assert_eq!(apply_tx_seq_floor(10, false, &FLOOR).unwrap(), 10);
        assert_eq!(apply_tx_seq_floor(15, true, &FLOOR).unwrap(), 15);
    }

    #[test]
    fn apply_tx_seq_floor_clamps_open_ended_low_end() {
        // No explicit low bound below the floor → clamp up to the floor.
        assert_eq!(apply_tx_seq_floor(0, false, &FLOOR).unwrap(), 10);
        assert_eq!(apply_tx_seq_floor(7, false, &FLOOR).unwrap(), 10);
    }

    #[test]
    fn apply_tx_seq_floor_errors_on_explicit_below_floor() {
        // The error names the floor checkpoint, not its first transaction.
        for start in [0u64, 9] {
            let error = apply_tx_seq_floor(start, true, &FLOOR).unwrap_err();
            assert_below_serving_floor_error(error, FLOOR.checkpoint);
        }
    }

    #[test]
    fn apply_tx_seq_floor_zero_floor_never_clamps_or_errors() {
        // Empty/unpruned index (floor 0): every start is at/above the floor.
        let floor = LowestAvailable {
            checkpoint: 0,
            tx_seq: 0,
        };
        assert_eq!(apply_tx_seq_floor(0, true, &floor).unwrap(), 0);
        assert_eq!(apply_tx_seq_floor(0, false, &floor).unwrap(), 0);
        assert_eq!(apply_tx_seq_floor(123, true, &floor).unwrap(), 123);
    }

    fn window_below_floor(
        window: Range<u64>,
        explicit_lower_bound: bool,
        floor: u64,
    ) -> Result<(), RpcError> {
        reject_window_below_floor(&window, explicit_lower_bound, || Ok(floor))
    }

    #[test]
    fn window_wholly_below_floor_without_lower_bound_is_out_of_range() {
        // The window's exclusive end at or below the floor: every checkpoint it names is pruned.
        for window in [0..10, 0..5, 3..10] {
            let error = window_below_floor(window.clone(), false, 10).unwrap_err();
            assert_below_serving_floor_error(error, 10);
        }
    }

    #[test]
    fn window_reaching_floor_is_served() {
        // The window's last checkpoint is the floor itself, or lies above it.
        for window in [0..11, 9..11, 10..20, 15..20] {
            assert!(
                window_below_floor(window.clone(), false, 10).is_ok(),
                "{window:?}"
            );
        }
    }

    #[test]
    fn window_below_floor_rule_skips_empty_windows_and_explicit_lower_bounds() {
        // An empty window names no checkpoint; an explicit lower bound below the floor is
        // rejected by the serving-floor clamp instead.
        for window in [0..0, 5..5, 10..10] {
            assert!(
                window_below_floor(window.clone(), false, 10).is_ok(),
                "{window:?}"
            );
        }
        window_below_floor(0..10, true, 10).unwrap();

        // Neither reads the floor.
        let unread_floor = || -> Result<u64, RpcError> { panic!("floor read") };
        reject_window_below_floor(&(5..5), false, unread_floor).unwrap();
        reject_window_below_floor(&(0..10), true, unread_floor).unwrap();
    }

    /// Stands in for the retryable error a cursor past the tip resolves to.
    fn past_tip() -> RpcError {
        RpcError::new(tonic::Code::OutOfRange, "cursor past the tip")
    }

    #[test]
    fn unresolved_scan_down_to_a_start_below_the_floor_is_below_earliest() {
        for start_checkpoint in [0, 9] {
            let error = floor_error_or(Some(start_checkpoint), false, || Ok(10), past_tip());
            assert_below_serving_floor_error(error, 10);
        }
    }

    #[test]
    fn unresolved_scan_keeps_its_error_unless_it_starts_below_the_floor() {
        // A start at or above the floor becomes servable once the server catches up.
        for start_checkpoint in [10, 11] {
            let error = floor_error_or(Some(start_checkpoint), false, || Ok(10), past_tip());
            assert_eq!(error.to_string(), past_tip().to_string());
        }

        // Without a `start_checkpoint`, or with an `after` cursor bounding the scan from below,
        // the floor is not read.
        let unread_floor = || -> Result<u64, RpcError> { panic!("floor read") };
        for (start_checkpoint, has_after_cursor) in [(None, false), (None, true), (Some(0), true)] {
            let error =
                floor_error_or(start_checkpoint, has_after_cursor, unread_floor, past_tip());
            assert_eq!(error.to_string(), past_tip().to_string());
        }
    }

    /// Stands in for the `Internal` error a read reports for missing data.
    fn missing_data() -> RpcError {
        RpcError::new(tonic::Code::Internal, "missing effects")
    }

    #[test]
    fn miss_below_the_reread_floor_is_pruned() {
        for checkpoint in [0, 9] {
            let error = classify_miss(checkpoint, || Ok(10), missing_data());
            assert_below_serving_floor_error(error, 10);
        }
    }

    #[test]
    fn miss_at_or_above_the_reread_floor_keeps_its_error() {
        // The floor still covers the checkpoint, so its data should be present.
        for checkpoint in [10, 11] {
            let error = classify_miss(checkpoint, || Ok(10), missing_data());
            assert_eq!(error.to_string(), missing_data().to_string());
        }

        // A failed floor read cannot show the data was pruned.
        let error = classify_miss(
            0,
            || Err(RpcError::new(tonic::Code::Internal, "floor unavailable")),
            missing_data(),
        );
        assert_eq!(error.to_string(), missing_data().to_string());
    }

    /// A node that pruned the summaries below its floor keeps genesis and the summary just below
    /// the floor. The floor's first transaction resolves from that summary, and a boundary whose
    /// predecessor summary is pruned is reported as below the floor.
    #[test]
    fn serving_floor_resolves_from_the_summary_below_it() {
        let mut builder = TestCheckpointBuilder::new(0);
        let mut checkpoints = Vec::new();
        for object in 0..4 {
            builder = builder
                .start_transaction(0)
                .create_owned_object(object)
                .finish_transaction();
            checkpoints.push(builder.build_checkpoint());
        }
        checkpoints.remove(1);
        let floor_first_tx = checkpoints[1].summary.network_total_transactions;
        let service = StubStore {
            lowest_available_checkpoint: 3,
            ..StubStore::with_checkpoints(checkpoints)
        }
        .into_service();

        let floor = lowest_available(&service).unwrap();
        assert_eq!(floor.checkpoint, 3);
        assert_eq!(floor.tx_seq, floor_first_tx);
        assert_below_serving_floor_error(checkpoint_to_tx_boundary(&service, 2).unwrap_err(), 3);
    }
}
