// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Splits checkpoints into the bounded-size `CheckpointPart`s that the `sui.rpc.v2beta`
//! checkpoint parts streams send.
//!
//! A part fills with whole transactions, in checkpoint order, until the next one would take it
//! past the target size; that transaction starts the next part. A transaction that does not fit
//! in a part of its own spills: its part carries it with as many of its events, and then its
//! objects, as fit, and continuation parts carry the rest, all of its events before any of its
//! objects. Every continuation part carries at least one event or object, so a stream always
//! advances.
//!
//! Parts are rendered one at a time from a [`TransactionSource`]: a checkpoint held in memory, or
//! one read from the store a few transactions at a time, so building a part never holds more of
//! a stored checkpoint than its contents and the transactions the part needs.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ops::Range;

use mysten_common::ZipDebugEqIteratorExt;
use prost::Message as _;
use prost_types::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::MessageField;
use sui_rpc::field::MessageFields;
use sui_rpc::merge::Merge;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::CheckpointSummary as ProtoCheckpointSummary;
use sui_rpc::proto::sui::rpc::v2::CheckpointedTransactionInfo;
use sui_rpc::proto::sui::rpc::v2::Event as ProtoEvent;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction as ProtoExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::Object as ProtoObject;
use sui_rpc::proto::sui::rpc::v2::ObjectSet as ProtoObjectSet;
use sui_rpc::proto::sui::rpc::v2::TransactionEvents as ProtoTransactionEvents;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc::proto::sui::rpc::v2beta::CheckpointContentsPart;
use sui_rpc::proto::sui::rpc::v2beta::CheckpointPart;
use sui_types::balance_change::derive_balance_changes_2;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::full_checkpoint_content::ExecutedTransaction;
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::message_envelope::Message as _;
use sui_types::messages_checkpoint::CheckpointContents;
use sui_types::messages_checkpoint::CheckpointContentsView;
use sui_types::messages_checkpoint::CheckpointSummary;
use sui_types::messages_checkpoint::VerifiedCheckpoint;
use sui_types::object::Object;
use sui_types::rpc_proto_conversions::CheckpointedTransactionInfoRenderer;
use sui_types::storage::ObjectKey;

use crate::ErrorReason;
use crate::RpcError;
use crate::RpcService;
use crate::error::CheckpointNotFoundError;
use crate::grpc::v2::ledger_service::object_set::missing_object_version_error;
use crate::grpc::v2::render::RenderContext;
use crate::ledger_history::cursor::CursorKind;
use crate::ledger_history::cursor::CursorToken;
use crate::ledger_history::cursor::PartCursor;
use crate::ledger_history::cursor::PartPosition;
use crate::ledger_history::cursor::Position;
use crate::ledger_history::cursor::ResumePoint;
use crate::ledger_history::cursor::ResumeToken;
use crate::ledger_history::query_options::Ordering;
use crate::ledger_history::query_options::QueryOptions;
use crate::ledger_history::query_options::below_serving_floor;
use crate::ledger_history::watermark::boundary_cursor_cp;
use crate::ledger_history::watermark::boundary_watermark;
use crate::ledger_history::watermark::item_watermark;
use crate::ledger_history::watermark::merge_covered_checkpoint_bound;
use crate::read_mask_defaults;

/// Transactions a stored checkpoint reads at once, without their events, when a part starts
/// transactions. A part that continues one transaction's events or objects reads only that one.
const READ_AHEAD_TRANSACTIONS: u64 = 32;

/// Objects a stored checkpoint reads at once when it sends a transaction's objects without the
/// transaction's whole object set at hand.
pub(crate) const OBJECT_READ_BATCH: usize = 16;

/// A validated `CheckpointPart` read mask, split into what each piece of a part renders.
pub(crate) struct PartsReadMask {
    mask: FieldMaskTree,
    /// The `transactions` mask without `events`, which parts render themselves.
    transaction: Option<FieldMaskTree>,
    /// What `transactions.events` selects.
    events: Option<EventsMask>,
    /// The `contents` mask.
    contents: Option<FieldMaskTree>,
    /// Renders `contents.transactions` entries.
    contents_entries: Option<CheckpointedTransactionInfoRenderer>,
    /// The `objects.objects` mask.
    objects: Option<FieldMaskTree>,
    /// Whether rendering a transaction needs its object set: for its balance changes, or the
    /// object types in its effects.
    transaction_needs_objects: bool,
}

struct EventsMask {
    digest: bool,
    /// The `transactions.events.events` mask.
    events: Option<FieldMaskTree>,
}

/// Validates a request's `CheckpointPart` read mask, defaulting to `sequence_number,digest`.
/// Parts never carry `transactions.events.bcs`, so a mask that names it is invalid, while masks
/// that reach it through a parent path omit it.
pub(crate) fn validate_parts_read_mask(
    read_mask: Option<FieldMask>,
) -> Result<PartsReadMask, RpcError> {
    if let Some(path) = read_mask
        .iter()
        .flat_map(|mask| mask.paths.iter())
        .find(|path| names_transaction_events_bcs(path))
    {
        return Err(FieldViolation::new("read_mask")
            .with_description(format!(
                "invalid read_mask path: {path}; checkpoint parts never carry \
                 transactions.events.bcs, request transactions.events.events instead"
            ))
            .with_reason(ErrorReason::FieldInvalid)
            .into());
    }
    let mask = read_mask_defaults::validate_read_mask::<CheckpointPart>(
        read_mask,
        read_mask_defaults::CHECKPOINT,
    )?;
    Ok(PartsReadMask::new(mask))
}

fn names_transaction_events_bcs(path: &str) -> bool {
    path.strip_prefix("transactions.events.bcs")
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

impl PartsReadMask {
    fn new(mask: FieldMaskTree) -> Self {
        let transactions = mask.subtree(CheckpointPart::TRANSACTIONS_FIELD);
        let events = transactions
            .as_ref()
            .and_then(|transactions| transactions.subtree(ProtoExecutedTransaction::EVENTS_FIELD))
            .map(|events| EventsMask {
                digest: events.contains(ProtoTransactionEvents::DIGEST_FIELD),
                events: events.subtree(ProtoTransactionEvents::EVENTS_FIELD),
            });
        let transaction = transactions.as_ref().map(|transactions| {
            without_field(
                transactions,
                ProtoExecutedTransaction::FIELDS,
                ProtoExecutedTransaction::EVENTS_FIELD,
            )
        });
        let transaction_needs_objects = transaction.as_ref().is_some_and(|transaction| {
            transaction.contains(ProtoExecutedTransaction::BALANCE_CHANGES_FIELD)
                || transaction.contains(ProtoExecutedTransaction::EFFECTS_FIELD)
        });
        let contents = mask.subtree(CheckpointPart::CONTENTS_FIELD);
        let contents_entries = contents
            .as_ref()
            .and_then(|contents| contents.subtree(CheckpointContentsPart::TRANSACTIONS_FIELD))
            .map(CheckpointedTransactionInfoRenderer::new);
        let objects = mask
            .subtree(CheckpointPart::OBJECTS_FIELD)
            .and_then(|objects| objects.subtree(ProtoObjectSet::OBJECTS_FIELD));
        Self {
            mask,
            transaction,
            events,
            contents,
            contents_entries,
            objects,
            transaction_needs_objects,
        }
    }

    /// Whether parts split the checkpoint by transaction. A mask that selects none of
    /// `transactions`, `contents.transactions` and `objects` sends every checkpoint in one part.
    fn splits_transactions(&self) -> bool {
        self.transaction.is_some() || self.contents_entries.is_some() || self.objects.is_some()
    }

    /// Whether parts read each transaction's data, beyond its checkpoint contents entry.
    fn reads_transactions(&self) -> bool {
        self.transaction.is_some() || self.objects.is_some()
    }

    fn event_messages(&self) -> Option<&FieldMaskTree> {
        self.events.as_ref()?.events.as_ref()
    }

    /// The `resolution` label of a request's metrics: the most expensive data the mask reads.
    pub(crate) fn resolution(&self) -> &'static str {
        if self.objects.is_some() {
            "objects"
        } else if self.splits_transactions() {
            "transactions"
        } else {
            "summary"
        }
    }
}

/// `mask`, a mask over a message with fields `fields`, without `excluded`.
fn without_field(
    mask: &FieldMaskTree,
    fields: &[&MessageField],
    excluded: &MessageField,
) -> FieldMaskTree {
    let mut kept = FieldMaskTree::default();
    for field in fields.iter().filter(|field| field.name != excluded.name) {
        let Some(submask) = mask.subtree(field.name) else {
            continue;
        };
        let paths = submask.to_field_mask().paths;
        if paths.is_empty() {
            kept.add_field_path(field.name);
        }
        for path in paths {
            kept.add_field_path(&format!("{}.{path}", field.name));
        }
    }
    kept
}

/// The whole-checkpoint data a part renders from.
pub(crate) struct CheckpointData<'a> {
    pub(crate) summary: &'a CheckpointSummary,
    /// `None` for a checkpoint a validator built locally, which no quorum has signed yet.
    pub(crate) signature: Option<&'a AuthorityStrongQuorumSignInfo>,
    pub(crate) contents: &'a CheckpointContents,
}

impl CheckpointData<'_> {
    fn total_transactions(&self) -> u64 {
        self.contents.size() as u64
    }
}

/// Where parts get a checkpoint's transactions.
pub(crate) enum TransactionSource<'a> {
    /// A checkpoint held in memory, with every transaction and object it uses.
    Loaded {
        transactions: &'a [ExecutedTransaction],
        object_set: &'a ObjectSet,
    },
    /// A checkpoint read from the store as its parts are rendered.
    Stored(&'a mut TransactionCache),
}

/// The transactions of a stored checkpoint read so far, kept between the parts of one stream.
#[derive(Default)]
pub(crate) struct TransactionCache {
    /// Transactions by checkpoint-local index, from the one returned last, which keeps the events
    /// a part read for it, to those read ahead without their events.
    read_ahead: VecDeque<(u64, ExecutedTransaction)>,
    /// Bytes read from the store that no rendered part has reported yet.
    bytes_read: usize,
}

impl<'a> TransactionSource<'a> {
    /// The transaction at checkpoint-local `index` of the checkpoint with `contents`. A stored
    /// transaction carries its events only when `read_events` is set, and a stored checkpoint
    /// reads the transactions after it too when `read_ahead` is set.
    fn transaction(
        &mut self,
        service: &RpcService,
        contents: &CheckpointContents,
        index: u64,
        read_events: bool,
        read_ahead: bool,
    ) -> Result<&ExecutedTransaction, RpcError> {
        match self {
            Self::Loaded { transactions, .. } => usize::try_from(index)
                .ok()
                .and_then(|index| transactions.get(index))
                .ok_or_else(|| {
                    RpcError::new(
                        tonic::Code::Internal,
                        format!("checkpoint has no transaction at index {index}"),
                    )
                }),
            Self::Stored(cache) => cache.read(service, contents, index, read_events, read_ahead),
        }
    }

    /// The object set that type layouts resolve against before the store, when the source has
    /// one for the whole checkpoint.
    fn overlay(&self) -> Option<&'a ObjectSet> {
        match self {
            Self::Loaded { object_set, .. } => Some(*object_set),
            Self::Stored(_) => None,
        }
    }

    /// The bytes the source read from the store since the last `take_bytes_read`. A checkpoint
    /// held in memory reads none.
    fn bytes_read(&self) -> usize {
        match self {
            Self::Loaded { .. } => 0,
            Self::Stored(cache) => cache.bytes_read,
        }
    }

    /// Takes the bytes the source read from the store since the last call.
    fn take_bytes_read(&mut self) -> usize {
        let bytes_read = self.bytes_read();
        if let Self::Stored(cache) = self {
            cache.bytes_read = 0;
        }
        bytes_read
    }
}

/// The BCS size of `value`, which approximates the bytes the store keeps for it.
fn stored_size(value: &impl serde::Serialize) -> Result<usize, RpcError> {
    bcs::serialized_size(value).map_err(|error| {
        RpcError::new(
            tonic::Code::Internal,
            format!("unable to measure a stored value: {error}"),
        )
    })
}

/// The bytes the store keeps for `transaction`, without its events.
fn stored_transaction_size(transaction: &ExecutedTransaction) -> Result<usize, RpcError> {
    Ok(stored_size(&transaction.transaction)?
        + stored_size(&transaction.signatures)?
        + stored_size(&transaction.effects)?
        + stored_size(&transaction.unchanged_loaded_runtime_objects)?)
}

/// Reads the objects `keys` names. A missing object is a replaced version this node does not
/// keep, or one pruning removed; the caller classifies the latter.
fn read_objects(service: &RpcService, keys: &[ObjectKey]) -> Result<Vec<Object>, RpcError> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    service
        .reader
        .inner()
        .multi_get_objects_by_key(keys)
        .into_iter()
        .zip_debug_eq(keys)
        .map(|(object, key)| {
            object.ok_or_else(|| {
                missing_object_version_error(
                    &service.reader,
                    RpcError::new(
                        tonic::Code::Internal,
                        format!("unable to load object {key:?}"),
                    ),
                )
            })
        })
        .collect()
}

impl TransactionCache {
    /// The transaction at checkpoint-local `index`, with its events when `read_events` is set,
    /// read with the transactions after it when `read_ahead` is set. Transactions before `index`
    /// are dropped, since a stream reads a checkpoint in order.
    fn read(
        &mut self,
        service: &RpcService,
        contents: &CheckpointContents,
        index: u64,
        read_events: bool,
        read_ahead: bool,
    ) -> Result<&ExecutedTransaction, RpcError> {
        while self
            .read_ahead
            .front()
            .is_some_and(|(read, _)| *read < index)
        {
            self.read_ahead.pop_front();
        }
        if self
            .read_ahead
            .front()
            .is_none_or(|(read, _)| *read != index)
        {
            let count = if read_ahead {
                READ_AHEAD_TRANSACTIONS
            } else {
                1
            };
            let end = index.saturating_add(count).min(contents.size() as u64);
            self.read_ahead = read_transactions(service, contents, index..end)?;
            for (_, transaction) in &self.read_ahead {
                self.bytes_read += stored_transaction_size(transaction)?;
            }
        }
        let Some((_, transaction)) = self.read_ahead.front_mut() else {
            return Err(RpcError::new(
                tonic::Code::Internal,
                format!("checkpoint contents have no transaction at index {index}"),
            ));
        };
        if read_events
            && transaction.events.is_none()
            && transaction.effects.events_digest().is_some()
        {
            let digest = transaction.effects.transaction_digest();
            let events = service.reader.inner().get_events(digest).ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!("missing events of transaction {digest}"),
                )
            })?;
            self.bytes_read += stored_size(&events)?;
            transaction.events = Some(events);
        }
        Ok(transaction)
    }
}

/// Reads the transactions at checkpoint-local indices `range`, without their events, which can be
/// large and which [`TransactionCache::read`] reads one transaction at a time.
fn read_transactions(
    service: &RpcService,
    contents: &CheckpointContents,
    range: std::ops::Range<u64>,
) -> Result<VecDeque<(u64, ExecutedTransaction)>, RpcError> {
    let view = contents.inner();
    let digests = range
        .clone()
        .map(|index| {
            view.get_digests(index as usize)
                .map(|digests| digests.transaction)
                .ok_or_else(|| {
                    RpcError::new(
                        tonic::Code::Internal,
                        format!("checkpoint contents have no transaction at index {index}"),
                    )
                })
        })
        .collect::<Result<Vec<TransactionDigest>, _>>()?;
    let store = service.reader.inner();
    let transactions = store.multi_get_transactions(&digests);
    let effects = store.multi_get_transaction_effects(&digests);
    let unchanged_loaded_runtime_objects =
        store.multi_get_unchanged_loaded_runtime_objects(&digests);
    range
        .zip_debug_eq(digests.iter())
        .zip_debug_eq(transactions)
        .zip_debug_eq(effects)
        .zip_debug_eq(unchanged_loaded_runtime_objects)
        .map(
            |((((index, digest), transaction), effects), unchanged_loaded_runtime_objects)| {
                let missing = |what: &str| {
                    RpcError::new(
                        tonic::Code::Internal,
                        format!("missing {what} of transaction {digest}"),
                    )
                };
                let transaction = transaction.ok_or_else(|| missing("data"))?;
                let effects = effects.ok_or_else(|| missing("effects"))?;
                Ok((
                    index,
                    ExecutedTransaction {
                        transaction: transaction.transaction_data().clone(),
                        signatures: transaction.tx_signatures().to_vec(),
                        effects,
                        events: None,
                        unchanged_loaded_runtime_objects: unchanged_loaded_runtime_objects
                            .unwrap_or_default(),
                    },
                ))
            },
        )
        .collect()
}

/// A stream's progress through one checkpoint.
pub(crate) struct PartProgress {
    /// The next part to render.
    cursor: PartCursor,
    /// What remains of the checkpoint's JSON rendering budget, which every part of the
    /// checkpoint this stream sends draws from.
    json_budget: usize,
}

impl PartProgress {
    pub(crate) fn new(service: &RpcService, cursor: PartCursor) -> Self {
        Self {
            cursor,
            json_budget: service.config.max_json_move_value_response_size(),
        }
    }
}

/// One rendered part.
pub(crate) struct RenderedPart {
    pub(crate) part: CheckpointPart,
    /// Where the next part starts, `None` after the checkpoint's last part.
    pub(crate) next: Option<PartCursor>,
    /// Bytes read from the store since the stream's previous part, which a request's read
    /// budget counts. The first part a stream renders of a stored checkpoint also counts the
    /// checkpoint's contents.
    pub(crate) store_bytes_read: usize,
}

impl RenderedPart {
    pub(crate) fn is_last(&self) -> bool {
        self.next.is_none()
    }
}

/// Checks that `position`, from a request's `resume_token` partway through checkpoint
/// `sequence_number`, names a point a stream with this read mask can have left off at, without
/// reading the checkpoint.
pub(crate) fn check_part_cursor_mask(
    mask: &PartsReadMask,
    sequence_number: u64,
    position: PartPosition,
) -> Result<(), RpcError> {
    let invalid = |reason: &str| {
        invalid_resume_token(format_args!("{reason} of checkpoint {sequence_number}"))
    };
    if !mask.splits_transactions() {
        return Err(invalid(
            "resumes partway through a checkpoint whose read_mask selects none of transactions, \
             contents.transactions and objects, which sends one part",
        ));
    }
    match position {
        PartPosition::Transaction { .. } => Ok(()),
        PartPosition::Events { .. } if mask.event_messages().is_none() => Err(invalid(
            "continues the events of a transaction, but read_mask selects no \
             transactions.events.events",
        )),
        PartPosition::Objects { .. } if mask.objects.is_none() => Err(invalid(
            "continues the objects of a transaction, but read_mask selects no objects",
        )),
        PartPosition::Events { .. } | PartPosition::Objects { .. } => Ok(()),
    }
}

/// Checks that `cursor`, from a request's `resume_token`, names a point partway through
/// `checkpoint`. The request handler has already checked the cursor against the read mask with
/// `check_part_cursor_mask`.
fn check_part_cursor(
    service: &RpcService,
    checkpoint: &CheckpointData<'_>,
    cache: &mut TransactionCache,
    cursor: PartCursor,
) -> Result<(), RpcError> {
    if cursor.is_start() {
        return Ok(());
    }
    let sequence_number = checkpoint.summary.sequence_number;
    let invalid = |reason: &str| {
        invalid_resume_token(format_args!("{reason} of checkpoint {sequence_number}"))
    };
    let transaction_index = cursor.position.transaction_index();
    if transaction_index >= checkpoint.total_transactions() {
        return Err(invalid("resumes past the last transaction"));
    }
    match cursor.position {
        PartPosition::Transaction { .. } => {}
        PartPosition::Events {
            transaction_index,
            next_event_index,
        } => {
            let transaction =
                cache.read(service, checkpoint.contents, transaction_index, true, false)?;
            let event_count = transaction
                .events
                .as_ref()
                .map_or(0, |events| events.data.len());
            if next_event_index as usize >= event_count {
                return Err(invalid("continues past the last event of a transaction"));
            }
        }
        PartPosition::Objects {
            transaction_index,
            next_object_index,
        } => {
            let transaction = cache.read(
                service,
                checkpoint.contents,
                transaction_index,
                false,
                false,
            )?;
            if next_object_index as usize >= transaction_object_keys(transaction).len() {
                return Err(invalid("continues past the last object of a transaction"));
            }
        }
    }
    Ok(())
}

/// The keys of the objects a transaction reads or writes, in (`object_id`, `version`) order.
fn transaction_object_keys(transaction: &ExecutedTransaction) -> Vec<ObjectKey> {
    sui_types::storage::get_transaction_object_set(
        &transaction.transaction,
        &transaction.effects,
        &transaction.unchanged_loaded_runtime_objects,
    )
    .into_iter()
    .collect()
}

/// The encoded length of a message field holding `len` bytes, with field number below 16.
fn field_len(len: usize) -> usize {
    1 + prost::length_delimiter_len(len) + len
}

/// Renders the part `progress.cursor` names, and moves `progress` to the next one. Once the part
/// has read `read_budget` bytes from the store, it ends after the transaction it is rendering.
pub(crate) fn render_part(
    service: &RpcService,
    mask: &PartsReadMask,
    checkpoint: &CheckpointData<'_>,
    transactions: &mut TransactionSource<'_>,
    progress: &mut PartProgress,
    read_budget: usize,
) -> Result<RenderedPart, RpcError> {
    let cursor = progress.cursor;
    let mut writer = PartWriter::new(service, mask, checkpoint, cursor.next_part_index);
    let next = if !mask.splits_transactions() {
        None
    } else {
        match cursor.position {
            PartPosition::Transaction { index } => writer.fill_transactions(
                transactions,
                &mut progress.json_budget,
                index,
                read_budget,
            )?,
            continuation => writer.continue_transaction(
                transactions,
                &mut progress.json_budget,
                continuation,
                read_budget,
            )?,
        }
    };
    let next = match next {
        Some(position) => {
            // Every resume token must decode, and a token's next part index is below `u32::MAX`.
            // Only a token that starts near the limit reaches it.
            let next_part_index = cursor
                .next_part_index
                .checked_add(1)
                .filter(|index| *index < u32::MAX)
                .ok_or_else(|| {
                    invalid_resume_token(format_args!(
                        "leaves checkpoint {} more parts than part indices",
                        checkpoint.summary.sequence_number
                    ))
                })?;
            Some(PartCursor {
                next_part_index,
                position,
            })
        }
        None => None,
    };
    if let Some(next) = next {
        progress.cursor = next;
    }
    let store_bytes_read = transactions.take_bytes_read() + writer.objects_bytes_read.get();
    Ok(RenderedPart {
        part: writer.finish(next.map(|next| next.position)),
        next,
        store_bytes_read,
    })
}

/// A part being filled.
struct PartWriter<'r> {
    service: &'r RpcService,
    mask: &'r PartsReadMask,
    checkpoint: &'r CheckpointData<'r>,
    target_size: usize,
    part: CheckpointPart,
    /// The encoded size of the part so far, approximately.
    size: usize,
    /// The part's objects, in (`object_id`, `version`) order, each once.
    objects: BTreeMap<ObjectKey, ProtoObject>,
    /// Bytes of the objects the part read from the store.
    objects_bytes_read: Cell<usize>,
}

/// One transaction's share of a part: its contents entry, its message with the events that fit,
/// and its objects that the part does not already carry.
struct TransactionUnit {
    entry: Option<CheckpointedTransactionInfo>,
    transaction: Option<ProtoExecutedTransaction>,
    events: Vec<ProtoEvent>,
    objects: Vec<(ObjectKey, ProtoObject)>,
    size: usize,
}

impl<'r> PartWriter<'r> {
    fn new(
        service: &'r RpcService,
        mask: &'r PartsReadMask,
        checkpoint: &'r CheckpointData<'r>,
        part_index: u32,
    ) -> Self {
        let mut part = CheckpointPart::default();
        part.sequence_number = Some(checkpoint.summary.sequence_number);
        part.part_index = Some(part_index);
        if part_index == 0 {
            merge_checkpoint_fields(&mut part, mask, checkpoint);
        }
        let size = part.encoded_len();
        Self {
            service,
            mask,
            checkpoint,
            target_size: service.config.checkpoint_part_target_size(),
            part,
            size,
            objects: BTreeMap::new(),
            objects_bytes_read: Cell::new(0),
        }
    }

    fn fits(&self, size: usize) -> bool {
        self.size + size <= self.target_size
    }

    fn after_transaction(&self, transaction_index: u64) -> Option<PartPosition> {
        let index = transaction_index + 1;
        (index < self.checkpoint.total_transactions())
            .then_some(PartPosition::Transaction { index })
    }

    /// Whether the part carries any transaction's entry, message or objects yet.
    fn is_empty(&self) -> bool {
        self.part.transactions.is_empty()
            && self
                .part
                .contents
                .as_ref()
                .is_none_or(|contents| contents.transactions.is_empty())
            && self.objects.is_empty()
    }

    /// Fills the part with transactions from `first`, and returns where the next part starts. The
    /// part ends after a transaction that brings its store reads to `read_budget`, so a narrow
    /// read mask cannot read a whole checkpoint into one part.
    fn fill_transactions(
        &mut self,
        transactions: &mut TransactionSource<'_>,
        json_budget: &mut usize,
        first: u64,
        read_budget: usize,
    ) -> Result<Option<PartPosition>, RpcError> {
        let total = self.checkpoint.total_transactions();
        for index in first..total {
            // A transaction alone in a part that carries nothing else may spill; any other that
            // does not fit starts the next part.
            let alone = self.is_empty();
            let budget_before = *json_budget;
            let (unit, stopped_at) = self.render_transaction(
                transactions,
                json_budget,
                PartPosition::Transaction { index },
                alone,
                read_budget,
            )?;
            match stopped_at {
                None => {
                    self.accept(index, unit);
                    // The next transaction would not fit in a full part, so the part ends here
                    // rather than read it. A part that has read the request's remaining budget
                    // also ends here.
                    let full = self.size >= self.target_size;
                    if full
                        || transactions.bytes_read() + self.objects_bytes_read.get() >= read_budget
                    {
                        return Ok(self.after_transaction(index));
                    }
                }
                Some(position) if alone => {
                    self.accept(index, unit);
                    return Ok(Some(position));
                }
                Some(_) => {
                    // The next part renders this transaction again, drawing on the budget again.
                    *json_budget = budget_before;
                    return Ok(Some(PartPosition::Transaction { index }));
                }
            }
        }
        Ok(None)
    }

    /// Fills a continuation part with the rest of the transaction a part spilled, from
    /// `position`, and returns where the next part starts.
    fn continue_transaction(
        &mut self,
        transactions: &mut TransactionSource<'_>,
        json_budget: &mut usize,
        position: PartPosition,
        read_budget: usize,
    ) -> Result<Option<PartPosition>, RpcError> {
        let index = position.transaction_index();
        let (unit, stopped_at) =
            self.render_transaction(transactions, json_budget, position, true, read_budget)?;
        self.accept(index, unit);
        Ok(stopped_at.or_else(|| self.after_transaction(index)))
    }

    /// Reads the objects `keys` names from the store, and counts their bytes.
    fn read_objects(&self, keys: &[ObjectKey]) -> Result<Vec<Object>, RpcError> {
        let objects = read_objects(self.service, keys)?;
        let mut bytes = 0;
        for object in &objects {
            bytes += stored_size(object)?;
        }
        self.objects_bytes_read
            .set(self.objects_bytes_read.get() + bytes);
        Ok(objects)
    }

    /// Renders the transaction `position` names as far as the part has room for it, and returns
    /// where it stopped, `None` when the rest of it fits. A part that starts the transaction
    /// carries its contents entry and message, then its events and objects; a continuation part
    /// carries the rest of its events from `position`, then its objects. A transaction `alone` in
    /// its part keeps its message whatever its size, and at least one event or object when the
    /// part carries nothing else of it. Objects also stop once the part has read `read_budget`
    /// bytes from the store.
    fn render_transaction(
        &self,
        transactions: &mut TransactionSource<'_>,
        json_budget: &mut usize,
        position: PartPosition,
        alone: bool,
        read_budget: usize,
    ) -> Result<(TransactionUnit, Option<PartPosition>), RpcError> {
        let index = position.transaction_index();
        let (starts_transaction, first_event, first_object) = match position {
            PartPosition::Transaction { .. } => (true, Some(0), 0),
            PartPosition::Events {
                next_event_index, ..
            } => (false, Some(next_event_index as usize), 0),
            PartPosition::Objects {
                next_object_index, ..
            } => (false, None, next_object_index as usize),
        };
        let mut unit = TransactionUnit {
            entry: None,
            transaction: None,
            events: Vec::new(),
            objects: Vec::new(),
            size: 0,
        };
        if starts_transaction && let Some(renderer) = &self.mask.contents_entries {
            let entry = render_contents_entry(renderer, &self.checkpoint.contents.inner(), index);
            unit.size += field_len(entry.encoded_len());
            unit.entry = Some(entry);
        }
        // A continuation part's mask selects events or objects, so only a part that starts the
        // transaction gets here.
        if !self.mask.reads_transactions() {
            let stopped_at =
                (!alone && !self.fits(unit.size)).then_some(PartPosition::Transaction { index });
            return Ok((unit, stopped_at));
        }

        let read_events = first_event.is_some() && self.mask.event_messages().is_some();
        let overlay = transactions.overlay();
        let transaction = transactions.transaction(
            self.service,
            self.checkpoint.contents,
            index,
            read_events,
            starts_transaction,
        )?;
        let needs_object_set = starts_transaction && self.mask.transaction_needs_objects;
        let keys = if self.mask.objects.is_some() || needs_object_set {
            transaction_object_keys(transaction)
        } else {
            Vec::new()
        };
        // A checkpoint held in memory carries every object its transactions use. A stored
        // checkpoint reads a transaction's objects when its message needs them, and otherwise
        // reads the objects a part sends as it sends them.
        let object_set = match overlay {
            Some(overlay) => Some(Cow::Borrowed(overlay)),
            None if needs_object_set => {
                let mut object_set = ObjectSet::default();
                for object in self.read_objects(&keys)? {
                    object_set.insert(object);
                }
                Some(Cow::Owned(object_set))
            }
            None => None,
        };
        if starts_transaction && let Some(transaction_mask) = &self.mask.transaction {
            let message = self.render_transaction_message(
                transaction,
                transaction_mask,
                index,
                object_set.as_deref(),
            );
            unit.size += field_len(message.encoded_len());
            unit.transaction = Some(message);
        }
        if !alone && !self.fits(unit.size) {
            return Ok((unit, Some(PartPosition::Transaction { index })));
        }

        // A part that carries nothing else of the transaction carries at least one of its events
        // or objects, so it is not empty.
        let fits = |unit_size: usize, size: usize| {
            (alone && unit_size == 0) || self.fits(unit_size + size)
        };

        if let (Some(first_event), Some(event_mask), Some(events)) =
            (first_event, self.mask.event_messages(), &transaction.events)
        {
            let context = RenderContext::new(&self.service.reader, object_set.as_deref());
            for (event_index, event) in events.data.iter().enumerate().skip(first_event) {
                let budget_before = *json_budget;
                let event =
                    self.service
                        .render_event_with_budget(event, event_mask, &context, json_budget);
                let size = field_len(event.encoded_len());
                if !fits(unit.size, size) {
                    // The part that carries the event renders it again, drawing on the budget
                    // again.
                    *json_budget = budget_before;
                    let stopped_at = PartPosition::Events {
                        transaction_index: index,
                        next_event_index: event_index as u32,
                    };
                    return Ok((unit, Some(stopped_at)));
                }
                unit.size += size;
                unit.events.push(event);
            }
        }

        if let Some(object_mask) = &self.mask.objects {
            // A part sends each object once. A transaction alone in its part shares it with
            // nothing, so an index into `new_keys`, past `first_object`, is an index into `keys`.
            let new_keys = keys
                .get(first_object..)
                .unwrap_or_default()
                .iter()
                .filter(|key| !self.objects.contains_key(key))
                .copied()
                .collect::<Vec<_>>();
            let stopped_at = |object_index: usize| {
                Some(PartPosition::Objects {
                    transaction_index: index,
                    next_object_index: (first_object + object_index) as u32,
                })
            };
            let transaction_bytes_read = transactions.bytes_read();
            for (batch_index, batch) in new_keys.chunks(OBJECT_READ_BATCH).enumerate() {
                let batch_start = batch_index * OBJECT_READ_BATCH;
                let read;
                let objects: Vec<&Object> = match object_set.as_deref() {
                    Some(object_set) => batch
                        .iter()
                        .map(|key| {
                            object_set.get(key).ok_or_else(|| {
                                RpcError::new(
                                    tonic::Code::Internal,
                                    format!("checkpoint object set has no object {key:?}"),
                                )
                            })
                        })
                        .collect::<Result<_, _>>()?,
                    None => {
                        // A part that has read `read_budget` bytes reads no more of the
                        // transaction's objects once it carries something of it, however little
                        // the objects render to. Objects already in memory cost no reads.
                        let carries_some = !alone || unit.size > 0;
                        let bytes_read = transaction_bytes_read + self.objects_bytes_read.get();
                        if carries_some && bytes_read >= read_budget {
                            return Ok((unit, stopped_at(batch_start)));
                        }
                        read = self.read_objects(batch)?;
                        read.iter().collect()
                    }
                };
                for (offset, object) in objects.into_iter().enumerate() {
                    let object_index = batch_start + offset;
                    let message = ProtoObject::merge_from(object, object_mask);
                    let size = field_len(message.encoded_len());
                    if !fits(unit.size, size) {
                        return Ok((unit, stopped_at(object_index)));
                    }
                    unit.size += size;
                    unit.objects.push((new_keys[object_index], message));
                }
            }
        }
        Ok((unit, None))
    }

    /// The transaction's message without its events, which the caller adds as they fit.
    fn render_transaction_message(
        &self,
        transaction: &ExecutedTransaction,
        mask: &FieldMaskTree,
        index: u64,
        object_set: Option<&ObjectSet>,
    ) -> ProtoExecutedTransaction {
        let summary = self.checkpoint.summary;
        let mut message = ProtoExecutedTransaction::merge_from(transaction, mask);
        if mask.contains(ProtoExecutedTransaction::CHECKPOINT_FIELD) {
            message.checkpoint = Some(summary.sequence_number);
        }
        if mask.contains(ProtoExecutedTransaction::TIMESTAMP_FIELD) {
            message.timestamp = Some(sui_rpc::proto::timestamp_ms_to_proto(summary.timestamp_ms));
        }
        if mask.contains(ProtoExecutedTransaction::TRANSACTION_INDEX_FIELD) {
            message.transaction_index = Some(index);
        }
        if let Some(object_set) = object_set {
            if mask.contains(ProtoExecutedTransaction::BALANCE_CHANGES_FIELD) {
                message.balance_changes =
                    derive_balance_changes_2(&transaction.effects, object_set)
                        .into_iter()
                        .map(Into::into)
                        .collect();
            }
            if let Some(effects_mask) = mask.subtree(ProtoExecutedTransaction::EFFECTS_FIELD)
                && let Some(effects) = message.effects.as_mut()
            {
                self.service
                    .annotate_effects(effects, object_set, &effects_mask);
            }
        }
        // The effects carry the events' digest, so a mask that selects only the digest reads no
        // events.
        if let Some(events_mask) = &self.mask.events
            && let Some(digest) = transaction.effects.events_digest()
        {
            let mut events_message = ProtoTransactionEvents::default();
            if events_mask.digest {
                events_message.digest = Some(digest.to_string());
            }
            message.events = Some(events_message);
        }
        message
    }

    fn accept(&mut self, index: u64, unit: TransactionUnit) {
        self.size += unit.size;
        if unit.entry.is_some() || unit.transaction.is_some() {
            self.part.first_tx_index.get_or_insert(index);
        }
        if let Some(entry) = unit.entry {
            self.part
                .contents
                .get_or_insert_default()
                .transactions
                .push(entry);
        }
        match unit.transaction {
            Some(mut transaction) => {
                if let Some(events) = transaction.events.as_mut() {
                    events.events = unit.events;
                }
                self.part.transactions.push(transaction);
            }
            // A continuation part carries the events outside the transaction's message.
            None => self.part.continuation_events.extend(unit.events),
        }
        self.objects.extend(unit.objects);
    }

    /// The part, which the next part continues at `next`, or the checkpoint's last part when
    /// `next` is `None`.
    fn finish(mut self, next: Option<PartPosition>) -> CheckpointPart {
        if !self.objects.is_empty() {
            self.part.objects =
                Some(ProtoObjectSet::default().with_objects(self.objects.into_values().collect()));
        }
        self.part.is_last = Some(next.is_none());
        // While a transaction's events continue, `objects_continue` may be false even when its
        // objects follow, and parts leave it false.
        self.part.events_continue = Some(matches!(next, Some(PartPosition::Events { .. })));
        self.part.objects_continue = Some(matches!(next, Some(PartPosition::Objects { .. })));
        self.part
    }
}

/// Sets the fields of part 0 that describe the whole checkpoint.
fn merge_checkpoint_fields(
    part: &mut CheckpointPart,
    mask: &PartsReadMask,
    checkpoint: &CheckpointData<'_>,
) {
    let summary = checkpoint.summary;
    if mask.mask.contains(CheckpointPart::DIGEST_FIELD) {
        part.digest = Some(summary.digest().to_string());
    }
    if let Some(summary_mask) = mask.mask.subtree(CheckpointPart::SUMMARY_FIELD) {
        part.summary = Some(ProtoCheckpointSummary::merge_from(
            summary.clone(),
            &summary_mask,
        ));
    }
    if mask.mask.contains(CheckpointPart::SIGNATURE_FIELD) {
        part.signature = checkpoint
            .signature
            .map(|signature| signature.clone().into());
    }
    if let Some(contents_mask) = &mask.contents {
        let mut contents = CheckpointContentsPart::default();
        contents.version = Some(match checkpoint.contents {
            CheckpointContents::V1(_) => 1,
            CheckpointContents::V2(_) => 2,
        });
        if contents_mask.contains(CheckpointContentsPart::DIGEST_FIELD) {
            contents.digest = Some(checkpoint.contents.digest().to_string());
        }
        part.contents = Some(contents);
    }
    let total_transactions = checkpoint.total_transactions();
    part.total_transactions = Some(total_transactions);
    part.first_tx_sequence_number = Some(summary.network_total_transactions - total_transactions);
}

fn render_contents_entry(
    renderer: &CheckpointedTransactionInfoRenderer,
    view: &CheckpointContentsView<'_>,
    index: u64,
) -> CheckpointedTransactionInfo {
    let index = index as usize;
    match view {
        CheckpointContentsView::V1 {
            transactions,
            user_signatures,
        } => renderer.render(
            &transactions[index],
            user_signatures[index]
                .iter()
                .map(|signature| (signature, None)),
        ),
        CheckpointContentsView::V2(entries) => {
            let entry = &entries[index];
            renderer.render(
                &entry.digest,
                entry
                    .user_signatures
                    .iter()
                    .map(|(signature, version)| (signature, *version)),
            )
        }
    }
}

/// The resume token of a frame that carries a part of `checkpoint`, which the next part continues
/// at `next`, or the last part when `next` is `None`.
pub(crate) fn part_resume_token(
    ordering: Ordering,
    checkpoint: u64,
    next: Option<PartCursor>,
) -> ResumeToken {
    let point = match next {
        Some(cursor) => ResumePoint::Partway { checkpoint, cursor },
        None => ResumePoint::after_checkpoint(checkpoint, ordering),
    };
    ResumeToken { ordering, point }
}

/// The watermark of a frame that carries a part of `checkpoint`, and the covered checkpoint
/// bound after it. While a checkpoint's parts are sent, the watermark stays at the resume point
/// before the checkpoint, so resuming from it reads the whole checkpoint again; the checkpoint's
/// last part moves it past the checkpoint.
pub(crate) fn part_watermark(
    options: &QueryOptions,
    checkpoint: u64,
    is_last: bool,
    covered_checkpoint_bound: Option<u64>,
) -> (Watermark, Option<u64>) {
    let direction = options.scan_direction();
    if is_last {
        let covered = merge_covered_checkpoint_bound(covered_checkpoint_bound, checkpoint, options);
        (
            item_watermark(Position::Checkpoints { checkpoint }, direction, covered),
            covered,
        )
    } else {
        (
            boundary_watermark(
                Position::Checkpoints {
                    checkpoint: boundary_cursor_cp(checkpoint, direction),
                },
                covered_checkpoint_bound,
            ),
            covered_checkpoint_bound,
        )
    }
}

/// The resume token of a frame without a part, which resumes where its `watermark` does.
pub(crate) fn watermark_resume_token(
    ordering: Ordering,
    watermark: &Watermark,
) -> Result<ResumeToken, RpcError> {
    let cursor = watermark
        .cursor
        .as_ref()
        .and_then(|cursor| CursorToken::decode(cursor).ok());
    let Some(CursorToken {
        kind,
        position: Position::Checkpoints { checkpoint },
    }) = cursor
    else {
        return Err(RpcError::new(
            tonic::Code::Internal,
            "checkpoint watermark has no checkpoint cursor",
        ));
    };
    // Ascending, an Item cursor resumes after its checkpoint and a Boundary cursor at it.
    // Descending, either cursor resumes below its checkpoint.
    let point = match (ordering, kind) {
        (Ordering::Ascending, CursorKind::Boundary) => ResumePoint::Start { checkpoint },
        (Ordering::Ascending, CursorKind::Item) | (Ordering::Descending, _) => {
            ResumePoint::after_checkpoint(checkpoint, ordering)
        }
    };
    Ok(ResumeToken { ordering, point })
}

/// Decodes a request's `resume_token`, which must name a point a stream can have left off at.
pub(crate) fn decode_resume_token(bytes: &[u8]) -> Result<ResumeToken, RpcError> {
    ResumeToken::decode(bytes)
        .map_err(|error| invalid_resume_token(format_args!("is invalid: {error}")))
}

/// The error for a request's `resume_token` that `reason` describes, as in "resume_token
/// {reason}".
pub(crate) fn invalid_resume_token(reason: impl std::fmt::Display) -> RpcError {
    FieldViolation::new("resume_token")
        .with_description(format!("resume_token {reason}"))
        .with_reason(ErrorReason::FieldInvalid)
        .into()
}

/// A stored checkpoint a stream is sending in parts, kept between the stream's chunks so that
/// each chunk reads only the transactions its parts carry.
pub(crate) struct StoredCheckpointParts {
    summary: VerifiedCheckpoint,
    contents: CheckpointContents,
    cache: TransactionCache,
    progress: PartProgress,
}

impl StoredCheckpointParts {
    /// Reads the contents of the checkpoint `summary` heads, to send its parts from `cursor`. The
    /// caller has checked a non-start `cursor`'s position against the read mask with
    /// `check_part_cursor_mask`; `open` refuses a cursor that names no point of the checkpoint.
    pub(crate) fn open(
        service: &RpcService,
        summary: VerifiedCheckpoint,
        cursor: PartCursor,
    ) -> Result<Self, RpcError> {
        let sequence_number = summary.data().sequence_number;
        let contents = service
            .reader
            .inner()
            .get_checkpoint_contents_by_sequence_number(sequence_number)
            .ok_or(CheckpointNotFoundError::sequence_number(sequence_number))?;
        let mut cache = TransactionCache {
            bytes_read: stored_size(&contents)?,
            ..Default::default()
        };
        let checkpoint = CheckpointData {
            summary: summary.data(),
            signature: Some(summary.auth_sig()),
            contents: &contents,
        };
        check_part_cursor(service, &checkpoint, &mut cache, cursor)?;
        Ok(Self {
            summary,
            contents,
            cache,
            progress: PartProgress::new(service, cursor),
        })
    }

    pub(crate) fn sequence_number(&self) -> u64 {
        self.summary.data().sequence_number
    }

    /// The transaction sequence numbers of the checkpoint's transactions.
    pub(crate) fn tx_range(&self) -> Range<u64> {
        let end = self.summary.data().network_total_transactions;
        end - self.contents.size() as u64..end
    }

    /// Renders the next part, which ends after the transaction that brings its store reads to
    /// `read_budget`. Pruning can pass the checkpoint while its part is read, so a checkpoint
    /// below the serving floor after the reads is refused as pruned, whatever the reads returned.
    pub(crate) fn render_next(
        &mut self,
        service: &RpcService,
        mask: &PartsReadMask,
        read_budget: usize,
    ) -> Result<RenderedPart, RpcError> {
        let Self {
            summary,
            contents,
            cache,
            progress,
        } = self;
        let sequence_number = summary.data().sequence_number;
        let checkpoint = CheckpointData {
            summary: summary.data(),
            signature: Some(summary.auth_sig()),
            contents,
        };
        let rendered = render_part(
            service,
            mask,
            &checkpoint,
            &mut TransactionSource::Stored(cache),
            progress,
            read_budget,
        );
        let floor = service.reader.get_lowest_available_checkpoint()?;
        if sequence_number < floor {
            return Err(below_serving_floor(floor));
        }
        rendered
    }
}
