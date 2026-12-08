// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `sui.rpc.v2beta.LedgerService.GetCheckpointParts`: one checkpoint as a stream of parts.

use std::sync::Arc;

use futures::StreamExt;
use futures::stream::BoxStream;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2beta::GetCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::GetCheckpointPartsResponse;
use sui_rpc::proto::sui::rpc::v2beta::get_checkpoint_parts_request::CheckpointId;
use sui_sdk_types::Digest;
use sui_types::messages_checkpoint::VerifiedCheckpoint;
use tokio_util::sync::CancellationToken;

use crate::ErrorReason;
use crate::RpcError;
use crate::RpcService;
use crate::error::CheckpointNotFoundError;
use crate::grpc::v2beta::checkpoint_parts::PartsReadMask;
use crate::grpc::v2beta::checkpoint_parts::StoredCheckpointParts;
use crate::grpc::v2beta::checkpoint_parts::check_part_cursor_mask;
use crate::grpc::v2beta::checkpoint_parts::decode_resume_token;
use crate::grpc::v2beta::checkpoint_parts::invalid_resume_token;
use crate::grpc::v2beta::checkpoint_parts::part_resume_token;
use crate::grpc::v2beta::checkpoint_parts::validate_parts_read_mask;
use crate::ledger_history::cursor::PartCursor;
use crate::ledger_history::cursor::ResumePoint;
use crate::ledger_history::cursor::ResumeToken;
use crate::ledger_history::query_options::Ordering;
use crate::ledger_history::query_options::below_serving_floor;

use super::chunked_scan::ChunkArgs;
use super::chunked_scan::ChunkedScan;
use super::chunked_scan::ScanChunkDone;
use super::chunked_scan::cancelled;
use super::chunked_scan::spawn_list_chunk;
use super::ledger_read::pruned_or;

pub(crate) type GetCheckpointPartsStream =
    BoxStream<'static, Result<GetCheckpointPartsResponse, RpcError>>;

/// Streams the parts of one checkpoint. A blocking worker reads and renders one part at a time;
/// the next part is read while the stream sends the previous one, and a slow client holds no
/// worker.
pub(crate) async fn get_checkpoint_parts(
    service: RpcService,
    request: GetCheckpointPartsRequest,
) -> Result<GetCheckpointPartsStream, RpcError> {
    let mask = Arc::new(validate_parts_read_mask(request.read_mask)?);
    let requested = match request.checkpoint_id {
        Some(CheckpointId::SequenceNumber(sequence_number)) => {
            RequestedCheckpoint::SequenceNumber(sequence_number)
        }
        Some(CheckpointId::Digest(digest)) => {
            RequestedCheckpoint::Digest(digest.parse::<Digest>().map_err(|error| {
                FieldViolation::new("digest")
                    .with_description(format!("invalid digest: {error}"))
                    .with_reason(ErrorReason::FieldInvalid)
            })?)
        }
        // `CheckpointId` is non-exhaustive; this server knows no other variant.
        Some(_) => {
            return Err(FieldViolation::new("checkpoint_id")
                .with_description("unknown checkpoint_id")
                .with_reason(ErrorReason::FieldInvalid)
                .into());
        }
        None => RequestedCheckpoint::Latest,
    };
    let token = request
        .resume_token
        .as_deref()
        .map(decode_resume_token)
        .transpose()?;
    if let Some(ResumeToken {
        point: ResumePoint::Exhausted,
        ..
    }) = token
    {
        return Err(invalid_resume_token(
            "follows the last checkpoint of a descending listing, so it resumes in no checkpoint",
        ));
    }
    if let (RequestedCheckpoint::SequenceNumber(requested), Some(resumed)) =
        (requested, token.and_then(|token| token.point.checkpoint()))
        && requested != resumed
    {
        return Err(checkpoint_mismatch(requested, resumed));
    }
    if let Some(ResumeToken {
        point: ResumePoint::Partway { checkpoint, cursor },
        ..
    }) = token
    {
        check_part_cursor_mask(&mask, checkpoint, cursor.position)?;
    }
    // A resumed stream's tokens keep the ordering of the stream that minted them.
    let ordering = token.map_or(Ordering::Ascending, |token| token.ordering);
    let initial_state = GetPartsState::Open { requested, token };

    Ok(async_stream::try_stream! {
        // One checkpoint, sent in chunks until its last part.
        let mut scan = ChunkedScan::new(initial_state, 1, 1, 0, move |state, args: ChunkArgs| {
            let service = service.clone();
            let mask = mask.clone();
            spawn_list_chunk(None, move |_| {
                next_parts_chunk(&service, &mask, ordering, state, &args.cancel)
            })
        });
        while let Some(response) = scan.next_item().await? {
            yield response;
        }
    }
    .boxed())
}

/// The checkpoint a request names in `checkpoint_id`.
#[derive(Clone, Copy)]
enum RequestedCheckpoint {
    SequenceNumber(u64),
    Digest(Digest),
    /// The checkpoint a resume token resumes in, or else the latest.
    Latest,
}

enum GetPartsState {
    /// The checkpoint is not looked up yet.
    Open {
        requested: RequestedCheckpoint,
        token: Option<ResumeToken>,
    },
    /// The checkpoint is partway sent, and the request has `read_budget` bytes left to read from
    /// the store.
    Sending {
        checkpoint: Box<StoredCheckpointParts>,
        read_budget: usize,
    },
}

type GetPartsChunk = ScanChunkDone<GetPartsState, GetCheckpointPartsResponse, ()>;

fn next_parts_chunk(
    service: &RpcService,
    mask: &PartsReadMask,
    ordering: Ordering,
    state: GetPartsState,
    cancel: &CancellationToken,
) -> Result<GetPartsChunk, RpcError> {
    let (mut checkpoint, read_budget) = match state {
        GetPartsState::Open { requested, token } => (
            open_checkpoint(service, requested, token)?,
            service.config.checkpoint_parts_read_budget(),
        ),
        GetPartsState::Sending {
            checkpoint,
            read_budget,
        } => (checkpoint, read_budget),
    };
    let sequence_number = checkpoint.sequence_number();
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let rendered = checkpoint.render_next(service, mask, read_budget)?;
    let is_last = rendered.is_last();
    let read_budget = read_budget.saturating_sub(rendered.store_bytes_read);
    let mut response = GetCheckpointPartsResponse::default();
    // The last part leaves nothing to resume.
    response.resume_token = rendered
        .next
        .map(|next| part_resume_token(ordering, sequence_number, Some(next)).encode());
    response.part = Some(rendered.part);
    Ok(GetPartsChunk {
        items: vec![response],
        produced: usize::from(is_last),
        // A request that has spent its read budget ends after this part, and the client resumes
        // with the part's token.
        next_state: (!is_last && read_budget > 0).then_some(GetPartsState::Sending {
            checkpoint,
            read_budget,
        }),
        terminal: (),
        remaining_scan_budget: 0,
    })
}

/// Looks up the requested checkpoint as `GetCheckpoint` does: by sequence number, by digest, at
/// the checkpoint a resume token resumes in, or the latest. Data below the serving floor is
/// refused as pruned, before and after the reads.
fn open_checkpoint(
    service: &RpcService,
    requested: RequestedCheckpoint,
    token: Option<ResumeToken>,
) -> Result<Box<StoredCheckpointParts>, RpcError> {
    let store = service.reader.inner();
    let floor = service.reader.get_lowest_available_checkpoint()?;
    let by_sequence_number = |sequence_number: u64| -> Result<VerifiedCheckpoint, RpcError> {
        store
            .get_checkpoint_by_sequence_number(sequence_number)
            .ok_or_else(|| {
                pruned_or(
                    service,
                    sequence_number,
                    CheckpointNotFoundError::sequence_number(sequence_number).into(),
                )
            })
    };
    let resumed = token.and_then(|token| token.point.checkpoint());
    let summary = match requested {
        RequestedCheckpoint::SequenceNumber(sequence_number) => {
            by_sequence_number(sequence_number)?
        }
        RequestedCheckpoint::Digest(digest) => store
            .get_checkpoint_by_digest(&digest.into())
            .ok_or_else(|| CheckpointNotFoundError::digest(digest))?,
        RequestedCheckpoint::Latest => match resumed {
            Some(sequence_number) => by_sequence_number(sequence_number)?,
            None => store.get_latest_checkpoint()?,
        },
    };
    let sequence_number = summary.data().sequence_number;
    if let Some(resumed) = resumed
        && resumed != sequence_number
    {
        return Err(checkpoint_mismatch(sequence_number, resumed));
    }
    if sequence_number < floor {
        return Err(below_serving_floor(floor));
    }
    let latest = store.get_latest_checkpoint()?.data().sequence_number;
    if sequence_number > latest {
        return Err(CheckpointNotFoundError::sequence_number(sequence_number).into());
    }
    let cursor = token.map_or(PartCursor::START, |token| token.point.cursor());
    let checkpoint = StoredCheckpointParts::open(service, summary, cursor)
        .map_err(|error| pruned_or(service, sequence_number, error))?;
    Ok(Box::new(checkpoint))
}

fn checkpoint_mismatch(requested: u64, resumed: u64) -> RpcError {
    invalid_resume_token(format_args!(
        "resumes in checkpoint {resumed}, not the requested checkpoint {requested}"
    ))
}
