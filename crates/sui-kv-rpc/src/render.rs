// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared proto-rendering layer: turns resolved BigTable data
//! (`CheckpointData`/`TransactionData` + object maps) into the `sui.rpc.v2`
//! proto messages, honoring a `FieldMaskTree`. Used by both the v2 point-get
//! handlers and the list handlers so rendering is identical across
//! them.

use std::collections::HashMap;
use std::sync::Arc;

use move_core_types::language_storage::StructTag;
use mysten_common::ZipDebugEqIteratorExt;
use sui_kvstore::{CheckpointData, TransactionData};
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::MessageFields;
use sui_rpc::merge::Merge;
use sui_rpc::proto::sui::rpc::v2::{
    Bcs, Checkpoint, CommandOutput, CommandResult, Event, ExecutedTransaction,
    Object as ProtoObject, ObjectSet as ProtoObjectSet, Transaction, TransactionEffects,
    TransactionEvents, UserSignature,
};
use sui_rpc_api::RpcError;
use sui_rpc_api::proto::timestamp_ms_to_proto;
use sui_types::TypeTag;
use sui_types::balance_change::derive_balance_changes_2;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::error::ExecutionError;
use sui_types::execution::ExecutionResult;
use sui_types::full_checkpoint_content::Checkpoint as FullCheckpoint;
use sui_types::full_checkpoint_content::ExecutedTransaction as FullExecutedTransaction;
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::messages_checkpoint::CertifiedCheckpointSummary;
use sui_types::object::Object;
use sui_types::object::rpc_visitor::proto::ProtoVisitor;
use sui_types::storage::ObjectKey;
use sui_types::transaction::Argument;
use sui_types::transaction_executor::SimulateTransactionResult;
use tracing::warn;

use crate::PackageResolver;
use crate::clever_error::{CleverErrorResolver, ExecutedAt};
use crate::object_cache::ObjectMap;
use crate::resolve::compute_object_keys;

/// Maximum size in bytes for JSON-rendered Move values (1 MiB).
const MAX_JSON_MOVE_VALUE_SIZE: usize = 1024 * 1024;

/// Render a Move value as JSON using the package resolver for type layout.
pub(crate) async fn render_json(
    resolver: &PackageResolver,
    struct_tag: &StructTag,
    contents: &[u8],
) -> Option<prost_types::Value> {
    render_value_json(
        resolver,
        TypeTag::Struct(Box::new(struct_tag.clone())),
        contents,
    )
    .await
}

/// Render a Move value of type `type_tag` as JSON using the package resolver for its layout.
async fn render_value_json(
    resolver: &PackageResolver,
    type_tag: TypeTag,
    contents: &[u8],
) -> Option<prost_types::Value> {
    let layout = resolver.type_layout(type_tag).await.ok()?;
    ProtoVisitor::new(MAX_JSON_MOVE_VALUE_SIZE)
        .deserialize_value(contents, &layout)
        .ok()
}

pub(crate) async fn object_to_response(
    source: &sui_types::object::Object,
    mask: &FieldMaskTree,
    resolver: &PackageResolver,
) -> ProtoObject {
    let mut message = ProtoObject::default();
    if mask.contains(ProtoObject::JSON_FIELD)
        && let Some(move_object) = source.data.try_as_move()
    {
        message.json = render_json(
            resolver,
            &move_object.type_().clone().into(),
            move_object.contents(),
        )
        .await
        .map(Box::new);
    }
    message.merge(source, mask);
    message
}

/// Whether `mask` asks for no `Object` field beyond `object_id` and `version`, which is all an
/// `object_versions_by_checkpoint` row or an `objects` row key provides, and `display`, which
/// kv-rpc does not render. Every other field, including `digest` (a hash of the object's
/// contents), needs the object itself.
pub(crate) fn needs_only_object_id_and_version(mask: &FieldMaskTree) -> bool {
    ProtoObject::FIELDS.iter().all(|field| {
        field.name == ProtoObject::OBJECT_ID_FIELD.name
            || field.name == ProtoObject::VERSION_FIELD.name
            || field.name == ProtoObject::DISPLAY_FIELD.name
            || !mask.contains(field.name)
    })
}

/// Render an object known only by its id and version, as [`object_to_response`] would render
/// it under a mask that [`needs_only_object_id_and_version`]. Like the `Merge` of an object's
/// data, it sets `object_id` and `version` whether or not the mask names them.
pub(crate) fn object_version_to_response(
    object_id: ObjectID,
    version: SequenceNumber,
) -> ProtoObject {
    let mut message = ProtoObject::default();
    message.object_id = Some(object_id.to_canonical_string(true));
    message.version = Some(version.value());
    message
}

/// Render a summary-only `CheckpointData` into the proto `Checkpoint` (the fast
/// path: read mask requests neither transactions nor objects).
pub(crate) fn checkpoint_to_response(
    checkpoint: CheckpointData,
    read_mask: &FieldMaskTree,
) -> Result<Checkpoint, RpcError> {
    let summary = checkpoint
        .summary
        .ok_or_else(|| anyhow::anyhow!("checkpoint summary missing"))?;
    let mut message = Checkpoint::default();
    message.merge(&summary, read_mask);

    if read_mask.contains(Checkpoint::SIGNATURE_FIELD) {
        let signatures = checkpoint
            .signatures
            .ok_or_else(|| anyhow::anyhow!("checkpoint signatures missing"))?;
        message.merge(signatures, read_mask);
    }

    if read_mask.contains(Checkpoint::CONTENTS_FIELD.name) {
        let contents = checkpoint
            .contents
            .ok_or_else(|| anyhow::anyhow!("checkpoint contents missing"))?;
        message.merge(contents, read_mask);
    }

    Ok(message)
}

/// Build the full proto `Checkpoint` (summary + signatures + contents +
/// transactions + objects) from resolved BigTable data. `objects` must contain
/// exactly the objects referenced by this checkpoint's transactions — the whole
/// map is folded into the rendered `ObjectSet`. Takes the `ObjectMap` by value
/// so objects can be moved into the `ObjectSet` when the map is uniquely owned
/// (the common case: one map per checkpoint); a shared map falls back to a clone.
pub(crate) async fn render_full_checkpoint(
    checkpoint: CheckpointData,
    txs: Vec<TransactionData>,
    objects: ObjectMap,
    read_mask: &FieldMaskTree,
    clever_errors: &CleverErrorResolver,
) -> Result<Checkpoint, RpcError> {
    let summary = checkpoint
        .summary
        .ok_or_else(|| RpcError::new(tonic::Code::Internal, "checkpoint summary column missing"))?;
    let executed_at = ExecutedAt {
        checkpoint: Some(summary.sequence_number),
        epoch: summary.epoch,
    };
    let cp_seq = summary.sequence_number;
    let signatures = checkpoint.signatures.ok_or_else(|| {
        RpcError::new(
            tonic::Code::Internal,
            format!("checkpoint {cp_seq} signatures column missing"),
        )
    })?;
    let contents = checkpoint.contents.ok_or_else(|| {
        RpcError::new(
            tonic::Code::Internal,
            format!("checkpoint {cp_seq} contents column missing"),
        )
    })?;
    let include_balance_changes = read_mask
        .subtree(Checkpoint::TRANSACTIONS_FIELD.name)
        .is_some_and(|mask| mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD.name));
    let mut transaction_balance_changes =
        include_balance_changes.then(|| Vec::with_capacity(txs.len()));

    let executed_transactions = txs
        .into_iter()
        .map(|tx| {
            let transaction = tx.transaction_data.ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!("transaction {} data column missing", tx.digest),
                )
            })?;
            let effects = tx.effects.ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!("transaction {} effects column missing", tx.digest),
                )
            })?;
            if let Some(transaction_balance_changes) = transaction_balance_changes.as_mut() {
                transaction_balance_changes.push(tx.balance_changes);
            }
            Ok::<_, RpcError>(FullExecutedTransaction {
                transaction,
                signatures: tx.signatures.unwrap_or_default(),
                effects,
                events: tx.events,
                unchanged_loaded_runtime_objects: tx.unchanged_loaded_runtime_objects,
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut object_set = ObjectSet::default();
    // The map is uniquely owned per checkpoint, so move each `Object` into the
    // set rather than deep-cloning it; a shared map (refcount > 1) falls back
    // to a one-time clone.
    let objects = Arc::try_unwrap(objects).unwrap_or_else(|arc| (*arc).clone());
    for (_, obj) in objects {
        object_set.insert(obj);
    }

    let full_checkpoint = FullCheckpoint {
        summary: CertifiedCheckpointSummary::new_from_data_and_sig(summary, signatures),
        contents,
        transactions: executed_transactions,
        object_set,
    };

    let mut message = Checkpoint::default();
    message.merge(&full_checkpoint, read_mask);
    if let Some(transaction_balance_changes) = transaction_balance_changes {
        for (transaction, balance_changes) in message
            .transactions
            .iter_mut()
            .zip_debug_eq(transaction_balance_changes)
        {
            transaction.balance_changes = balance_changes.into_iter().map(Into::into).collect();
        }
    }
    clever_errors
        .render_checkpoint(&mut message, read_mask, executed_at)
        .await;
    Ok(message)
}

/// Render a `TransactionData` into the proto `ExecutedTransaction`. `objects`
/// supplies the transaction's canonical object set and the object types for
/// changed/unchanged-consensus effects. Missing entries fail an explicitly
/// requested complete object set but remain best-effort for effects annotation.
pub(crate) async fn transaction_to_response(
    source: TransactionData,
    mask: &FieldMaskTree,
    objects: &HashMap<ObjectKey, Object>,
    resolver: &PackageResolver,
    clever_errors: &CleverErrorResolver,
) -> Result<ExecutedTransaction, RpcError> {
    let digest = source.digest;
    let object_mask = mask
        .subtree(ExecutedTransaction::OBJECTS_FIELD.name)
        .and_then(|object_set_mask| object_set_mask.subtree(ProtoObjectSet::OBJECTS_FIELD.name));
    let object_keys = if object_mask.is_some() {
        source.transaction_data.as_ref().ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                format!("transaction {digest} data column missing"),
            )
        })?;
        source.effects.as_ref().ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                format!("transaction {digest} effects column missing"),
            )
        })?;
        Some(compute_object_keys(&source))
    } else {
        None
    };
    let mut message = ExecutedTransaction::default();

    if mask.contains(ExecutedTransaction::DIGEST_FIELD.name) {
        message.digest = Some(digest.to_string());
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::TRANSACTION_FIELD.name)
        && let Some(tx_data) = source.transaction_data
    {
        message.transaction = Some(Transaction::merge_from(&tx_data, &submask));
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::SIGNATURES_FIELD.name)
        && let Some(sigs) = source.signatures
    {
        message.signatures = sigs
            .into_iter()
            .map(|signature| UserSignature::merge_from(&signature, &submask))
            .collect();
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::EFFECTS_FIELD.name)
        && let Some(effects) = &source.effects
    {
        let executed_at = ExecutedAt {
            checkpoint: Some(source.checkpoint_number),
            epoch: effects.executed_epoch(),
        };
        let mut effects = effects_to_response(
            effects,
            &source.unchanged_loaded_runtime_objects,
            &submask,
            |key| objects.get(key),
        );
        clever_errors
            .render(&mut effects, &submask, executed_at)
            .await;
        message.effects = Some(effects);
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::EVENTS_FIELD.name)
        && let Some(events) = &source.events
    {
        message.events = Some(events_to_response(events, &submask, resolver).await);
    }
    if mask.contains(ExecutedTransaction::CHECKPOINT_FIELD.name) {
        message.checkpoint = Some(source.checkpoint_number);
    }
    if mask.contains(ExecutedTransaction::TIMESTAMP_FIELD.name) {
        message.timestamp = Some(timestamp_ms_to_proto(source.timestamp));
    }

    if mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD.name) {
        message.balance_changes = source.balance_changes.into_iter().map(Into::into).collect();
    }

    if let Some(object_mask) = object_mask {
        let object_keys = object_keys.expect("object keys exist when an object mask is present");
        let mut rendered_objects = Vec::with_capacity(object_keys.len());
        for object_key in object_keys {
            let object = objects.get(&object_key).ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!("unable to fetch object {object_key:?} for transaction {digest}"),
                )
            })?;
            rendered_objects.push(object_to_response(object, &object_mask, resolver).await);
        }
        message.objects = Some(ProtoObjectSet::default().with_objects(rendered_objects));
    }

    Ok(message)
}

/// A transaction that validators executed, which kv-rpc has not indexed yet.
pub(crate) struct UnindexedTransaction {
    /// The transaction with its user signatures.
    pub(crate) transaction: sui_types::transaction::Transaction,
    pub(crate) effects: sui_types::effects::TransactionEffects,
    pub(crate) events: Option<sui_types::effects::TransactionEvents>,
    /// The objects the transaction modified, at their input versions, and the objects it wrote,
    /// as validators returned them.
    pub(crate) objects: ObjectSet,
}

/// Render `source` into the proto `ExecutedTransaction`, as a fullnode renders the transaction it
/// executed. The response lists `source.objects` in (id, version) order and derives its balance
/// changes from them. `read_only_objects` holds whichever read-only consensus inputs were found,
/// which only type their unchanged consensus entries in the effects. An effects entry without its
/// object stays untyped. `clever_errors` renders the clever error of a Move abort in the effects
/// as of `executed_at`. `checkpoint` and `timestamp` stay unset, because no indexed checkpoint
/// holds the transaction.
pub(crate) async fn unindexed_transaction_to_response(
    source: &UnindexedTransaction,
    read_only_objects: &HashMap<ObjectKey, Object>,
    mask: &FieldMaskTree,
    resolver: &PackageResolver,
    clever_errors: &CleverErrorResolver,
    executed_at: ExecutedAt,
) -> ExecutedTransaction {
    let mut message = ExecutedTransaction::default();

    if mask.contains(ExecutedTransaction::DIGEST_FIELD.name) {
        message.digest = Some(source.transaction.digest().to_string());
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::TRANSACTION_FIELD.name) {
        message.transaction = Some(Transaction::merge_from(
            source.transaction.transaction_data(),
            &submask,
        ));
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::SIGNATURES_FIELD.name) {
        message.signatures = source
            .transaction
            .tx_signatures()
            .iter()
            .map(|signature| UserSignature::merge_from(signature, &submask))
            .collect();
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::EFFECTS_FIELD.name) {
        let mut effects = effects_to_response(&source.effects, &[], &submask, |key| {
            source
                .objects
                .get(key)
                .or_else(|| read_only_objects.get(key))
        });
        clever_errors
            .render(&mut effects, &submask, executed_at)
            .await;
        message.effects = Some(effects);
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::EVENTS_FIELD.name)
        && let Some(events) = &source.events
    {
        message.events = Some(events_to_response(events, &submask, resolver).await);
    }

    if mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD.name) {
        message.balance_changes = derive_balance_changes_2(&source.effects, &source.objects)
            .into_iter()
            .map(Into::into)
            .collect();
    }

    if let Some(object_mask) = mask
        .subtree(ExecutedTransaction::OBJECTS_FIELD.name)
        .and_then(|object_set_mask| object_set_mask.subtree(ProtoObjectSet::OBJECTS_FIELD.name))
    {
        let mut rendered_objects = Vec::with_capacity(source.objects.len());
        for object in source.objects.iter() {
            rendered_objects.push(object_to_response(object, &object_mask, resolver).await);
        }
        message.objects = Some(ProtoObjectSet::default().with_objects(rendered_objects));
    }

    message
}

/// Render a transaction that `SimulateTransaction` simulated, as a fullnode renders it: from
/// `transaction` and the `result` of its simulation, with no digest and no signatures. The
/// response lists `result.objects` in (id, version) order, types the effects' entries from them
/// alone, and derives its balance changes from them. `clever_errors` renders the clever error of a
/// Move abort in the effects as of `executed_at`.
pub(crate) async fn simulated_transaction_to_response(
    transaction: &sui_types::transaction::TransactionData,
    result: &SimulateTransactionResult,
    mask: &FieldMaskTree,
    resolver: &PackageResolver,
    clever_errors: &CleverErrorResolver,
    executed_at: ExecutedAt,
) -> ExecutedTransaction {
    let mut message = ExecutedTransaction::default();

    if let Some(submask) = mask.subtree(ExecutedTransaction::TRANSACTION_FIELD.name) {
        message.transaction = Some(Transaction::merge_from(transaction, &submask));
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::EFFECTS_FIELD.name) {
        let mut effects = effects_to_response(
            &result.effects,
            &result.unchanged_loaded_runtime_objects,
            &submask,
            |key| result.objects.get(key),
        );
        clever_errors
            .render(&mut effects, &submask, executed_at)
            .await;
        message.effects = Some(effects);
    }

    if let Some(submask) = mask.subtree(ExecutedTransaction::EVENTS_FIELD.name)
        && let Some(events) = &result.events
    {
        message.events = Some(events_to_response(events, &submask, resolver).await);
    }

    if mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD.name) {
        message.balance_changes = derive_balance_changes_2(&result.effects, &result.objects)
            .into_iter()
            .map(Into::into)
            .collect();
    }

    if let Some(object_mask) = mask
        .subtree(ExecutedTransaction::OBJECTS_FIELD.name)
        .and_then(|object_set_mask| object_set_mask.subtree(ProtoObjectSet::OBJECTS_FIELD.name))
    {
        let mut rendered_objects = Vec::with_capacity(result.objects.len());
        for object in result.objects.iter() {
            rendered_objects.push(object_to_response(object, &object_mask, resolver).await);
        }
        message.objects = Some(ProtoObjectSet::default().with_objects(rendered_objects));
    }

    message
}

/// Render the values that a simulation's commands returned and mutated through references, as a
/// fullnode renders them: each value's BCS, named by its type, and its JSON when `resolver` finds
/// the type's layout. A transaction whose execution failed has none.
pub(crate) async fn command_results_to_response(
    execution_result: Result<Vec<ExecutionResult>, ExecutionError>,
    resolver: &PackageResolver,
) -> Vec<CommandResult> {
    let Ok(results) = execution_result else {
        return Vec::new();
    };
    let mut messages = Vec::with_capacity(results.len());
    for (mutated_by_ref, return_values) in results {
        let mut message = CommandResult::default();
        for (value, type_tag) in return_values {
            message
                .return_values
                .push(command_output_to_response(None, value, type_tag, resolver).await);
        }
        for (argument, value, type_tag) in mutated_by_ref {
            message
                .mutated_by_ref
                .push(command_output_to_response(Some(argument), value, type_tag, resolver).await);
        }
        messages.push(message);
    }
    messages
}

async fn command_output_to_response(
    argument: Option<Argument>,
    value: Vec<u8>,
    type_tag: TypeTag,
    resolver: &PackageResolver,
) -> CommandOutput {
    let mut message = CommandOutput::default();
    message.argument = argument.map(Into::into);
    message.json = render_value_json(resolver, type_tag.clone(), &value)
        .await
        .map(Box::new);
    message.value = Some(Bcs::from(value).with_name(type_tag.to_canonical_string(true)));
    message
}

/// Render `effects` under `mask`. `object` finds the object whose type annotates a changed or
/// unchanged consensus entry, by its input version or else its output version. An entry whose
/// object it does not find stays untyped.
fn effects_to_response<'o>(
    effects: &sui_types::effects::TransactionEffects,
    unchanged_loaded_runtime_objects: &[ObjectKey],
    mask: &FieldMaskTree,
    object: impl Fn(&ObjectKey) -> Option<&'o Object>,
) -> TransactionEffects {
    let mut message = TransactionEffects::merge_from(effects, mask);
    if mask.contains(TransactionEffects::UNCHANGED_LOADED_RUNTIME_OBJECTS_FIELD.name) {
        message.unchanged_loaded_runtime_objects = unchanged_loaded_runtime_objects
            .iter()
            .map(Into::into)
            .collect();
    }
    for changed_object in message.changed_objects.iter_mut() {
        let Ok(object_id) = changed_object.object_id().parse::<ObjectID>() else {
            warn!(
                object_id = changed_object.object_id(),
                "failed to parse object_id in changed_objects"
            );
            continue;
        };
        let version = changed_object
            .input_version_opt()
            .unwrap_or_else(|| changed_object.output_version());
        if let Some(object) = object(&ObjectKey(object_id, version.into())) {
            changed_object.set_object_type(object_type_to_string(object.into()));
        }
    }

    for unchanged in message.unchanged_consensus_objects.iter_mut() {
        let Ok(object_id) = unchanged.object_id().parse::<ObjectID>() else {
            warn!(
                object_id = unchanged.object_id(),
                "failed to parse object_id in unchanged_consensus_objects"
            );
            continue;
        };
        if let Some(object) = object(&ObjectKey(object_id, unchanged.version().into())) {
            unchanged.set_object_type(object_type_to_string(object.into()));
        }
    }
    message
}

/// Render `events` under `mask`, with each event's JSON from `resolver` when the mask asks for
/// it.
async fn events_to_response(
    events: &sui_types::effects::TransactionEvents,
    mask: &FieldMaskTree,
    resolver: &PackageResolver,
) -> TransactionEvents {
    let mut message = TransactionEvents::merge_from(events, mask);
    if let Some(event_mask) = mask.subtree(TransactionEvents::EVENTS_FIELD.name)
        && event_mask.contains(Event::JSON_FIELD.name)
    {
        for (proto_event, sui_event) in message.events.iter_mut().zip_debug_eq(&events.data) {
            proto_event.json = render_json(resolver, &sui_event.type_, &sui_event.contents)
                .await
                .map(Box::new);
        }
    }
    message
}

fn object_type_to_string(object_type: sui_types::base_types::ObjectType) -> String {
    match object_type {
        sui_types::base_types::ObjectType::Package => "package".to_owned(),
        sui_types::base_types::ObjectType::Struct(move_object_type) => {
            move_object_type.to_canonical_string(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use move_core_types::account_address::AccountAddress;
    use sui_kvstore::TransactionData as KvTransactionData;
    use sui_rpc::field::{FieldMask, FieldMaskUtil};
    use sui_rpc::proto::sui::rpc::v2::BalanceChange as ProtoBalanceChange;
    use sui_rpc::proto::sui::rpc::v2::ObjectReference;
    use sui_types::TypeTag;
    use sui_types::balance_change::BalanceChange;
    use sui_types::base_types::{ObjectID, SuiAddress};
    use sui_types::effects::TestEffectsBuilder;
    use sui_types::object::Object;
    use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
    use sui_types::storage::ObjectKey;
    use sui_types::transaction::{
        Command, ProgrammableMoveCall, SenderSignedData, Transaction,
        TransactionData as SuiTransactionData, TransactionKind,
    };
    use sui_types::type_input::{StructInput, TypeInput};

    use crate::v2::test_utils::{
        assert_identity_only_object_mask, canonical_transaction_object_keys,
        empty_package_resolver, kv_transaction_data, query_context_with_mock_and_registry,
        response_object_keys, two_transaction_object_checkpoint,
    };
    use sui_types::digests::TransactionDigest;

    fn test_tx_data() -> (TransactionDigest, SuiTransactionData) {
        let sender = SuiAddress::random_for_testing_only();
        let gas = Object::immutable_with_id_for_testing(ObjectID::random());
        let pt = {
            let mut builder = ProgrammableTransactionBuilder::new();
            builder.transfer_sui(SuiAddress::random_for_testing_only(), None);
            builder.finish()
        };
        let data = SuiTransactionData::new_programmable(
            sender,
            vec![gas.compute_object_reference()],
            pt,
            1_000_000,
            1,
        );
        let tx = Transaction::new(SenderSignedData::new(data.clone(), vec![]));
        (*tx.digest(), data)
    }

    /// A clever error resolver for tests that render no Move aborts, and the task of the mock
    /// BigTable it would read from.
    async fn test_clever_errors() -> (CleverErrorResolver, tokio::task::JoinHandle<()>) {
        let (ctx, _registry, _mock, server) =
            query_context_with_mock_and_registry("render", 0).await;
        let clever_errors =
            CleverErrorResolver::new(ctx.client().clone(), empty_package_resolver());
        (clever_errors, server)
    }

    #[tokio::test]
    async fn transaction_to_response_returns_balance_changes_when_requested() {
        let (digest, tx_data) = test_tx_data();
        let tx = Transaction::new(SenderSignedData::new(tx_data.clone(), vec![]));
        let effects = TestEffectsBuilder::new(tx.data()).build();
        let balance_change = BalanceChange {
            address: SuiAddress::random_for_testing_only(),
            coin_type: TypeTag::U64,
            amount: 42,
        };
        let source = KvTransactionData {
            digest,
            transaction_data: Some(tx_data),
            signatures: Some(vec![]),
            effects: Some(effects),
            events: None,
            checkpoint_number: 7,
            timestamp: 42,
            balance_changes: vec![balance_change.clone()],
            unchanged_loaded_runtime_objects: vec![],
        };
        let mask = FieldMaskTree::from(FieldMask::from_str("balance_changes"));
        let resolver = empty_package_resolver();
        let (clever_errors, _server) = test_clever_errors().await;

        let response =
            transaction_to_response(source, &mask, &HashMap::new(), &resolver, &clever_errors)
                .await
                .expect("render should succeed");

        assert_eq!(
            response.balance_changes,
            vec![ProtoBalanceChange::from(balance_change)]
        );
    }

    #[tokio::test]
    async fn transaction_to_response_preserves_malformed_historical_type_inputs() {
        let (digest, mut tx_data) = test_tx_data();
        let SuiTransactionData::V1(data) = &mut tx_data;
        let TransactionKind::ProgrammableTransaction(programmable) = &mut data.kind else {
            panic!("test transaction should be programmable");
        };
        programmable
            .commands
            .push(Command::MoveCall(Box::new(ProgrammableMoveCall {
                package: ObjectID::random(),
                module: "type_name".to_owned(),
                function: "get".to_owned(),
                type_arguments: vec![TypeInput::Struct(Box::new(StructInput {
                    address: AccountAddress::ONE,
                    module: "example".to_owned(),
                    name: "Hapiness>".to_owned(),
                    type_params: vec![],
                }))],
                arguments: vec![],
            })));
        let expected_bcs = bcs::to_bytes(&tx_data).expect("transaction should serialize");
        let source = KvTransactionData {
            digest,
            transaction_data: Some(tx_data),
            signatures: None,
            effects: None,
            events: None,
            checkpoint_number: 7,
            timestamp: 42,
            balance_changes: vec![],
            unchanged_loaded_runtime_objects: vec![],
        };
        let mask = FieldMaskTree::from(FieldMask::from_paths(["transaction.bcs"]));

        let (clever_errors, _server) = test_clever_errors().await;
        let response = transaction_to_response(
            source,
            &mask,
            &HashMap::new(),
            &empty_package_resolver(),
            &clever_errors,
        )
        .await
        .expect("historical malformed type input should render");

        assert_eq!(
            response
                .transaction
                .expect("transaction should be present")
                .bcs
                .expect("transaction BCS should be present")
                .value
                .expect("transaction BCS value should be present"),
            expected_bcs
        );
    }

    #[tokio::test]
    async fn transaction_to_response_returns_unchanged_loaded_runtime_objects_when_requested() {
        let (digest, tx_data) = test_tx_data();
        let tx = Transaction::new(SenderSignedData::new(tx_data.clone(), vec![]));
        let effects = TestEffectsBuilder::new(tx.data()).build();
        let obj_key = ObjectKey(ObjectID::random(), 3.into());
        let source = KvTransactionData {
            digest,
            transaction_data: Some(tx_data),
            signatures: Some(vec![]),
            effects: Some(effects),
            events: None,
            checkpoint_number: 7,
            timestamp: 42,
            balance_changes: vec![],
            unchanged_loaded_runtime_objects: vec![obj_key],
        };
        let mask = FieldMaskTree::from(FieldMask::from_str(
            "effects.unchanged_loaded_runtime_objects",
        ));
        let resolver = empty_package_resolver();
        let (clever_errors, _server) = test_clever_errors().await;

        let response =
            transaction_to_response(source, &mask, &HashMap::new(), &resolver, &clever_errors)
                .await
                .expect("render should succeed");

        let effects = response.effects.expect("effects should be present");
        assert_eq!(
            effects.unchanged_loaded_runtime_objects,
            vec![ObjectReference::from(&obj_key)]
        );
    }

    #[tokio::test]
    async fn transaction_objects_are_canonical_and_honor_nested_masks() {
        let checkpoint = two_transaction_object_checkpoint();
        let objects = checkpoint
            .object_set
            .iter()
            .cloned()
            .map(|object| (ObjectKey(object.id(), object.version()), object))
            .collect::<HashMap<_, _>>();
        let expected_keys = canonical_transaction_object_keys(&checkpoint, 0);
        let sibling_created_id =
            sui_types::test_checkpoint_data_builder::TestCheckpointBuilder::derive_object_id(11);
        let resolver = empty_package_resolver();
        let (clever_errors, _server) = test_clever_errors().await;

        for (mask, identity_only) in [
            (FieldMask::from_paths(["objects"]), false),
            (
                FieldMask::from_paths(["objects.objects.object_id", "objects.objects.version"]),
                true,
            ),
        ] {
            let response = transaction_to_response(
                kv_transaction_data(&checkpoint, 0),
                &FieldMaskTree::from(mask),
                &objects,
                &resolver,
                &clever_errors,
            )
            .await
            .expect("render should succeed");

            assert_eq!(response_object_keys(&response), expected_keys);
            assert!(
                response_object_keys(&response)
                    .iter()
                    .all(|key| key.0 != sibling_created_id),
                "transaction object set must exclude the sibling transaction's created object"
            );
            if identity_only {
                assert_identity_only_object_mask(&response);
            }
        }
    }

    #[tokio::test]
    async fn transaction_objects_require_complete_source_data() {
        let checkpoint = two_transaction_object_checkpoint();
        let source = kv_transaction_data(&checkpoint, 0);
        let digest = source.digest;
        let objects = checkpoint
            .object_set
            .iter()
            .cloned()
            .map(|object| (ObjectKey(object.id(), object.version()), object))
            .collect::<HashMap<_, _>>();
        let mask = FieldMaskTree::from(FieldMask::from_paths(["objects"]));
        let resolver = empty_package_resolver();
        let (clever_errors, _server) = test_clever_errors().await;

        let mut missing_data = source.clone();
        missing_data.transaction_data = None;
        let status = tonic::Status::from(
            transaction_to_response(missing_data, &mask, &objects, &resolver, &clever_errors)
                .await
                .expect_err("missing transaction data should fail"),
        );
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(
            status.message(),
            format!("transaction {digest} data column missing")
        );

        let mut missing_effects = source.clone();
        missing_effects.effects = None;
        let status = tonic::Status::from(
            transaction_to_response(missing_effects, &mask, &objects, &resolver, &clever_errors)
                .await
                .expect_err("missing effects should fail"),
        );
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(
            status.message(),
            format!("transaction {digest} effects column missing")
        );

        let mut missing_object_map = objects;
        let missing_key = canonical_transaction_object_keys(&checkpoint, 0)[0];
        missing_object_map.remove(&missing_key);
        let status = tonic::Status::from(
            transaction_to_response(
                source,
                &mask,
                &missing_object_map,
                &resolver,
                &clever_errors,
            )
            .await
            .expect_err("missing canonical object should fail"),
        );
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(
            status.message(),
            format!("unable to fetch object {missing_key:?} for transaction {digest}")
        );
    }
}
