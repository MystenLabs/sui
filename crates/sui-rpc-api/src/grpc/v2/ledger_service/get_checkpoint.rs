// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::object_set::mask_requests_object_set;
use super::object_set::missing_object_version_error;
use crate::ErrorDetails;
use crate::ErrorReason;
use crate::RpcError;
use crate::RpcService;
use crate::error::CheckpointNotFoundError;
use crate::grpc::v2::render::RenderContext;
use crate::ledger_history::query_options::below_serving_floor;
use crate::ledger_history::query_options::ledger_error_info;
use prost_types::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::merge::Merge;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::Checkpoint;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
use sui_rpc::proto::sui::rpc::v2::GetCheckpointResponse;
use sui_rpc::proto::sui::rpc::v2::ObjectSet;
use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId;
use sui_sdk_types::Digest;
use sui_types::balance_change::derive_balance_changes_2;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::messages_checkpoint::CheckpointContents;
use sui_types::messages_checkpoint::CheckpointSummary;
use sui_types::messages_checkpoint::VerifiedCheckpoint;
use sui_types::storage::error::Kind as StorageErrorKind;

pub const READ_MASK_DEFAULT: &str = crate::read_mask_defaults::CHECKPOINT;

#[tracing::instrument(skip(service))]
pub fn get_checkpoint(
    service: &RpcService,
    request: GetCheckpointRequest,
) -> Result<GetCheckpointResponse, RpcError> {
    let read_mask = {
        let read_mask = request
            .read_mask
            .unwrap_or_else(|| FieldMask::from_str(READ_MASK_DEFAULT));
        read_mask.validate::<Checkpoint>().map_err(|path| {
            FieldViolation::new("read_mask")
                .with_description(format!("invalid read_mask path: {path}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?;
        FieldMaskTree::from(read_mask)
    };
    let (sequence_number, checkpoint) =
        read_stored_checkpoint(service, request.checkpoint_id, &read_mask)?;
    let response = GetCheckpointResponse::new(checkpoint);
    // The response wraps the checkpoint, so measuring it also bounds the checkpoint.
    let max_message_size = service.config.max_checkpoint_message_size();
    if prost::Message::encoded_len(&response) > max_message_size {
        return Err(checkpoint_too_large(sequence_number, max_message_size));
    }
    Ok(response)
}

/// Reads and renders the checkpoint `checkpoint_id` names (the latest one if none) with the
/// validated `read_mask`, refusing a checkpoint below the serving floor as pruned. Returns the
/// checkpoint's sequence number with the rendered checkpoint.
pub(crate) fn read_stored_checkpoint(
    service: &RpcService,
    checkpoint_id: Option<CheckpointId>,
    read_mask: &FieldMaskTree,
) -> Result<(u64, Checkpoint), RpcError> {
    // The floor never falls, so a checkpoint below it before the reads is refused without
    // reading its contents. That check is only a shortcut: the one that counts reads the floor
    // again after the reads, because pruning can delete the checkpoint or the data it needs while
    // they run, making them fail with `NotFound` or `Internal`. The checkpoint pruner raises the
    // floor in the same write as its deletes (for transaction data, through the pruned-effects
    // watermark), so checkpoint contents or transaction data a read found missing is below the
    // floor read afterwards. A checkpoint below the floor is reported as pruned whatever the reads
    // returned, also while it is still stored.
    let floor_before_reads = service.reader.get_lowest_available_checkpoint()?;
    let read = read_checkpoint(service, checkpoint_id, read_mask, floor_before_reads);
    let sequence_number = match &read {
        Ok((sequence_number, _)) => Some(*sequence_number),
        Err((sequence_number, _)) => *sequence_number,
    };

    let lowest_available_checkpoint = service.reader.get_lowest_available_checkpoint()?;
    if let Some(sequence_number) = sequence_number
        && sequence_number < lowest_available_checkpoint
    {
        return Err(below_serving_floor(lowest_available_checkpoint));
    }
    read.map_err(|(_, error)| error)
}

/// Reads the checkpoint `checkpoint_id` names (the latest one if none), returning its sequence
/// number with the rendered checkpoint. A failed read returns the sequence number when it is
/// known, from the request or from the summary found by digest, with the error. A checkpoint below
/// `floor_before_reads` is refused as pruned without reading its contents; the caller checks the
/// floor again after the reads. A lookup by digest that finds nothing cannot tell a pruned
/// checkpoint from one that never existed, and answers `NotFound` with no sequence number.
fn read_checkpoint(
    service: &RpcService,
    checkpoint_id: Option<CheckpointId>,
    read_mask: &FieldMaskTree,
    floor_before_reads: u64,
) -> Result<(u64, Checkpoint), (Option<u64>, RpcError)> {
    let store = service.reader.inner();
    let verified_summary = match checkpoint_id {
        Some(CheckpointId::SequenceNumber(s)) => match store.get_checkpoint_by_sequence_number(s) {
            Some(summary) => summary,
            None => return Err((Some(s), CheckpointNotFoundError::sequence_number(s).into())),
        },
        Some(CheckpointId::Digest(digest)) => {
            let digest = match digest.parse::<Digest>() {
                Ok(digest) => digest,
                Err(e) => {
                    let violation = FieldViolation::new("digest")
                        .with_description(format!("invalid digest: {e}"))
                        .with_reason(ErrorReason::FieldInvalid);
                    return Err((None, violation.into()));
                }
            };
            match store.get_checkpoint_by_digest(&digest.into()) {
                Some(summary) => summary,
                None => return Err((None, CheckpointNotFoundError::digest(digest).into())),
            }
        }
        _ => match store.get_latest_checkpoint() {
            Ok(summary) => summary,
            Err(error) => return Err((None, error.into())),
        },
    };
    let sequence_number = verified_summary.data().sequence_number;
    if sequence_number < floor_before_reads {
        return Err((
            Some(sequence_number),
            below_serving_floor(floor_before_reads),
        ));
    }
    render_checkpoint(service, verified_summary, read_mask)
        .map(|checkpoint| (sequence_number, checkpoint))
        .map_err(|error| (Some(sequence_number), error))
}

/// Renders the stored checkpoint `verified_summary` certifies, reading only the parts of it that
/// `read_mask` selects.
fn render_checkpoint(
    service: &RpcService,
    verified_summary: VerifiedCheckpoint,
    read_mask: &FieldMaskTree,
) -> Result<Checkpoint, RpcError> {
    let sequence_number = verified_summary.data().sequence_number;

    let latest_checkpoint = service
        .reader
        .inner()
        .get_latest_checkpoint()?
        .sequence_number;
    if sequence_number > latest_checkpoint {
        return Err(CheckpointNotFoundError::sequence_number(sequence_number).into());
    }

    let read_contents = || {
        service
            .reader
            .inner()
            .get_checkpoint_contents_by_sequence_number(sequence_number)
            .ok_or(CheckpointNotFoundError::sequence_number(sequence_number))
    };

    if !read_mask.contains(Checkpoint::TRANSACTIONS_FIELD.name)
        && !read_mask.contains(Checkpoint::OBJECTS_FIELD.name)
    {
        let contents = if read_mask.contains(Checkpoint::CONTENTS_FIELD.name) {
            Some(read_contents()?)
        } else {
            None
        };
        return Ok(render_checkpoint_header(
            verified_summary.data(),
            Some(verified_summary.auth_sig()),
            contents.as_ref(),
            read_mask,
        ));
    }

    // `get_checkpoint_data` loads every object version the checkpoint's transactions read or
    // wrote, whatever the mask. When the mask needs them, missing data on a node without object
    // version history is a replaced version that node deleted (below the lowest available
    // checkpoint, the caller reports the checkpoint as pruned instead).
    let mask_needs_object_versions = read_mask.contains(Checkpoint::OBJECTS_FIELD.name)
        || read_mask
            .subtree(Checkpoint::TRANSACTIONS_FIELD.name)
            .is_some_and(|submask| mask_requests_object_set(&submask));
    let checkpoint_data = service
        .reader
        .inner()
        .get_checkpoint_data(verified_summary, read_contents()?)
        .map_err(|error| match error.kind() {
            StorageErrorKind::Missing if mask_needs_object_versions => {
                missing_object_version_error(&service.reader, error.into())
            }
            _ => RpcError::from(error),
        })?;
    Ok(render_full_checkpoint(
        service,
        checkpoint_data.summary.data(),
        Some(checkpoint_data.summary.auth_sig()),
        &checkpoint_data.contents,
        &checkpoint_data.transactions,
        &checkpoint_data.object_set,
        read_mask,
    )?)
}

/// Renders the parts of a checkpoint's `Checkpoint` message that come from its summary,
/// `signature` and `contents`, as `read_mask` selects them. A part passed as `None` stays unset.
fn render_checkpoint_header(
    summary: &CheckpointSummary,
    signature: Option<&AuthorityStrongQuorumSignInfo>,
    contents: Option<&CheckpointContents>,
    read_mask: &FieldMaskTree,
) -> Checkpoint {
    let mut message = Checkpoint::default();
    message.merge(summary, read_mask);
    if let Some(signature) = signature
        && read_mask.contains(Checkpoint::SIGNATURE_FIELD)
    {
        message.merge(signature.clone(), read_mask);
    }
    if let Some(contents) = contents
        && read_mask.contains(Checkpoint::CONTENTS_FIELD.name)
    {
        message.merge(contents, read_mask);
    }
    message
}

/// Renders a checkpoint, as `GetCheckpoint` reads it from the store or as `SubscribeCheckpoints`
/// receives it, as the `Checkpoint` message `read_mask` selects. `signature` is the quorum
/// signature that certified the checkpoint, and `None` for a checkpoint this validator built
/// before the network certified it, whose message then carries no signature. `transactions` are
/// the checkpoint's executed transactions and `object_set` holds every object version they read
/// or wrote. Rendering stops with [`CheckpointTooLarge`] once the message is certain to exceed the
/// largest message this server sends. The caller wraps the message in a response and checks the
/// size of that response.
pub(crate) fn render_full_checkpoint(
    service: &RpcService,
    summary: &CheckpointSummary,
    signature: Option<&AuthorityStrongQuorumSignInfo>,
    contents: &CheckpointContents,
    transactions: &[sui_types::full_checkpoint_content::ExecutedTransaction],
    object_set: &sui_types::full_checkpoint_content::ObjectSet,
    read_mask: &FieldMaskTree,
) -> Result<Checkpoint, CheckpointTooLarge> {
    let sequence_number = summary.sequence_number;
    let timestamp_ms = summary.timestamp_ms;
    let max_message_size = service.config.max_checkpoint_message_size();
    let too_large = CheckpointTooLarge {
        sequence_number,
        max_message_size,
    };

    let mut message = render_checkpoint_header(summary, signature, Some(contents), read_mask);

    if let Some(submask) = read_mask
        .subtree(Checkpoint::OBJECTS_FIELD)
        .and_then(|submask| submask.subtree(ObjectSet::OBJECTS_FIELD))
    {
        // The running size leaves out each object's field tag and length prefix, so it stays
        // below the size of the finished message, and exceeding the limit is final.
        let mut size = prost::Message::encoded_len(&message);
        let mut objects = Vec::with_capacity(object_set.len());
        for object in object_set.iter() {
            let object = sui_rpc::proto::sui::rpc::v2::Object::merge_from(object, &submask);
            size += prost::Message::encoded_len(&object);
            if size > max_message_size {
                return Err(too_large);
            }
            objects.push(object);
        }
        message.objects = Some(ObjectSet::default().with_objects(objects));
    }

    if let Some(submask) = read_mask.subtree(Checkpoint::TRANSACTIONS_FIELD.name) {
        // Share a single JSON-rendering budget across every event in every transaction in the
        // checkpoint. Without this, an unauthenticated request with a permissive `read_mask`
        // multiplies one input checkpoint into thousands of per-event renders, each with its own
        // `max_json_move_value_size` budget.
        let mut json_budget = service.config.max_json_move_value_response_size();
        let render_context = RenderContext::new(&service.reader, Some(object_set));
        // Stop rendering once the message is certain to exceed the limit, so an oversized
        // checkpoint is refused before its whole message is built.
        let mut size = prost::Message::encoded_len(&message);
        let mut rendered_transactions = Vec::with_capacity(transactions.len());
        for (index, t) in transactions.iter().enumerate() {
            let balance_changes = if submask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD) {
                derive_balance_changes_2(&t.effects, object_set)
                    .into_iter()
                    .map(Into::into)
                    .collect()
            } else {
                Vec::new()
            };
            let mut transaction = ExecutedTransaction::merge_from(t, &submask);
            transaction.checkpoint = submask
                .contains(ExecutedTransaction::CHECKPOINT_FIELD)
                .then_some(sequence_number);
            transaction.timestamp = submask
                .contains(ExecutedTransaction::TIMESTAMP_FIELD)
                .then(|| sui_rpc::proto::timestamp_ms_to_proto(timestamp_ms));
            transaction.transaction_index = submask
                .contains(ExecutedTransaction::TRANSACTION_INDEX_FIELD)
                .then_some(index as u64);
            transaction.balance_changes = balance_changes;
            service.annotate_checkpoint_transaction(
                &mut transaction,
                t,
                object_set,
                &submask,
                &mut json_budget,
                &render_context,
            );
            size += prost::Message::encoded_len(&transaction);
            if size > max_message_size {
                return Err(too_large);
            }
            rendered_transactions.push(transaction);
        }
        message.transactions = rendered_transactions;
    }
    Ok(message)
}

/// A checkpoint whose message, rendered for a read mask, is larger than `max_message_size`, the
/// largest message this server sends. It converts into the [`checkpoint_too_large`] error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CheckpointTooLarge {
    pub(crate) sequence_number: u64,
    pub(crate) max_message_size: usize,
}

impl From<CheckpointTooLarge> for RpcError {
    fn from(too_large: CheckpointTooLarge) -> Self {
        checkpoint_too_large(too_large.sequence_number, too_large.max_message_size)
    }
}

/// The error for a checkpoint whose message, rendered for the request's read mask, is larger
/// than `max_message_size`, the largest message this server sends: `ResourceExhausted` with a
/// `RESPONSE_TOO_LARGE` [`ErrorInfo`]. A checkpoint's size never changes, so the same request
/// fails the same way; the client reads the checkpoint in parts, or with a narrower mask.
///
/// [`ErrorInfo`]: sui_rpc::proto::google::rpc::ErrorInfo
pub(crate) fn checkpoint_too_large(sequence_number: u64, max_message_size: usize) -> RpcError {
    let error_info = ledger_error_info(
        ErrorReason::ResponseTooLarge,
        [
            ("checkpoint", sequence_number.to_string()),
            ("maxMessageBytes", max_message_size.to_string()),
        ],
    );
    RpcError::new(
        tonic::Code::ResourceExhausted,
        format!(
            "checkpoint {sequence_number} is larger than the {max_message_size} byte message \
             limit; read it with sui.rpc.v2beta GetCheckpointParts, or narrow read_mask"
        ),
    )
    .with_details(ErrorDetails::new().with_error_info(error_info))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger_history::query_options::assert_below_serving_floor_error;
    use crate::reader::assert_version_not_retained;
    use crate::stub_store::StubStore;

    fn request(checkpoint_id: CheckpointId) -> GetCheckpointRequest {
        let mut request = GetCheckpointRequest::default();
        request.checkpoint_id = Some(checkpoint_id);
        request
    }

    fn request_with_mask(sequence_number: u64, read_mask: &str) -> GetCheckpointRequest {
        let mut request = request(CheckpointId::SequenceNumber(sequence_number));
        request.read_mask = Some(FieldMask::from_str(read_mask));
        request
    }

    fn code(error: RpcError) -> i32 {
        error.into_status_proto().code
    }

    /// A stored checkpoint below the floor is refused as pruned, by sequence number and by
    /// digest alike; the one at the floor is served.
    #[test]
    fn stored_checkpoint_below_the_floor_is_pruned() {
        let checkpoints = StubStore::two_checkpoints();
        let digests = checkpoints
            .iter()
            .map(|checkpoint| checkpoint.summary.digest().to_string())
            .collect::<Vec<_>>();
        let service = StubStore {
            lowest_available_checkpoint: 1,
            ..StubStore::with_checkpoints(checkpoints)
        }
        .into_service();

        assert_below_serving_floor_error(
            get_checkpoint(&service, request(CheckpointId::SequenceNumber(0))).unwrap_err(),
            1,
        );
        assert_below_serving_floor_error(
            get_checkpoint(&service, request(CheckpointId::Digest(digests[0].clone())))
                .unwrap_err(),
            1,
        );
        let served = get_checkpoint(&service, request(CheckpointId::Digest(digests[1].clone())))
            .unwrap()
            .checkpoint
            .unwrap();
        assert_eq!(served.sequence_number, Some(1));
    }

    /// On a node without object version history whose object versions are gone, a checkpoint
    /// read whose mask needs them is refused as not retained, one whose mask needs none keeps
    /// the read's `NotFound`, and a checkpoint below the floor is refused as pruned whatever the
    /// mask.
    #[test]
    fn missing_object_versions_are_refused_only_when_the_mask_needs_them() {
        let service = StubStore {
            objects: Vec::new(),
            lowest_available_checkpoint: 1,
            retains_object_version_history: false,
            ..StubStore::with_checkpoints(StubStore::two_checkpoints())
        }
        .into_service();

        assert_version_not_retained(
            get_checkpoint(&service, request_with_mask(1, "objects")).unwrap_err(),
        );
        assert_version_not_retained(
            get_checkpoint(&service, request_with_mask(1, "transactions.effects")).unwrap_err(),
        );
        let error =
            get_checkpoint(&service, request_with_mask(1, "transactions.digest")).unwrap_err();
        assert_eq!(code(error), tonic::Code::NotFound as i32);
        assert_below_serving_floor_error(
            get_checkpoint(&service, request_with_mask(0, "objects")).unwrap_err(),
            1,
        );
    }

    /// Pruning that passes a checkpoint while its data is read makes the read fail; the floor,
    /// read after the reads, reports the checkpoint as pruned.
    #[test]
    fn checkpoint_pruned_during_the_read_is_below_the_floor() {
        let service = StubStore {
            objects: Vec::new(),
            pruned_to_during_reads: Some(1),
            ..StubStore::with_checkpoints(StubStore::two_checkpoints())
        }
        .into_service();

        assert_below_serving_floor_error(
            get_checkpoint(&service, request_with_mask(0, "objects")).unwrap_err(),
            1,
        );
    }

    /// A sequence number below the lowest available checkpoint is refused as pruned; at the floor
    /// a checkpoint the node does not have is `NotFound`, and so is a digest the node cannot find,
    /// since it cannot tell a pruned digest from one that never existed.
    #[test]
    fn missing_checkpoint_below_the_floor_is_pruned() {
        let service = StubStore {
            lowest_available_checkpoint: 10,
            ..StubStore::new()
        }
        .into_service();

        let error = get_checkpoint(&service, request(CheckpointId::SequenceNumber(9))).unwrap_err();
        assert_below_serving_floor_error(error, 10);

        let error =
            get_checkpoint(&service, request(CheckpointId::SequenceNumber(10))).unwrap_err();
        assert_eq!(code(error), tonic::Code::NotFound as i32);

        let digest = Digest::new([1; 32]).to_string();
        let error = get_checkpoint(&service, request(CheckpointId::Digest(digest))).unwrap_err();
        assert_eq!(code(error), tonic::Code::NotFound as i32);
    }
}
