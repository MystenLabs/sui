// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of the `sui.rpc.v2beta` checkpoint parts streams against an in-memory store.

use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::Arc;

use futures::StreamExt;
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::StructTag;
use prost_types::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2::ListCheckpointsRequest;
use sui_rpc::proto::sui::rpc::v2::Ordering as ProtoOrdering;
use sui_rpc::proto::sui::rpc::v2::QueryEndReason;
use sui_rpc::proto::sui::rpc::v2::QueryOptions as ProtoQueryOptions;
use sui_rpc::proto::sui::rpc::v2::TransactionFilter;
use sui_rpc::proto::sui::rpc::v2::TransactionLiteral;
use sui_rpc::proto::sui::rpc::v2::TransactionTerm;
use sui_rpc::proto::sui::rpc::v2::Watermark;
use sui_rpc::proto::sui::rpc::v2beta::CheckpointPart;
use sui_rpc::proto::sui::rpc::v2beta::GetCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::ListCheckpointPartsResponse;
use sui_rpc::proto::sui::rpc::v2beta::SubscribeCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::get_checkpoint_parts_request::CheckpointId;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::base_types::SuiAddress;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::event::Event;
use sui_types::full_checkpoint_content::Checkpoint;
use sui_types::messages_checkpoint::VerifiedCheckpoint;
use sui_types::storage::ObjectKey;
use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

use super::checkpoint_parts::CheckpointData;
use super::checkpoint_parts::OBJECT_READ_BATCH;
use super::checkpoint_parts::PartProgress;
use super::checkpoint_parts::PartsReadMask;
use super::checkpoint_parts::StoredCheckpointParts;
use super::checkpoint_parts::TransactionSource;
use super::checkpoint_parts::check_part_cursor_mask;
use super::checkpoint_parts::render_part;
use super::checkpoint_parts::validate_parts_read_mask;
use crate::RpcError;
use crate::RpcService;
use crate::grpc::v2::ledger_service::get_checkpoint_parts;
use crate::grpc::v2::ledger_service::list_checkpoint_parts;
use crate::ledger_history::cursor::CursorKind;
use crate::ledger_history::cursor::CursorToken;
use crate::ledger_history::cursor::PartCursor;
use crate::ledger_history::cursor::PartPosition;
use crate::ledger_history::cursor::Position;
use crate::ledger_history::cursor::ResumePoint;
use crate::ledger_history::cursor::ResumeToken;
use crate::ledger_history::query_options::Ordering;
use crate::ledger_history::query_options::assert_above_latest_available_error;
use crate::ledger_history::query_options::assert_below_serving_floor_error;
use crate::stub_store::StubStore;

/// The part target size of most tests: small enough that the fixture's checkpoints split.
pub(crate) const TARGET: usize = 6_000;

/// A read mask that selects every part field the reassembly checks.
pub(crate) const FULL_MASK: &str = "digest,summary,signature,contents,transactions.digest,\
                         transactions.transaction_index,transactions.events,objects";

fn event(index: u8, size: usize) -> Event {
    Event {
        package_id: ObjectID::ZERO,
        transaction_module: Identifier::new("module").unwrap(),
        sender: SuiAddress::ZERO,
        type_: StructTag {
            address: AccountAddress::ZERO,
            module: Identifier::new("module").unwrap(),
            name: Identifier::new("Event").unwrap(),
            type_params: vec![],
        },
        contents: vec![index; size],
    }
}

/// Three checkpoints. Checkpoint 0 holds five small transactions. Checkpoint 1 holds a small
/// transaction, one whose events and objects each overflow a part, a small one, one whose
/// objects alone overflow a part, and a small one. Checkpoint 2 holds one small transaction.
///
/// The builder draws random gas object ids, so the checkpoints are built once and shared, for the
/// store and the expectations to agree.
pub(crate) fn checkpoints() -> Vec<Checkpoint> {
    static CHECKPOINTS: std::sync::LazyLock<Vec<Checkpoint>> =
        std::sync::LazyLock::new(build_checkpoints);
    CHECKPOINTS.clone()
}

fn build_checkpoints() -> Vec<Checkpoint> {
    let mut builder = TestCheckpointBuilder::new(0);
    for object in 0..5 {
        builder = builder
            .start_transaction(0)
            .create_owned_object(object)
            .finish_transaction();
    }
    let first = builder.build_checkpoint();

    builder = builder
        .start_transaction(1)
        .create_owned_object(10)
        .finish_transaction();
    let mut transaction = builder
        .start_transaction(2)
        .with_events((0..30).map(|index| event(index, 300)).collect());
    for object in 0..30 {
        transaction = transaction.create_owned_object(100 + object);
    }
    builder = transaction
        .finish_transaction()
        .start_transaction(3)
        .create_owned_object(11)
        .finish_transaction();
    let mut transaction = builder.start_transaction(4);
    for object in 0..40 {
        transaction = transaction.create_owned_object(200 + object);
    }
    builder = transaction
        .finish_transaction()
        .start_transaction(5)
        .create_owned_object(12)
        .finish_transaction();
    let second = builder.build_checkpoint();

    builder = builder
        .start_transaction(6)
        .create_owned_object(13)
        .finish_transaction();
    let third = builder.build_checkpoint();
    vec![first, second, third]
}

fn service_with(store: StubStore, target: usize) -> RpcService {
    let mut service = store.with_ledger_indexes().into_service();
    service.with_config(crate::Config {
        checkpoint_part_target_size: Some(target),
        ..Default::default()
    });
    service
}

pub(crate) fn service(target: usize) -> RpcService {
    service_with(StubStore::with_checkpoints(checkpoints()), target)
}

pub(crate) fn mask(paths: &str) -> PartsReadMask {
    validate_parts_read_mask(Some(FieldMask::from_str(paths))).unwrap()
}

/// Renders `checkpoint`'s parts from memory, from `cursor` to its last part.
fn render_loaded(
    service: &RpcService,
    mask: &PartsReadMask,
    checkpoint: &Checkpoint,
    cursor: PartCursor,
) -> Vec<(CheckpointPart, Option<PartCursor>)> {
    let data = CheckpointData {
        summary: checkpoint.summary.data(),
        signature: Some(checkpoint.summary.auth_sig()),
        contents: &checkpoint.contents,
    };
    let mut transactions = TransactionSource::Loaded {
        transactions: &checkpoint.transactions,
        object_set: &checkpoint.object_set,
    };
    let mut progress = PartProgress::new(service, cursor);
    let mut parts = Vec::new();
    loop {
        let rendered = render_part(
            service,
            mask,
            &data,
            &mut transactions,
            &mut progress,
            usize::MAX,
        )
        .unwrap();
        let is_last = rendered.is_last();
        parts.push((rendered.part, rendered.next));
        if is_last {
            return parts;
        }
    }
}

/// Renders `checkpoint`'s parts as a stored checkpoint, from `cursor` to its last part.
fn render_stored(
    service: &RpcService,
    mask: &PartsReadMask,
    checkpoint: &Checkpoint,
    cursor: PartCursor,
) -> Vec<(CheckpointPart, Option<PartCursor>)> {
    let summary = VerifiedCheckpoint::new_unchecked(checkpoint.summary.clone());
    let mut stored = StoredCheckpointParts::open(service, summary, cursor).unwrap();
    let mut parts = Vec::new();
    loop {
        let rendered = stored.render_next(service, mask, usize::MAX).unwrap();
        let is_last = rendered.is_last();
        parts.push((rendered.part, rendered.next));
        if is_last {
            return parts;
        }
    }
}

fn object_key(object: &sui_rpc::proto::sui::rpc::v2::Object) -> ObjectKey {
    ObjectKey(
        ObjectID::from_str(object.object_id()).unwrap(),
        SequenceNumber::from(object.version()),
    )
}

fn part_objects(part: &CheckpointPart) -> Vec<ObjectKey> {
    part.objects
        .iter()
        .flat_map(|objects| objects.objects.iter())
        .map(object_key)
        .collect()
}

fn expected_keys(checkpoint: &Checkpoint, index: usize) -> Vec<ObjectKey> {
    let transaction = &checkpoint.transactions[index];
    sui_types::storage::get_transaction_object_set(
        &transaction.transaction,
        &transaction.effects,
        &transaction.unchanged_loaded_runtime_objects,
    )
    .into_iter()
    .collect()
}

/// Checks the framing invariants of a whole checkpoint's `parts`, rendered with a mask that
/// selects `transactions.digest`, `transactions.events` and `objects`, and that they carry every
/// transaction, event and object of `checkpoint` once, in order. Returns the indices of the
/// transactions that spilled into continuation parts.
fn assert_parts_carry(parts: &[CheckpointPart], checkpoint: &Checkpoint) -> BTreeSet<usize> {
    let total = checkpoint.transactions.len();
    let mut events = vec![Vec::new(); total];
    let mut spilled_objects: Vec<Vec<ObjectKey>> = vec![Vec::new(); total];
    let mut spilled = BTreeSet::new();
    let mut next_transaction = 0;
    // The transaction a continuation part continues, and whether its events continue.
    let mut open: Option<(usize, bool)> = None;
    for (index, part) in parts.iter().enumerate() {
        assert_eq!(part.part_index(), index as u32);
        assert_eq!(
            part.sequence_number,
            Some(checkpoint.summary.sequence_number)
        );
        assert_eq!(part.is_last(), index + 1 == parts.len());
        assert!(!(part.is_last() && (part.events_continue() || part.objects_continue())));
        if index > 0 {
            assert!(part.digest.is_none() && part.summary.is_none() && part.signature.is_none());
            assert!(part.total_transactions.is_none() && part.first_tx_sequence_number.is_none());
            if let Some(contents) = &part.contents {
                assert!(contents.version.is_none() && contents.digest.is_none());
            }
        }
        let objects = part_objects(part);
        assert!(
            objects.windows(2).all(|pair| pair[0] < pair[1]),
            "part objects are unique and in (object_id, version) order"
        );
        match open {
            Some((transaction, events_continue)) => {
                assert!(part.transactions.is_empty() && part.first_tx_index.is_none());
                assert!(part.contents.is_none());
                if events_continue {
                    assert!(!part.continuation_events.is_empty());
                    events[transaction].extend(part.continuation_events.iter().cloned());
                } else {
                    assert!(part.continuation_events.is_empty());
                    assert!(!objects.is_empty());
                }
                if part.events_continue() {
                    assert!(objects.is_empty(), "objects wait for the events");
                }
                spilled_objects[transaction].extend(objects);
            }
            None => {
                assert!(part.continuation_events.is_empty());
                assert_eq!(part.first_tx_index, Some(next_transaction as u64));
                let first = next_transaction;
                for transaction in &part.transactions {
                    let expected = &checkpoint.transactions[next_transaction];
                    assert_eq!(
                        transaction.digest(),
                        expected.effects.transaction_digest().to_string()
                    );
                    assert_eq!(transaction.transaction_index, Some(next_transaction as u64));
                    assert!(transaction.objects.is_none());
                    if let Some(transaction_events) = &transaction.events {
                        assert!(
                            transaction_events.bcs.is_none(),
                            "parts never carry events.bcs"
                        );
                        events[next_transaction].extend(transaction_events.events.iter().cloned());
                    }
                    next_transaction += 1;
                }
                let entries = part
                    .contents
                    .as_ref()
                    .map_or(0, |contents| contents.transactions.len());
                assert_eq!(entries, part.transactions.len());
                if part.events_continue() || part.objects_continue() {
                    // A spilling transaction starts a part of its own.
                    assert_eq!(part.transactions.len(), 1);
                    spilled.insert(first);
                    spilled_objects[first] = objects.clone();
                    if part.events_continue() {
                        assert!(objects.is_empty(), "objects wait for the events");
                    }
                } else {
                    let expected = (first..next_transaction)
                        .flat_map(|index| expected_keys(checkpoint, index))
                        .collect::<BTreeSet<_>>();
                    assert_eq!(objects.into_iter().collect::<BTreeSet<_>>(), expected);
                }
            }
        }
        let transaction = match open {
            Some((transaction, _)) => transaction,
            None => next_transaction.saturating_sub(1),
        };
        open = (part.events_continue() || part.objects_continue())
            .then_some((transaction, part.events_continue()));
    }
    assert_eq!(next_transaction, total);
    for (index, transaction) in checkpoint.transactions.iter().enumerate() {
        let expected = transaction
            .events
            .iter()
            .flat_map(|events| events.data.iter())
            .map(|event| event.contents.clone())
            .collect::<Vec<_>>();
        let received = events[index]
            .iter()
            .map(|event| event.contents.as_ref().unwrap().value().to_vec())
            .collect::<Vec<_>>();
        assert_eq!(received, expected, "events of transaction {index}");
    }
    for index in &spilled {
        assert_eq!(spilled_objects[*index], expected_keys(checkpoint, *index));
    }
    spilled
}

fn parts(rendered: &[(CheckpointPart, Option<PartCursor>)]) -> Vec<CheckpointPart> {
    rendered.iter().map(|(part, _)| part.clone()).collect()
}

#[test]
fn a_checkpoint_within_the_target_is_one_part() {
    let service = service(4 * 1024 * 1024);
    let checkpoints = checkpoints();
    for paths in ["sequence_number,digest", FULL_MASK, "*"] {
        let rendered = render_loaded(&service, &mask(paths), &checkpoints[1], PartCursor::START);
        assert_eq!(rendered.len(), 1, "{paths}");
        let part = &rendered[0].0;
        assert_eq!(part.part_index(), 0);
        assert!(part.is_last());
        assert!(!part.events_continue() && !part.objects_continue());
        assert_eq!(part.total_transactions, Some(5));
        assert_eq!(
            part.first_tx_sequence_number,
            Some(checkpoints[1].summary.network_total_transactions - 5)
        );
        assert_eq!(
            part.digest(),
            checkpoints[1].summary.digest().to_string(),
            "{paths}"
        );
        // Only masks that select transactions set where they start.
        assert_eq!(
            part.first_tx_index,
            (paths != "sequence_number,digest").then_some(0),
            "{paths}"
        );
    }
    assert_parts_carry(
        &parts(&render_loaded(
            &service,
            &mask(FULL_MASK),
            &checkpoints[1],
            PartCursor::START,
        )),
        &checkpoints[1],
    );
}

#[test]
fn large_transactions_spill_events_then_objects() {
    let service = service(TARGET);
    let checkpoints = checkpoints();
    let rendered = render_loaded(
        &service,
        &mask(FULL_MASK),
        &checkpoints[1],
        PartCursor::START,
    );
    assert!(rendered.len() > 4);
    let spilled = assert_parts_carry(&parts(&rendered), &checkpoints[1]);
    // The transaction with large events and objects, and the one with large objects.
    assert_eq!(spilled, BTreeSet::from([1, 3]));
    // Both continuation kinds occur.
    assert!(rendered.iter().any(|(_, next)| matches!(
        next,
        Some(PartCursor {
            position: PartPosition::Events { .. },
            ..
        })
    )));
    assert!(rendered.iter().any(|(_, next)| matches!(
        next,
        Some(PartCursor {
            position: PartPosition::Objects { .. },
            ..
        })
    )));
    // Small transactions share parts.
    let small = render_loaded(
        &service,
        &mask(FULL_MASK),
        &checkpoints[0],
        PartCursor::START,
    );
    assert!(small.len() < checkpoints[0].transactions.len());
    assert_parts_carry(&parts(&small), &checkpoints[0]);
}

/// Masks that split a checkpoint in different ways: whole transactions, spilled events and
/// objects, events whose JSON renders, objects alone, contents entries alone, and transactions
/// without events or objects.
const SPLIT_MASKS: [&str; 7] = [
    FULL_MASK,
    "objects",
    "transactions.events.events",
    "transactions.events.events.json",
    "*",
    "contents",
    "transactions.effects",
];

/// Renders `checkpoint` from memory and from the store, from its start and from every cursor a
/// part leaves, and checks that both sources render the same parts and that a stream resumed at
/// a cursor renders the parts that followed it.
fn render_from_every_cursor(
    service: &RpcService,
    mask: &PartsReadMask,
    checkpoint: &Checkpoint,
    context: &str,
) {
    let rendered = render_loaded(service, mask, checkpoint, PartCursor::START);
    assert_eq!(
        render_stored(service, mask, checkpoint, PartCursor::START),
        rendered,
        "{context}: stored"
    );
    for (index, (_, next)) in rendered.iter().enumerate() {
        let Some(next) = *next else { continue };
        let rest = &rendered[index + 1..];
        assert_eq!(
            render_loaded(service, mask, checkpoint, next),
            rest,
            "{context}: loaded, resumed after part {index}"
        );
        assert_eq!(
            render_stored(service, mask, checkpoint, next),
            rest,
            "{context}: stored, resumed after part {index}"
        );
    }
}

/// Every mask and target splits a checkpoint the same from memory and from the store, from its
/// start and from every point a part leaves off at. The fixture spills events and objects, and
/// its last checkpoint has events whose JSON renders from a package the store holds.
#[test]
fn every_resume_point_renders_alike_from_memory_and_store() {
    let fixtures = [
        v2_checkpoint_rendering::checkpoints_with_json_events(),
        vec![TestCheckpointBuilder::new(0).build_checkpoint()],
    ];
    for checkpoints in &fixtures {
        for target in [1, 500, 2_000, TARGET, 20_000] {
            let mut store = StubStore::with_checkpoints(checkpoints.clone());
            store.objects.push(v2_checkpoint_rendering::event_package());
            let service = service_with(store, target);
            for paths in SPLIT_MASKS {
                let mask = mask(paths);
                for checkpoint in checkpoints {
                    let context = format!(
                        "checkpoint {}, {paths}, target {target}",
                        checkpoint.summary.sequence_number
                    );
                    render_from_every_cursor(&service, &mask, checkpoint, &context);
                }
            }
        }
    }
}

/// Which events carry JSON depends on the request's JSON budget, not on where its parts split:
/// a part that leaves a transaction or an event to the next part gives back the budget it spent
/// rendering it.
#[test]
fn json_budget_does_not_depend_on_part_boundaries() {
    let checkpoints = v2_checkpoint_rendering::checkpoints_with_json_events();
    let checkpoint = checkpoints.last().unwrap();
    let mask = mask("transactions.events.events.json");
    let mut store = StubStore::with_checkpoints(checkpoints.clone());
    store.objects.push(v2_checkpoint_rendering::event_package());
    let mut service = store.with_ledger_indexes().into_service();
    let mut json_rendered = |budget: usize, target: usize| -> Vec<bool> {
        service.with_config(crate::Config {
            checkpoint_part_target_size: Some(target),
            max_json_move_value_response_size: Some(budget),
            ..Default::default()
        });
        render_loaded(&service, &mask, checkpoint, PartCursor::START)
            .iter()
            .flat_map(|(part, _)| {
                let started = part
                    .transactions
                    .iter()
                    .flat_map(|transaction| transaction.events.iter())
                    .flat_map(|events| events.events.iter());
                started.chain(part.continuation_events.iter())
            })
            .map(|event| event.json.is_some())
            .collect()
    };
    let mut ran_out_partway = false;
    // Budgets that run out at each event, and targets that split the checkpoint at each event
    // and between its two transactions.
    for budget in (0..=50).map(|step| step * 10) {
        let one_part = json_rendered(budget, 1 << 30);
        ran_out_partway |= one_part.contains(&true) && one_part.contains(&false);
        for target in (1..=80).map(|step| step * 25).chain([1]) {
            assert_eq!(
                json_rendered(budget, target),
                one_part,
                "budget {budget}, target {target}"
            );
        }
    }
    assert!(ran_out_partway);
}

#[test]
fn objects_only_parts_split_without_transactions() {
    let service = service(TARGET);
    let checkpoint = &checkpoints()[1];
    let rendered = render_loaded(&service, &mask("objects"), checkpoint, PartCursor::START);
    assert!(rendered.len() > 2);
    let mut received = BTreeSet::new();
    for (part, _) in &rendered {
        assert!(part.transactions.is_empty() && part.contents.is_none());
        assert!(part.first_tx_index.is_none());
        received.extend(part_objects(part));
    }
    let expected = (0..checkpoint.transactions.len())
        .flat_map(|index| expected_keys(checkpoint, index))
        .collect::<BTreeSet<_>>();
    assert_eq!(received, expected);
}

#[test]
fn read_masks() {
    let service = service(4 * 1024 * 1024);
    let checkpoint = &checkpoints()[1];
    for (paths, valid) in [
        ("*", true),
        ("transactions", true),
        ("transactions.events", true),
        ("contents", true),
        ("contents.transactions.signatures.bcs", true),
        ("transactions.events.bcs", false),
        ("transactions.events.bcs.value", false),
        ("contents.bcs", false),
        ("no_such_field", false),
    ] {
        let result = validate_parts_read_mask(Some(FieldMask::from_str(paths)));
        match result {
            Ok(_) => assert!(valid, "{paths} is invalid"),
            Err(error) => {
                assert!(!valid, "{paths} is valid");
                assert_eq!(error.code(), tonic::Code::InvalidArgument, "{paths}");
            }
        }
    }

    // Parent masks reach transactions.events.bcs without returning it.
    for paths in ["*", "transactions", "transactions.events"] {
        let rendered = render_loaded(&service, &mask(paths), checkpoint, PartCursor::START);
        let transaction = &rendered[0].0.transactions[1];
        let events = transaction.events.as_ref().unwrap();
        assert!(events.bcs.is_none(), "{paths}");
        assert_eq!(events.events.len(), 30, "{paths}");
    }

    // The default mask; framing fields whatever the mask.
    let default = validate_parts_read_mask(None).unwrap();
    let part = &render_loaded(&service, &default, checkpoint, PartCursor::START)[0].0;
    assert!(part.digest.is_some() && part.summary.is_none() && part.contents.is_none());
    assert!(part.transactions.is_empty() && part.objects.is_none());
    assert_eq!(part.total_transactions, Some(5));
    assert!(part.is_last.is_some() && part.part_index.is_some());

    // `contents` sets its version on part 0 whatever subfield the mask selects.
    let part = &render_loaded(
        &service,
        &mask("contents.transactions.transaction"),
        checkpoint,
        PartCursor::START,
    )[0]
    .0;
    let contents = part.contents.as_ref().unwrap();
    assert_eq!(contents.version, Some(1));
    assert!(contents.digest.is_none());
    assert_eq!(contents.transactions.len(), 5);
    assert!(contents.transactions[0].transaction.is_some());
    assert!(contents.transactions[0].effects.is_none());
}

#[test]
fn cursors_that_name_no_point_of_the_checkpoint_are_refused() {
    let service = service(TARGET);
    let checkpoint = &checkpoints()[1];
    let summary = || VerifiedCheckpoint::new_unchecked(checkpoint.summary.clone());
    let cursor = |position| PartCursor {
        next_part_index: 1,
        position,
    };
    for position in [
        // Past the last transaction.
        PartPosition::Transaction { index: 5 },
        // Events of a transaction with too few, or none.
        PartPosition::Events {
            transaction_index: 1,
            next_event_index: 30,
        },
        PartPosition::Events {
            transaction_index: 0,
            next_event_index: 0,
        },
        // Objects past the last.
        PartPosition::Objects {
            transaction_index: 3,
            next_object_index: 1_000,
        },
    ] {
        let error = StoredCheckpointParts::open(&service, summary(), cursor(position))
            .err()
            .unwrap_or_else(|| panic!("{position:?} is accepted"));
        assert_eq!(error.code(), tonic::Code::InvalidArgument, "{position:?}");
    }
    for (paths, position) in [
        // A mask that does not select what the cursor continues.
        (
            "objects",
            PartPosition::Events {
                transaction_index: 1,
                next_event_index: 0,
            },
        ),
        (
            "transactions.digest",
            PartPosition::Objects {
                transaction_index: 3,
                next_object_index: 0,
            },
        ),
        // A mask that sends one part.
        ("digest", PartPosition::Transaction { index: 1 }),
    ] {
        let error = check_part_cursor_mask(&mask(paths), 1, position)
            .err()
            .unwrap_or_else(|| panic!("{paths} {position:?} is accepted"));
        assert_eq!(
            error.code(),
            tonic::Code::InvalidArgument,
            "{paths} {position:?}"
        );
    }
}

async fn get_parts(
    service: &RpcService,
    request: GetCheckpointPartsRequest,
) -> Result<Vec<sui_rpc::proto::sui::rpc::v2beta::GetCheckpointPartsResponse>, RpcError> {
    let stream = get_checkpoint_parts(service.clone(), request).await?;
    stream.collect::<Vec<_>>().await.into_iter().collect()
}

fn get_request(
    checkpoint_id: Option<CheckpointId>,
    paths: &str,
    resume_token: Option<bytes::Bytes>,
) -> GetCheckpointPartsRequest {
    let mut request = GetCheckpointPartsRequest::default();
    request.checkpoint_id = checkpoint_id;
    request.read_mask = Some(FieldMask::from_str(paths));
    request.resume_token = resume_token;
    request
}

#[tokio::test]
async fn get_checkpoint_parts_streams_and_resumes() {
    let service = service(TARGET);
    let checkpoints = checkpoints();
    let checkpoint = &checkpoints[1];
    let by_sequence_number = get_parts(
        &service,
        get_request(Some(CheckpointId::SequenceNumber(1)), FULL_MASK, None),
    )
    .await
    .unwrap();
    let received = by_sequence_number
        .iter()
        .map(|response| response.part.clone().unwrap())
        .collect::<Vec<_>>();
    assert_parts_carry(&received, checkpoint);
    // Every frame but the last carries a token.
    for (index, response) in by_sequence_number.iter().enumerate() {
        assert_eq!(
            response.resume_token.is_none(),
            index + 1 == by_sequence_number.len()
        );
    }

    let by_digest = get_parts(
        &service,
        get_request(
            Some(CheckpointId::Digest(
                checkpoint.summary.digest().to_string(),
            )),
            FULL_MASK,
            None,
        ),
    )
    .await
    .unwrap();
    assert_eq!(by_digest, by_sequence_number);
    let latest = get_parts(&service, get_request(None, "sequence_number", None))
        .await
        .unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].part.as_ref().unwrap().sequence_number, Some(2));

    // Resuming from any frame's token, with or without the checkpoint named, sends the rest.
    for (index, response) in by_sequence_number.iter().enumerate() {
        let Some(token) = &response.resume_token else {
            continue;
        };
        for checkpoint_id in [None, Some(CheckpointId::SequenceNumber(1))] {
            let resumed = get_parts(
                &service,
                get_request(checkpoint_id, FULL_MASK, Some(token.clone())),
            )
            .await
            .unwrap();
            assert_eq!(resumed, by_sequence_number[index + 1..]);
        }
    }

    // A token that resumes in another checkpoint than the one named, or that no stream minted.
    let token = by_sequence_number[0].resume_token.clone().unwrap();
    for (checkpoint_id, token) in [
        (Some(CheckpointId::SequenceNumber(2)), token.clone()),
        (
            Some(CheckpointId::Digest(
                checkpoints[0].summary.digest().to_string(),
            )),
            token,
        ),
        (None, bytes::Bytes::from_static(&[0xff, 0x01])),
        (
            None,
            ResumeToken {
                ordering: Ordering::Descending,
                point: ResumePoint::Exhausted,
            }
            .encode(),
        ),
    ] {
        let error = get_parts(&service, get_request(checkpoint_id, FULL_MASK, Some(token)))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
    }

    // An invalid digest fails the call before its stream starts, as the other malformed
    // requests do.
    let invalid_digest = get_request(
        Some(CheckpointId::Digest("not a digest".to_owned())),
        FULL_MASK,
        None,
    );
    let Err(error) = get_checkpoint_parts(service.clone(), invalid_digest).await else {
        panic!("a request with an invalid digest starts a stream");
    };
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    // A token at the start of the checkpoint, as listings in either order mint between
    // checkpoints, sends all of it.
    for ordering in [Ordering::Ascending, Ordering::Descending] {
        let token = ResumeToken {
            ordering,
            point: ResumePoint::Start { checkpoint: 1 },
        }
        .encode();
        let resumed = get_parts(&service, get_request(None, FULL_MASK, Some(token)))
            .await
            .unwrap();
        let parts = resumed
            .iter()
            .map(|response| response.part.clone().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(parts, received, "{ordering:?}");
    }
}

#[tokio::test]
async fn get_checkpoint_parts_refuses_pruned_and_missing_checkpoints() {
    let service = service_with(
        StubStore {
            lowest_available_checkpoint: 1,
            ..StubStore::with_checkpoints(checkpoints())
        },
        TARGET,
    );
    let error = get_parts(
        &service,
        get_request(Some(CheckpointId::SequenceNumber(0)), FULL_MASK, None),
    )
    .await
    .unwrap_err();
    assert_below_serving_floor_error(error, 1);
    let error = get_parts(
        &service,
        get_request(Some(CheckpointId::SequenceNumber(9)), FULL_MASK, None),
    )
    .await
    .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
}

fn list_request(paths: &str, ordering: Ordering) -> ListCheckpointPartsRequest {
    let mut options = ProtoQueryOptions::default();
    options.ordering = Some(match ordering {
        Ordering::Ascending => ProtoOrdering::Ascending as i32,
        Ordering::Descending => ProtoOrdering::Descending as i32,
    });
    let mut request = ListCheckpointPartsRequest::default();
    request.read_mask = Some(FieldMask::from_str(paths));
    request.options = Some(options);
    request
}

async fn list_parts(
    service: &RpcService,
    request: ListCheckpointPartsRequest,
) -> (Vec<ListCheckpointPartsResponse>, Option<RpcError>) {
    let stream = match list_checkpoint_parts(service.clone(), request).await {
        Ok(stream) => stream,
        Err(error) => return (Vec::new(), Some(error)),
    };
    let mut frames = Vec::new();
    let results = stream.collect::<Vec<_>>().await;
    for result in results {
        match result {
            Ok(frame) => frames.push(frame),
            Err(error) => return (frames, Some(error)),
        }
    }
    (frames, None)
}

async fn list_ok(
    service: &RpcService,
    request: ListCheckpointPartsRequest,
) -> Vec<ListCheckpointPartsResponse> {
    let (frames, error) = list_parts(service, request).await;
    assert!(error.is_none(), "{error:?}");
    frames
}

fn cursor(watermark: &Watermark) -> CursorToken {
    CursorToken::decode(watermark.cursor.as_ref().unwrap()).unwrap()
}

fn end_reason(frames: &[ListCheckpointPartsResponse]) -> Option<QueryEndReason> {
    frames.last().unwrap().end.as_ref().map(|end| end.reason())
}

/// The checkpoints a listing's parts belong to, one entry per checkpoint, in order.
fn listed_checkpoints(frames: &[ListCheckpointPartsResponse]) -> Vec<u64> {
    let mut checkpoints = Vec::new();
    for part in frames.iter().filter_map(|frame| frame.part.as_ref()) {
        if part.is_last() {
            checkpoints.push(part.sequence_number.unwrap());
        }
    }
    checkpoints
}

#[tokio::test]
async fn list_checkpoint_parts_in_either_order() {
    let service = service(TARGET);
    let checkpoints = checkpoints();
    for ordering in [Ordering::Ascending, Ordering::Descending] {
        let frames = list_ok(&service, list_request(FULL_MASK, ordering)).await;
        let expected = match ordering {
            Ordering::Ascending => vec![0, 1, 2],
            Ordering::Descending => vec![2, 1, 0],
        };
        assert_eq!(listed_checkpoints(&frames), expected, "{ordering:?}");
        assert_eq!(
            end_reason(&frames),
            Some(match ordering {
                Ordering::Ascending => QueryEndReason::LedgerTip,
                Ordering::Descending => QueryEndReason::CheckpointBound,
            })
        );
        // Every frame carries a watermark and a token, and the parts of each checkpoint
        // reassemble it, in ascending part order.
        for checkpoint in &checkpoints {
            let parts = frames
                .iter()
                .filter_map(|frame| frame.part.clone())
                .filter(|part| part.sequence_number == Some(checkpoint.summary.sequence_number))
                .collect::<Vec<_>>();
            assert_parts_carry(&parts, checkpoint);
        }
        let direction_cp = |cp: u64| match ordering {
            Ordering::Ascending => cp,
            Ordering::Descending => cp + 1,
        };
        for frame in &frames {
            let watermark = frame.watermark.as_ref().unwrap();
            assert!(frame.resume_token.is_some());
            let Some(part) = &frame.part else { continue };
            let checkpoint = part.sequence_number.unwrap();
            // The watermark stays before the checkpoint until its last part.
            let expected = if part.is_last() {
                CursorToken::item(Position::Checkpoints { checkpoint })
            } else {
                CursorToken::boundary(Position::Checkpoints {
                    checkpoint: direction_cp(checkpoint),
                })
            };
            assert_eq!(cursor(watermark), expected);
            if part.is_last() {
                assert_eq!(watermark.checkpoint, Some(checkpoint));
            }
        }
    }
}

#[tokio::test]
async fn list_checkpoint_parts_limit_counts_checkpoints() {
    let service = service(TARGET);
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.options.as_mut().unwrap().limit = Some(2);
    let frames = list_ok(&service, request).await;
    assert_eq!(listed_checkpoints(&frames), vec![0, 1]);
    // The limit's end rides on the last part of the last checkpoint.
    let last = frames.last().unwrap();
    assert!(last.part.as_ref().unwrap().is_last());
    assert_eq!(end_reason(&frames), Some(QueryEndReason::ItemLimit));
    assert!(
        frames[..frames.len() - 1]
            .iter()
            .all(|frame| frame.end.is_none())
    );

    // Its cursor pages on, in this listing and in `ListCheckpoints`.
    let after = last.watermark.as_ref().unwrap().cursor.clone().unwrap();
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.options.as_mut().unwrap().after = Some(after.clone());
    let frames = list_ok(&service, request).await;
    assert_eq!(listed_checkpoints(&frames), vec![2]);

    let mut options = ProtoQueryOptions::default();
    options.after = Some(after);
    let mut request = ListCheckpointsRequest::default();
    request.options = Some(options);
    let response = <RpcService as sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService>::list_checkpoints(
        &service,
        tonic::Request::new(request),
    )
    .await
    .unwrap()
    .into_inner()
    .collect::<Vec<_>>()
    .await;
    let listed = response
        .iter()
        .filter_map(|frame| frame.as_ref().unwrap().checkpoint.as_ref())
        .map(|checkpoint| checkpoint.sequence_number())
        .collect::<Vec<_>>();
    assert_eq!(listed, vec![2]);
}

/// A listing resumed from any frame's token, progress-only frames included, sends the parts and
/// tokens that followed that frame, filtered or not, in either order.
#[tokio::test]
async fn list_checkpoint_parts_resumes_from_any_frame() {
    let service = service(TARGET);
    // Sender 2 sends only in checkpoint 1.
    for filter in [None, Some(sender_filter(2))] {
        for ordering in [Ordering::Ascending, Ordering::Descending] {
            let request = || {
                let mut request = list_request(FULL_MASK, ordering);
                request.filter = filter.clone();
                request
            };
            let frames = list_ok(&service, request()).await;
            for (index, frame) in frames.iter().enumerate() {
                let mut resumed_request = request();
                resumed_request.resume_token = frame.resume_token.clone();
                let resumed = list_ok(&service, resumed_request).await;
                let sent = |frames: &[ListCheckpointPartsResponse]| {
                    frames
                        .iter()
                        .map(|frame| (frame.part.clone(), frame.resume_token.clone()))
                        .filter(|(part, _)| part.is_some())
                        .collect::<Vec<_>>()
                };
                let context = format!("{ordering:?}, filtered {}", filter.is_some());
                assert_eq!(
                    sent(&resumed),
                    sent(&frames[index + 1..]),
                    "{context}: resumed after frame {index}"
                );
                assert_eq!(end_reason(&resumed), end_reason(&frames), "{context}");
            }
        }
    }
}

/// A service whose checkpoint parts requests each read about `read_budget` bytes from the store.
fn service_with_read_budget(read_budget: usize) -> RpcService {
    let mut service = service(TARGET);
    service.with_config(crate::Config {
        checkpoint_part_target_size: Some(TARGET),
        checkpoint_parts_read_budget: Some(read_budget),
        ..Default::default()
    });
    service
}

/// A `GetCheckpointParts` request ends after the part that spends its read budget, and a client
/// that resumes with the last part's token receives the whole checkpoint, however much larger
/// than the budget it is.
#[tokio::test]
async fn get_checkpoint_parts_ends_at_the_read_budget() {
    let request = |resume_token| {
        get_request(
            Some(CheckpointId::SequenceNumber(1)),
            FULL_MASK,
            resume_token,
        )
    };
    let whole = get_parts(&service(TARGET), request(None))
        .await
        .unwrap()
        .into_iter()
        .map(|response| response.part.unwrap())
        .collect::<Vec<_>>();
    for read_budget in [1, 20_000, usize::MAX] {
        let service = service_with_read_budget(read_budget);
        let mut received = Vec::new();
        let mut token = None;
        let mut calls = 0;
        loop {
            let responses = get_parts(&service, request(token.take())).await.unwrap();
            calls += 1;
            token = responses
                .last()
                .expect("every request sends a part")
                .resume_token
                .clone();
            received.extend(responses.into_iter().map(|response| response.part.unwrap()));
            if token.is_none() {
                break;
            }
        }
        // A part ends early once it has read the budget, so budgeted parts split differently.
        assert_parts_carry(&received, &checkpoints()[1]);
        match read_budget {
            1 => assert_eq!(calls, received.len(), "one part per request"),
            usize::MAX => assert_eq!((calls, &received), (1, &whole)),
            _ => assert!(1 < calls && calls < received.len(), "{calls} requests"),
        }
    }
}

/// A listing ends with `ITEM_LIMIT` after the part that spends its read budget, partway through a
/// checkpoint when the budget runs out there, and a client that resumes with the final frame's
/// token receives every transaction, event and object of each checkpoint once, in order.
#[tokio::test]
async fn list_checkpoint_parts_ends_at_the_read_budget() {
    let checkpoints = checkpoints();
    for ordering in [Ordering::Ascending, Ordering::Descending] {
        let listed =
            listed_checkpoints(&list_ok(&service(TARGET), list_request(FULL_MASK, ordering)).await);
        for read_budget in [1, 20_000] {
            let service = service_with_read_budget(read_budget);
            let mut received: Vec<(u64, Vec<CheckpointPart>)> = Vec::new();
            let mut stopped_partway = false;
            let mut token = None;
            loop {
                let mut request = list_request(FULL_MASK, ordering);
                request.resume_token = token.take();
                let frames = list_ok(&service, request).await;
                for part in frames.iter().filter_map(|frame| frame.part.clone()) {
                    match received.last_mut() {
                        Some((checkpoint, parts)) if *checkpoint == part.sequence_number() => {
                            parts.push(part)
                        }
                        _ => received.push((part.sequence_number(), vec![part])),
                    }
                }
                if end_reason(&frames) != Some(QueryEndReason::ItemLimit) {
                    break;
                }
                let last = frames.last().unwrap();
                let final_part = last
                    .part
                    .as_ref()
                    .expect("a read budget stop ends on a part");
                stopped_partway |= !final_part.is_last();
                token = last.resume_token.clone();
            }
            let context = format!("{ordering:?}, read budget {read_budget}");
            let order = received.iter().map(|(checkpoint, _)| *checkpoint);
            assert_eq!(order.collect::<Vec<_>>(), listed, "{context}");
            for (checkpoint, parts) in &received {
                assert_parts_carry(parts, &checkpoints[*checkpoint as usize]);
            }
            assert!(stopped_partway, "{context}");
        }
    }
}

/// The read budget counts what a request reads from the store, not what it sends, and it ends a
/// part as well as the request: a mask that renders only transaction digests still reads whole
/// transactions, so its part ends after the transaction that spends the budget.
#[tokio::test]
async fn read_budget_counts_store_reads_not_rendered_bytes() {
    let read_budget = 1_000;
    let frames = list_ok(
        &service_with_read_budget(read_budget),
        list_request("transactions.digest", Ordering::Ascending),
    )
    .await;
    let parts = frames
        .iter()
        .filter_map(|frame| frame.part.as_ref())
        .collect::<Vec<_>>();
    let [part] = parts[..] else {
        panic!("{} parts", parts.len());
    };
    assert!(prost::Message::encoded_len(part) < read_budget);
    assert_eq!(part.sequence_number, Some(0));
    assert_eq!(part.transactions.len(), 1, "checkpoint 0 holds five");
    assert!(!part.is_last());
    assert_eq!(end_reason(&frames), Some(QueryEndReason::ItemLimit));
}

/// A listing whose read budget each transaction spends sends one transaction per request, and
/// the requests together send every transaction in order.
#[tokio::test]
async fn narrow_masks_resume_one_transaction_at_a_time() {
    let service = service_with_read_budget(1);
    let mut received = Vec::new();
    let mut token = None;
    loop {
        let mut request = list_request("transactions.digest", Ordering::Ascending);
        request.resume_token = token.take();
        let frames = list_ok(&service, request).await;
        if end_reason(&frames) != Some(QueryEndReason::ItemLimit) {
            assert!(frames.iter().all(|frame| frame.part.is_none()));
            break;
        }
        let [frame] = &frames[..] else {
            panic!("{} frames", frames.len());
        };
        let part = frame.part.as_ref().unwrap();
        let [transaction] = &part.transactions[..] else {
            panic!("{} transactions", part.transactions.len());
        };
        received.push(transaction.digest().to_owned());
        token = frame.resume_token.clone();
    }
    let expected = checkpoints()
        .iter()
        .flat_map(|checkpoint| checkpoint.transactions.iter())
        .map(|transaction| transaction.effects.transaction_digest().to_string())
        .collect::<Vec<_>>();
    assert_eq!(received, expected);
}

/// A part reads no more of a transaction's objects once it has read the request's budget, however
/// little the objects render to: a mask that selects only object references sends at most one
/// store batch of objects per request when every batch spends the budget, and the requests
/// together send every object of every transaction in order.
#[tokio::test]
async fn narrow_object_masks_resume_one_object_batch_at_a_time() {
    let service = service_with_read_budget(1);
    let checkpoints = checkpoints();
    let checkpoint = &checkpoints[1];
    let mut received = Vec::new();
    let mut requests = 0;
    let mut token = None;
    loop {
        let request = get_request(
            Some(CheckpointId::SequenceNumber(1)),
            "objects.objects.object_id,objects.objects.version",
            token.take(),
        );
        let responses = get_parts(&service, request).await.unwrap();
        requests += 1;
        let [response] = &responses[..] else {
            panic!("{} parts", responses.len());
        };
        let objects = part_objects(response.part.as_ref().unwrap());
        assert!((1..=OBJECT_READ_BATCH).contains(&objects.len()));
        received.extend(objects);
        token = response.resume_token.clone();
        if token.is_none() {
            break;
        }
    }
    let expected = (0..checkpoint.transactions.len())
        .flat_map(|index| expected_keys(checkpoint, index))
        .collect::<Vec<_>>();
    assert_eq!(received, expected);
    assert!(
        requests > checkpoint.transactions.len(),
        "a transaction's objects span requests"
    );
}

/// A transaction whose message needs its objects reads them all before it renders, so a part
/// that has spent the request's budget on them still sends every one that fits.
#[tokio::test]
async fn objects_read_for_the_message_are_sent_whatever_the_read_budget() {
    let mut service = service(TARGET);
    service.with_config(crate::Config {
        checkpoint_part_target_size: Some(1 << 30),
        checkpoint_parts_read_budget: Some(1),
        ..Default::default()
    });
    let checkpoints = checkpoints();
    let checkpoint = &checkpoints[1];
    let mut token = None;
    for index in 0..checkpoint.transactions.len() {
        let request = get_request(
            Some(CheckpointId::SequenceNumber(1)),
            "transactions.effects,objects.objects.object_id,objects.objects.version",
            token.take(),
        );
        let responses = get_parts(&service, request).await.unwrap();
        let [response] = &responses[..] else {
            panic!("{} parts", responses.len());
        };
        let part = response.part.as_ref().unwrap();
        assert_eq!(part.transactions.len(), 1, "transaction {index}");
        assert_eq!(part_objects(part), expected_keys(checkpoint, index));
        assert!(!part.objects_continue());
        token = response.resume_token.clone();
    }
    assert!(token.is_none(), "the last transaction ends the checkpoint");
}

#[tokio::test]
async fn list_checkpoint_parts_refuses_conflicting_tokens() {
    let service = service(TARGET);
    let frames = list_ok(&service, list_request(FULL_MASK, Ordering::Ascending)).await;
    let token = frames[0].resume_token.clone().unwrap();

    // The token takes the place of the start cursor.
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.resume_token = Some(token.clone());
    request.options.as_mut().unwrap().after =
        Some(CursorToken::boundary(Position::Checkpoints { checkpoint: 0 }).encode());
    let (_, error) = list_parts(&service, request).await;
    assert_eq!(error.unwrap().code(), tonic::Code::InvalidArgument);

    // The far cursor still applies.
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.resume_token = Some(token.clone());
    request.options.as_mut().unwrap().before =
        Some(CursorToken::boundary(Position::Checkpoints { checkpoint: 2 }).encode());
    let resumed = list_ok(&service, request).await;
    assert!(
        listed_checkpoints(&resumed)
            .iter()
            .all(|checkpoint| *checkpoint < 2)
    );
    assert_eq!(end_reason(&resumed), Some(QueryEndReason::CursorBound));

    // A token from the other ordering.
    let mut request = list_request(FULL_MASK, Ordering::Descending);
    request.resume_token = Some(token);
    let (_, error) = list_parts(&service, request).await;
    assert_eq!(error.unwrap().code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn list_checkpoint_parts_tokens_at_the_ends_of_the_ledger() {
    let service = service(TARGET);

    // After checkpoint 0, a descending listing is exhausted.
    let frames = list_ok(&service, list_request(FULL_MASK, Ordering::Descending)).await;
    let last = frames.last().unwrap();
    assert_eq!(
        ResumeToken::decode(last.resume_token.as_ref().unwrap())
            .unwrap()
            .point,
        ResumePoint::Exhausted
    );
    let mut request = list_request(FULL_MASK, Ordering::Descending);
    request.resume_token = last.resume_token.clone();
    let resumed = list_ok(&service, request).await;
    assert_eq!(resumed.len(), 1);
    assert!(resumed[0].part.is_none());
    assert!(resumed[0].end.is_some());

    // Past this server's tip, an ascending listing ends at the tip and hands the token back
    // unchanged; a descending listing is refused as above the latest available checkpoint.
    for point in [
        ResumePoint::Start { checkpoint: 7 },
        ResumePoint::Partway {
            checkpoint: 7,
            cursor: PartCursor {
                next_part_index: 3,
                position: PartPosition::Transaction { index: 2 },
            },
        },
    ] {
        let token = ResumeToken {
            ordering: Ordering::Ascending,
            point,
        }
        .encode();
        let mut request = list_request(FULL_MASK, Ordering::Ascending);
        request.resume_token = Some(token.clone());
        let frames = list_ok(&service, request).await;
        assert_eq!(frames.len(), 1);
        assert_eq!(end_reason(&frames), Some(QueryEndReason::LedgerTip));
        assert_eq!(frames[0].resume_token, Some(token));

        let mut request = list_request(FULL_MASK, Ordering::Descending);
        request.resume_token = Some(
            ResumeToken {
                ordering: Ordering::Descending,
                point,
            }
            .encode(),
        );
        let (_, error) = list_parts(&service, request).await;
        let status = error.unwrap().into_status_proto();
        assert_eq!(status.code, tonic::Code::OutOfRange as i32);
    }
}

fn sender_filter(sender: u8) -> TransactionFilter {
    let mut literal = TransactionLiteral::default();
    literal.set_sender(sui_sdk_types::Address::from(
        TestCheckpointBuilder::derive_address(sender),
    ));
    let mut term = TransactionTerm::default();
    term.literals = vec![literal];
    let mut filter = TransactionFilter::default();
    filter.terms = vec![term];
    filter
}

#[tokio::test]
async fn filtered_listing_resumes_only_in_matching_checkpoints() {
    let service = service(TARGET);
    // Sender 2 sends only in checkpoint 1.
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.filter = Some(sender_filter(2));
    let frames = list_ok(&service, request).await;
    assert_eq!(listed_checkpoints(&frames), vec![1]);

    let partway = frames
        .iter()
        .filter_map(|frame| frame.resume_token.clone())
        .find(|token| {
            matches!(
                ResumeToken::decode(token).unwrap().point,
                ResumePoint::Partway { .. }
            )
        })
        .unwrap();
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.filter = Some(sender_filter(2));
    request.resume_token = Some(partway.clone());
    let resumed = list_ok(&service, request).await;
    assert_eq!(listed_checkpoints(&resumed), vec![1]);

    // Sender 0 sends only in checkpoint 0, so the token resumes in a checkpoint that does not
    // match.
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.filter = Some(sender_filter(0));
    request.resume_token = Some(partway);
    let (_, error) = list_parts(&service, request).await;
    assert_eq!(error.unwrap().code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn list_checkpoint_parts_below_the_floor_is_pruned() {
    let service = service_with(
        StubStore {
            lowest_available_checkpoint: 1,
            ..StubStore::with_checkpoints(checkpoints())
        },
        TARGET,
    );
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.start_checkpoint = Some(0);
    let (_, error) = list_parts(&service, request).await;
    assert_below_serving_floor_error(error.unwrap(), 1);

    // An open-ended listing starts at the floor.
    let frames = list_ok(&service, list_request(FULL_MASK, Ordering::Ascending)).await;
    assert_eq!(listed_checkpoints(&frames), vec![1, 2]);
}

/// A descending listing that resumes partway through the lowest checkpoint this server keeps
/// finishes it before it fails at the floor, and a limit of one ends with it.
#[tokio::test]
async fn descending_listing_resumes_partway_through_the_floor_checkpoint() {
    let service = service_with(
        StubStore {
            lowest_available_checkpoint: 1,
            ..StubStore::with_checkpoints(checkpoints())
        },
        TARGET,
    );
    let (frames, error) = list_parts(&service, list_request(FULL_MASK, Ordering::Descending)).await;
    assert_below_serving_floor_error(error.unwrap(), 1);
    let (index, partway) = frames
        .iter()
        .enumerate()
        .find_map(|(index, frame)| {
            let token = frame.resume_token.clone()?;
            matches!(
                ResumeToken::decode(&token).unwrap().point,
                ResumePoint::Partway { checkpoint: 1, .. }
            )
            .then_some((index, token))
        })
        .unwrap();
    let rest_of_checkpoint = frames[index + 1..]
        .iter()
        .filter_map(|frame| frame.part.clone())
        .collect::<Vec<_>>();

    let mut request = list_request(FULL_MASK, Ordering::Descending);
    request.resume_token = Some(partway.clone());
    let (resumed, error) = list_parts(&service, request).await;
    assert_below_serving_floor_error(error.unwrap(), 1);
    let resumed_parts = resumed
        .iter()
        .filter_map(|frame| frame.part.clone())
        .collect::<Vec<_>>();
    assert_eq!(resumed_parts, rest_of_checkpoint);
    // The frame before the error resumes below the floor.
    let last = resumed.last().unwrap();
    assert!(last.part.is_none());
    assert_eq!(last.watermark.as_ref().unwrap().checkpoint, Some(1));

    let mut request = list_request(FULL_MASK, Ordering::Descending);
    request.resume_token = Some(partway.clone());
    request.options.as_mut().unwrap().limit = Some(1);
    let resumed = list_ok(&service, request).await;
    assert_eq!(listed_checkpoints(&resumed), vec![1]);
    assert_eq!(end_reason(&resumed), Some(QueryEndReason::ItemLimit));

    // In a window whose explicit start is below the floor, a token partway through the floor
    // checkpoint or one above it fails at once, as the window does without the token.
    let above_floor = ResumeToken {
        ordering: Ordering::Descending,
        point: ResumePoint::Partway {
            checkpoint: 2,
            cursor: PartCursor {
                next_part_index: 1,
                position: PartPosition::Objects {
                    transaction_index: 0,
                    next_object_index: 1,
                },
            },
        },
    }
    .encode();
    for (paths, token) in [(FULL_MASK, partway), ("objects", above_floor)] {
        let mut request = list_request(paths, Ordering::Descending);
        request.start_checkpoint = Some(0);
        request.resume_token = Some(token);
        let (frames, error) = list_parts(&service, request).await;
        assert!(frames.is_empty());
        assert_below_serving_floor_error(error.unwrap(), 1);
    }
}

/// A token past this server's tip is checked against the request's bounds, and a listing whose
/// bounds end before the token ends at its bound, not at the tip.
#[tokio::test]
async fn past_tip_tokens_respect_the_request_bounds() {
    let service = service(TARGET);
    let token = |point| {
        ResumeToken {
            ordering: Ordering::Ascending,
            point,
        }
        .encode()
    };

    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.end_checkpoint = Some(3);
    request.resume_token = Some(token(ResumePoint::Partway {
        checkpoint: 7,
        cursor: PartCursor {
            next_part_index: 3,
            position: PartPosition::Transaction { index: 2 },
        },
    }));
    let (_, error) = list_parts(&service, request).await;
    assert_eq!(error.unwrap().code(), tonic::Code::InvalidArgument);

    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.end_checkpoint = Some(3);
    request.resume_token = Some(token(ResumePoint::Start { checkpoint: 7 }));
    let frames = list_ok(&service, request).await;
    assert_eq!(end_reason(&frames), Some(QueryEndReason::CheckpointBound));

    // A token past the tip that this read mask cannot resume is refused now, not handed back
    // for a retry that can never succeed.
    let mut request = list_request("summary", Ordering::Ascending);
    request.resume_token = Some(token(ResumePoint::Partway {
        checkpoint: 7,
        cursor: PartCursor {
            next_part_index: 1,
            position: PartPosition::Objects {
                transaction_index: 0,
                next_object_index: 0,
            },
        },
    }));
    let (_, error) = list_parts(&service, request).await;
    assert_eq!(error.unwrap().code(), tonic::Code::InvalidArgument);

    // A descending token past the tip is refused after the window's own checks, as
    // `ListCheckpoints` refuses a `before` cursor there: a window reaching below the floor is
    // pruned, an `end_checkpoint` past the tip is refused for that field, a window with an
    // `end_checkpoint`, even one just past the tip, is served from its end, and with
    // `end_checkpoint` unset the token's equivalent `before` cursor is refused.
    let service = service_with(
        StubStore {
            lowest_available_checkpoint: 1,
            ..StubStore::with_checkpoints(checkpoints())
        },
        TARGET,
    );
    let descending_past_tip = |start_checkpoint, end_checkpoint| {
        let mut request = list_request(FULL_MASK, Ordering::Descending);
        request.start_checkpoint = start_checkpoint;
        request.end_checkpoint = end_checkpoint;
        request.resume_token = Some(
            ResumeToken {
                ordering: Ordering::Descending,
                point: ResumePoint::Start { checkpoint: 7 },
            }
            .encode(),
        );
        request
    };
    let checkpoint_hi_exclusive = checkpoints().len() as u64;
    for (start_checkpoint, end_checkpoint) in [(Some(0), None), (None, Some(1))] {
        let (_, error) = list_parts(
            &service,
            descending_past_tip(start_checkpoint, end_checkpoint),
        )
        .await;
        assert_below_serving_floor_error(error.unwrap(), 1);
    }
    let (_, error) = list_parts(&service, descending_past_tip(None, Some(1_000))).await;
    assert_above_latest_available_error(
        error.unwrap(),
        "end_checkpoint",
        1_000,
        checkpoint_hi_exclusive,
    );
    let frames = list_ok(
        &service,
        descending_past_tip(Some(1), Some(checkpoint_hi_exclusive)),
    )
    .await;
    assert_eq!(listed_checkpoints(&frames), vec![2, 1]);
    let (_, error) = list_parts(&service, descending_past_tip(None, None)).await;
    assert_above_latest_available_error(error.unwrap(), "cursor", 8, checkpoint_hi_exclusive);
}

/// The error a request fails with as the call's status, before its stream starts.
async fn call_error(service: &RpcService, request: ListCheckpointPartsRequest) -> RpcError {
    list_checkpoint_parts(service.clone(), request)
        .await
        .err()
        .expect("the call fails before its stream starts")
}

/// A descending listing's far cursor is `after`, and a token partway through a checkpoint that
/// cursor excludes is refused.
#[tokio::test]
async fn descending_partway_token_outside_the_after_cursor_is_refused() {
    let service = service(TARGET);
    let frames = list_ok(&service, list_request(FULL_MASK, Ordering::Descending)).await;
    let partway = frames
        .iter()
        .filter_map(|frame| frame.resume_token.clone())
        .find(|token| {
            matches!(
                ResumeToken::decode(token).unwrap().point,
                ResumePoint::Partway { checkpoint: 1, .. }
            )
        })
        .unwrap();

    // An `after` item cursor at checkpoint 1 excludes checkpoint 1.
    let mut request = list_request(FULL_MASK, Ordering::Descending);
    request.resume_token = Some(partway.clone());
    request.options.as_mut().unwrap().after =
        Some(CursorToken::item(Position::Checkpoints { checkpoint: 1 }).encode());
    let error = call_error(&service, request).await;
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    // An `after` boundary at checkpoint 1 admits it, and the listing finishes it.
    let mut request = list_request(FULL_MASK, Ordering::Descending);
    request.resume_token = Some(partway);
    request.options.as_mut().unwrap().after =
        Some(CursorToken::boundary(Position::Checkpoints { checkpoint: 1 }).encode());
    let resumed = list_ok(&service, request).await;
    assert_eq!(listed_checkpoints(&resumed), vec![1]);
}

/// A partway token that the request's bounds or read mask refuse fails the call with
/// `INVALID_ARGUMENT` before the listing reads the ledger tip, so it fails that way even on a
/// server whose tip read fails.
#[tokio::test]
async fn bad_partway_tokens_are_refused_before_the_tip_read() {
    let mut service = StubStore::with_checkpoints(checkpoints()).into_service();
    service.with_config(crate::Config {
        checkpoint_part_target_size: Some(TARGET),
        ..Default::default()
    });
    let token = |cursor| {
        ResumeToken {
            ordering: Ordering::Ascending,
            point: ResumePoint::Partway {
                checkpoint: 1,
                cursor,
            },
        }
        .encode()
    };
    let objects_cursor = PartCursor {
        next_part_index: 1,
        position: PartPosition::Objects {
            transaction_index: 0,
            next_object_index: 0,
        },
    };

    // Without rpc indexes, a listing with a valid token fails at the tip read as not served
    // here.
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.resume_token = Some(token(objects_cursor));
    let (frames, error) = list_parts(&service, request).await;
    assert!(frames.is_empty());
    assert_eq!(error.unwrap().code(), tonic::Code::Unimplemented);

    // A token outside the request's range.
    let mut request = list_request(FULL_MASK, Ordering::Ascending);
    request.resume_token = Some(token(objects_cursor));
    request.start_checkpoint = Some(2);
    let error = call_error(&service, request).await;
    assert_eq!(error.code(), tonic::Code::InvalidArgument);

    // A token this read mask cannot resume.
    let mut request = list_request("summary", Ordering::Ascending);
    request.resume_token = Some(token(objects_cursor));
    let error = call_error(&service, request).await;
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
}

/// A partway token that the read mask cannot resume fails `GetCheckpointParts` with
/// `INVALID_ARGUMENT` before its stream starts, even for a checkpoint this server does not store.
#[tokio::test]
async fn get_checkpoint_parts_refuses_a_bad_partway_token_before_the_stream_starts() {
    let service = service(TARGET);
    let token = ResumeToken {
        ordering: Ordering::Ascending,
        point: ResumePoint::Partway {
            checkpoint: 999_999,
            cursor: PartCursor {
                next_part_index: 1,
                position: PartPosition::Objects {
                    transaction_index: 0,
                    next_object_index: 0,
                },
            },
        },
    }
    .encode();
    let request = get_request(
        Some(CheckpointId::SequenceNumber(999_999)),
        "summary",
        Some(token),
    );
    let error = get_checkpoint_parts(service, request)
        .await
        .err()
        .expect("the call fails before its stream starts");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
}

/// A token whose next part index reaches the largest one ends the stream with an error.
#[tokio::test]
async fn part_indices_past_the_largest_are_refused() {
    let service = service(TARGET);
    let token = ResumeToken {
        ordering: Ordering::Ascending,
        point: ResumePoint::Partway {
            checkpoint: 1,
            cursor: PartCursor {
                next_part_index: u32::MAX - 1,
                position: PartPosition::Transaction { index: 1 },
            },
        },
    }
    .encode();
    let error = get_parts(&service, get_request(None, FULL_MASK, Some(token)))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
}

/// With a mask of only `objects`, a part too small for any object still carries one.
#[test]
fn objects_only_parts_are_never_empty() {
    let service = service(1);
    let mask = mask("objects");
    for checkpoint in checkpoints() {
        for (part, _) in render_stored(&service, &mask, &checkpoint, PartCursor::START) {
            assert!(!part_objects(&part).is_empty(), "{part:?}");
        }
    }
}

/// A checkpoint without transactions is one part, which carries its framing and no transaction.
#[test]
fn a_checkpoint_without_transactions_is_one_part() {
    let checkpoint = TestCheckpointBuilder::new(0).build_checkpoint();
    let service = service_with(
        StubStore::with_checkpoints(vec![checkpoint.clone()]),
        TARGET,
    );
    let mask = mask(FULL_MASK);
    let loaded = render_loaded(&service, &mask, &checkpoint, PartCursor::START);
    let [(part, None)] = loaded.as_slice() else {
        panic!("{loaded:?}");
    };
    assert!(part.is_last());
    assert_eq!(part.total_transactions, Some(0));
    assert_eq!(part.first_tx_index, None);
    assert!(part.transactions.is_empty());
    assert!(part.objects.is_none());
    let contents = part.contents.as_ref().unwrap();
    assert!(contents.version.is_some());
    assert!(contents.transactions.is_empty());
}

/// Pruning that passes a checkpoint while its parts are read fails the stream as pruned.
#[tokio::test]
async fn pruning_during_a_parts_stream_fails_it_as_pruned() {
    let service = service_with(
        StubStore {
            pruned_to_during_reads: Some(2),
            ..StubStore::with_checkpoints(checkpoints())
        },
        TARGET,
    );
    let error = get_parts(
        &service,
        get_request(Some(CheckpointId::SequenceNumber(1)), "objects", None),
    )
    .await
    .unwrap_err();
    assert_below_serving_floor_error(error, 2);

    let service = service_with(
        StubStore {
            pruned_to_during_reads: Some(2),
            ..StubStore::with_checkpoints(checkpoints())
        },
        TARGET,
    );
    let (_, error) = list_parts(&service, list_request("objects", Ordering::Ascending)).await;
    assert_below_serving_floor_error(error.unwrap(), 2);
}

/// Each part is checked against the serving floor once its own reads finish, so pruning that
/// passes a checkpoint after its parts were read leaves them sent.
#[tokio::test]
async fn pruning_past_a_finished_checkpoint_leaves_its_parts_sent() {
    // Checkpoint 0 has no transactions, so the listing reads no object version until checkpoint
    // 1, and the floor reaches 1 after checkpoint 0 is sent, in the same chunk.
    let mut builder = TestCheckpointBuilder::new(0);
    let empty = builder.build_checkpoint();
    let mut builder = builder
        .start_transaction(0)
        .create_owned_object(1)
        .finish_transaction();
    let second = builder.build_checkpoint();
    let service = service_with(
        StubStore {
            pruned_to_during_reads: Some(1),
            ..StubStore::with_checkpoints(vec![empty, second])
        },
        TARGET,
    );
    let frames = list_ok(&service, list_request(FULL_MASK, Ordering::Ascending)).await;
    assert_eq!(listed_checkpoints(&frames), vec![0, 1]);
}

#[tokio::test]
async fn subscribe_checkpoint_parts_streams_parts_and_progress() {
    use sui_rpc::proto::sui::rpc::v2beta::subscription_service_server::SubscriptionService as _;

    let checkpoints = checkpoints();
    for filtered in [false, true] {
        let (sender, handle) = crate::subscription::SubscriptionService::build(
            &prometheus::Registry::new(),
            None,
            Some(1),
            None,
            Some(1),
            None,
        );
        let mut service = service(TARGET);
        service.with_subscription_service(handle);
        let mut request = SubscribeCheckpointPartsRequest::default();
        request.read_mask = Some(FieldMask::from_str(FULL_MASK));
        if filtered {
            // Sender 2 sends only in checkpoint 1.
            request.filter = Some(sender_filter(2));
        }
        let mut stream = service
            .subscribe_checkpoint_parts(tonic::Request::new(request))
            .await
            .unwrap()
            .into_inner();
        for checkpoint in &checkpoints {
            sender.send(Arc::new(checkpoint.clone())).unwrap();
        }
        drop(sender);
        let mut frames = Vec::new();
        while let Some(frame) = stream.next().await {
            frames.push(frame.unwrap());
        }

        // Every frame carries a watermark and a token.
        assert!(frames.iter().all(|frame| frame.watermark.is_some()));
        assert!(frames.iter().all(|frame| frame.resume_token.is_some()));
        let parts_of = |sequence_number: u64| {
            frames
                .iter()
                .filter_map(|frame| frame.part.clone())
                .filter(|part| part.sequence_number == Some(sequence_number))
                .collect::<Vec<_>>()
        };
        let matched: Vec<u64> = if filtered { vec![1] } else { vec![0, 1, 2] };
        for checkpoint in &checkpoints {
            let sequence_number = checkpoint.summary.sequence_number;
            let parts = parts_of(sequence_number);
            if matched.contains(&sequence_number) {
                assert_parts_carry(&parts, checkpoint);
            } else {
                assert!(parts.is_empty());
            }
        }
        if filtered {
            // A filtered stream starts and continues with progress-only frames.
            assert!(frames[0].part.is_none());
            assert!(frames.iter().any(|frame| frame.part.is_none()
                && cursor(frame.watermark.as_ref().unwrap()).kind == CursorKind::Boundary));
        } else {
            assert!(frames[0].part.is_some());
        }

        // A token from partway through a checkpoint finishes it with `GetCheckpointParts`, and
        // replays the rest of the stream with `ListCheckpointParts`.
        let (index, partway) = frames
            .iter()
            .enumerate()
            .find_map(|(index, frame)| {
                let token = frame.resume_token.clone()?;
                matches!(
                    ResumeToken::decode(&token).unwrap().point,
                    ResumePoint::Partway { checkpoint: 1, .. }
                )
                .then_some((index, token))
            })
            .unwrap();
        let rest_of_checkpoint = frames[index + 1..]
            .iter()
            .filter_map(|frame| frame.part.clone())
            .take_while(|part| part.sequence_number == Some(1))
            .collect::<Vec<_>>();
        let finished = get_parts(
            &service,
            get_request(None, FULL_MASK, Some(partway.clone())),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|response| response.part.unwrap())
        .collect::<Vec<_>>();
        assert_eq!(finished, rest_of_checkpoint);

        let mut request = list_request(FULL_MASK, Ordering::Ascending);
        request.resume_token = Some(partway);
        if filtered {
            request.filter = Some(sender_filter(2));
        }
        let replayed = list_ok(&service, request).await;
        let subscribed_parts = frames[index + 1..]
            .iter()
            .filter_map(|frame| frame.part.clone())
            .collect::<Vec<_>>();
        let replayed_parts = replayed
            .iter()
            .filter_map(|frame| frame.part.clone())
            .collect::<Vec<_>>();
        assert_eq!(replayed_parts, subscribed_parts, "filtered: {filtered}");
    }
}

/// Attaches a subscription service to `service`, and returns a closure that publishes
/// `checkpoints` to it, as certified checkpoints or as checkpoints this validator built before
/// the network certified them. Publishing drops the sender, which ends every subscription once it
/// has sent the checkpoints.
fn attach_subscription(
    service: &mut RpcService,
    checkpoints: &[Checkpoint],
    locally_built: bool,
) -> Box<dyn FnOnce()> {
    let registry = prometheus::Registry::new();
    let checkpoints = checkpoints.to_vec();
    let (publish, handle): (Box<dyn FnOnce()>, _) = if locally_built {
        let (sender, handle) =
            crate::subscription::SubscriptionService::build_for_locally_built_checkpoints(
                &registry,
                None,
                None,
                Some(1),
            );
        let publish = move || {
            for checkpoint in checkpoints {
                let checkpoint = sui_types::full_checkpoint_content::LocallyBuiltCheckpoint {
                    summary: checkpoint.summary.into_data(),
                    contents: checkpoint.contents,
                    transactions: checkpoint.transactions,
                    object_set: checkpoint.object_set,
                };
                sender.send(Arc::new(checkpoint)).unwrap();
            }
        };
        (Box::new(publish), handle)
    } else {
        let (sender, handle) = crate::subscription::SubscriptionService::build(
            &registry,
            None,
            None,
            None,
            Some(1),
            None,
        );
        let publish = move || {
            for checkpoint in checkpoints {
                sender.send(Arc::new(checkpoint)).unwrap();
            }
        };
        (Box::new(publish), handle)
    };
    service.with_subscription_service(handle);
    publish
}

/// The parts a `SubscribeCheckpointParts` stream sends for `checkpoints`, published as certified
/// checkpoints or as checkpoints this validator built before the network certified them, with a
/// part target that holds each checkpoint in one part.
async fn subscribed_parts(checkpoints: &[Checkpoint], locally_built: bool) -> Vec<CheckpointPart> {
    use sui_rpc::proto::sui::rpc::v2beta::subscription_service_server::SubscriptionService as _;

    let mut service = service(1 << 30);
    let publish = attach_subscription(&mut service, checkpoints, locally_built);
    let mut request = SubscribeCheckpointPartsRequest::default();
    request.read_mask = Some(FieldMask::from_str(FULL_MASK));
    let stream = service
        .subscribe_checkpoint_parts(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner();
    publish();
    stream
        .filter_map(|frame| async move { frame.unwrap().part })
        .collect()
        .await
}

/// A checkpoint this validator built before the network certified it streams the same part as
/// the certified checkpoint, without the signature. (With smaller parts the boundaries differ
/// too, since the signature takes room in part 0.)
#[tokio::test]
async fn locally_built_checkpoints_stream_parts_without_a_signature() {
    let checkpoints = checkpoints();
    let certified = subscribed_parts(&checkpoints, false).await;
    let locally_built = subscribed_parts(&checkpoints, true).await;
    assert!(certified.iter().any(|part| part.signature.is_some()));
    assert!(locally_built.iter().all(|part| part.signature.is_none()));
    let without_signature = certified
        .into_iter()
        .map(|mut part| {
            part.signature = None;
            part
        })
        .collect::<Vec<_>>();
    assert_eq!(locally_built, without_signature);
}

/// The size limit applies to the message sent, which for a listing adds a watermark to the
/// checkpoint.
#[tokio::test]
async fn legacy_checkpoint_size_limit_counts_the_response_envelope() {
    use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
    use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId as V2CheckpointId;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService as _;

    let service_with_limit = |max_checkpoint_message_size| {
        let mut service = StubStore::with_checkpoints(checkpoints())
            .with_ledger_indexes()
            .into_service();
        service.with_config(crate::Config {
            max_checkpoint_message_size: Some(max_checkpoint_message_size),
            ..Default::default()
        });
        service
    };
    let get_request = || {
        let mut request = GetCheckpointRequest::default();
        request.checkpoint_id = Some(V2CheckpointId::SequenceNumber(0));
        request.read_mask = Some(FieldMask::from_str("sequence_number,objects"));
        tonic::Request::new(request)
    };

    let response = service_with_limit(usize::MAX)
        .get_checkpoint(get_request())
        .await
        .unwrap()
        .into_inner();
    let response_size = prost::Message::encoded_len(&response);
    // The `GetCheckpoint` response fits, but a listing's frame adds a watermark to it.
    let service = service_with_limit(response_size);
    service.get_checkpoint(get_request()).await.unwrap();
    let mut request = ListCheckpointsRequest::default();
    request.read_mask = Some(FieldMask::from_str("sequence_number,objects"));
    let frames = service
        .list_checkpoints(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .collect::<Vec<_>>()
        .await;
    let error = frames.last().unwrap().clone().unwrap_err();
    assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    assert!(frames.iter().all(|frame| {
        frame
            .as_ref()
            .map_or(true, |frame| frame.checkpoint.is_none())
    }));
}

/// A message size limit large enough for checkpoints 0 and 2, too small for checkpoint 1 with its
/// objects.
const MESSAGE_SIZE_BELOW_CHECKPOINT_1: usize = 20_000;

/// The `ErrorInfo` of `error`, which must refuse a checkpoint as too large for one message.
fn checkpoint_too_large_info(error: &tonic::Status) -> sui_rpc::proto::google::rpc::ErrorInfo {
    assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    let status =
        <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(error.details()).unwrap();
    let info = status
        .details
        .iter()
        .find_map(|detail| {
            detail
                .to_msg::<sui_rpc::proto::google::rpc::ErrorInfo>()
                .ok()
        })
        .expect("error info");
    assert_eq!(info.reason, "RESPONSE_TOO_LARGE");
    info
}

/// `GetCheckpoint` refuses a checkpoint too large for one message, and `GetCheckpointParts` serves
/// it.
#[tokio::test]
async fn legacy_checkpoint_reads_refuse_checkpoints_too_large_for_one_message() {
    use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
    use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId as V2CheckpointId;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService as _;

    let mut service = StubStore::with_checkpoints(checkpoints()).into_service();
    service.with_config(crate::Config {
        max_checkpoint_message_size: Some(MESSAGE_SIZE_BELOW_CHECKPOINT_1),
        ..Default::default()
    });

    let mut request = GetCheckpointRequest::default();
    request.checkpoint_id = Some(V2CheckpointId::SequenceNumber(1));
    request.read_mask = Some(FieldMask::from_str("objects"));
    let error = service
        .get_checkpoint(tonic::Request::new(request))
        .await
        .unwrap_err();
    checkpoint_too_large_info(&error);

    let parts = get_parts(
        &service,
        get_request(Some(CheckpointId::SequenceNumber(1)), "objects", None),
    )
    .await
    .unwrap();
    assert!(!parts.is_empty());
}

/// Opens a v2 `SubscribeCheckpoints` stream, decoding its pre-encoded frames.
async fn subscribe_checkpoints(
    service: &RpcService,
    request: sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsRequest,
) -> impl futures::Stream<
    Item = Result<sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsResponse, tonic::Status>,
> {
    use prost::Message as _;
    service
        .subscribe_checkpoints(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .map(|frame| {
            frame.map(|frame| {
                sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsResponse::decode(
                    frame.encode_to_vec().as_slice(),
                )
                .unwrap()
            })
        })
}

/// Lists checkpoints with `request` from a service with metrics on `registry`, whose message size
/// limit admits checkpoints 0 and 2 but not checkpoint 1, scanning `chunk_max` checkpoints per
/// chunk.
async fn list_around_a_too_large_checkpoint(
    mut request: ListCheckpointsRequest,
    chunk_max: usize,
    registry: &prometheus::Registry,
) -> Vec<Result<sui_rpc::proto::sui::rpc::v2::ListCheckpointsResponse, tonic::Status>> {
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService as _;

    let mut service = StubStore::with_checkpoints(checkpoints())
        .with_ledger_indexes()
        .into_service();
    service.with_config(crate::Config {
        max_checkpoint_message_size: Some(MESSAGE_SIZE_BELOW_CHECKPOINT_1),
        ledger_history: Some(sui_config::rpc_config::LedgerHistoryConfig {
            list_checkpoints: Some(sui_config::rpc_config::LedgerHistoryMethodConfig {
                chunk_max: Some(chunk_max),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    service.with_metrics(registry);
    request.read_mask = Some(FieldMask::from_str("sequence_number,objects"));
    service
        .list_checkpoints(tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner()
        .collect()
        .await
}

/// The sum of every sample of counter `name` in `registry`, zero when nothing recorded one.
fn counter_total(registry: &prometheus::Registry, name: &str) -> f64 {
    registry
        .gather()
        .iter()
        .filter(|family| family.name() == name)
        .flat_map(|family| family.get_metric())
        .map(|metric| metric.get_counter().value())
        .sum()
}

/// Checks the end of a listing that reached checkpoint 1, too large for one message: a frame
/// without payload or end whose Boundary cursor resumes at the checkpoint (`resume_cursor`) and
/// whose coverage claim is that of the frame before it (`covered_checkpoint_bound`), then the
/// `RESPONSE_TOO_LARGE` error. The listing records one watermark frame.
fn assert_listing_fails_at_checkpoint_1(
    frames: &[Result<sui_rpc::proto::sui::rpc::v2::ListCheckpointsResponse, tonic::Status>],
    resume_cursor: u64,
    covered_checkpoint_bound: Option<u64>,
    registry: &prometheus::Registry,
) {
    let [.., boundary, error] = frames else {
        panic!("a too-large listing ends with a boundary frame and an error");
    };
    let boundary = boundary.as_ref().unwrap();
    assert!(boundary.checkpoint.is_none() && boundary.end.is_none());
    let watermark = boundary.watermark.as_ref().unwrap();
    assert_eq!(
        cursor(watermark),
        CursorToken::boundary(Position::Checkpoints {
            checkpoint: resume_cursor
        })
    );
    assert_eq!(watermark.checkpoint, covered_checkpoint_bound);
    let info = checkpoint_too_large_info(error.as_ref().unwrap_err());
    assert_eq!(info.metadata.get("checkpoint"), Some(&"1".to_owned()));
    assert_eq!(
        info.metadata.get("maxMessageBytes"),
        Some(&MESSAGE_SIZE_BELOW_CHECKPOINT_1.to_string())
    );
    assert_eq!(counter_total(registry, "list_watermark_frames_total"), 1.0);
}

/// A listing whose first checkpoint is too large has covered nothing, so its boundary frame claims
/// no checkpoint.
#[tokio::test]
async fn listing_that_starts_at_a_too_large_checkpoint_claims_no_coverage() {
    let registry = prometheus::Registry::new();
    let mut request = ListCheckpointsRequest::default();
    request.start_checkpoint = Some(1);
    let frames = list_around_a_too_large_checkpoint(request, 16, &registry).await;
    assert_eq!(frames.len(), 2);
    assert_listing_fails_at_checkpoint_1(&frames, 1, None, &registry);
}

/// A descending listing resumes before the too-large checkpoint with a Boundary cursor one past
/// it, and claims the coverage of the checkpoint it sent.
#[tokio::test]
async fn descending_listing_resumes_at_a_too_large_checkpoint() {
    let registry = prometheus::Registry::new();
    let mut request = ListCheckpointsRequest::default();
    let mut options = ProtoQueryOptions::default();
    options.ordering = Some(ProtoOrdering::Descending as i32);
    request.options = Some(options);
    let frames = list_around_a_too_large_checkpoint(request, 16, &registry).await;
    assert_eq!(frames.len(), 3);
    let first = frames[0].as_ref().unwrap();
    assert_eq!(first.checkpoint.as_ref().unwrap().sequence_number, Some(2));
    let covered = first.watermark.as_ref().unwrap().checkpoint;
    assert!(covered.is_some());
    assert_listing_fails_at_checkpoint_1(&frames, 2, covered, &registry);
}

/// A too-large checkpoint at the start of a chunk keeps the coverage the previous chunk's frames
/// claimed, and ends the scan without starting another chunk.
#[tokio::test]
async fn too_large_checkpoint_at_the_start_of_a_chunk_keeps_earlier_coverage() {
    let registry = prometheus::Registry::new();
    let frames =
        list_around_a_too_large_checkpoint(ListCheckpointsRequest::default(), 1, &registry).await;
    assert_eq!(frames.len(), 3);
    let first = frames[0].as_ref().unwrap();
    assert_eq!(first.checkpoint.as_ref().unwrap().sequence_number, Some(0));
    let covered = first.watermark.as_ref().unwrap().checkpoint;
    assert_eq!(covered, Some(0));
    assert_listing_fails_at_checkpoint_1(&frames, 1, covered, &registry);
    // A chunk worker records its work time before its result reaches the stream, so both chunks
    // are recorded by the time the stream ends.
    let chunk_work_samples = registry
        .gather()
        .iter()
        .filter(|family| family.name() == "list_chunk_seconds")
        .flat_map(|family| family.get_metric())
        .filter(|metric| {
            metric
                .get_label()
                .iter()
                .any(|label| label.name() == "phase" && label.value() == "work")
        })
        .map(|metric| metric.get_histogram().get_sample_count())
        .sum::<u64>();
    assert_eq!(chunk_work_samples, 2);
}

/// `GetCheckpoint` and `SubscribeCheckpoints` render a checkpoint as the same v2 `Checkpoint`
/// message, and refuse a checkpoint too large for one message with the same error.
mod v2_checkpoint_rendering {
    use super::*;
    use move_binary_format::file_format::basic_test_module;
    use mysten_common::ZipDebugEqIteratorExt;
    use sui_rpc::proto::google::rpc::ErrorInfo;
    use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
    use sui_rpc::proto::sui::rpc::v2::GetCheckpointResponse;
    use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsRequest;
    use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsResponse;
    use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId as V2CheckpointId;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService as V2LedgerService;
    use sui_types::digests::TransactionDigest;
    use sui_types::object::Object;

    type ProtoCheckpoint = sui_rpc::proto::sui::rpc::v2::Checkpoint;

    const MASKS: [&str; 5] = [
        "*",
        "transactions.events.events.json",
        "transactions.balance_changes,transactions.effects",
        "objects",
        "contents.transactions.signatures",
    ];

    /// The mask that renders only event JSON.
    const JSON_MASK: &str = "transactions.events.events.json";

    /// The package that defines `0x5e::DUMMY::Bar { x: u64 }`, the type of the events in the last
    /// checkpoint of [`checkpoints_with_json_events`].
    const EVENT_PACKAGE: ObjectID = ObjectID::from_single_byte(0x5e);

    pub(super) fn event_package() -> Object {
        let mut module = basic_test_module();
        module.address_identifiers[0] = AccountAddress::from(EVENT_PACKAGE);
        Object::new_package_for_testing(&[module], TransactionDigest::genesis_marker(), []).unwrap()
    }

    fn json_event(x: u64) -> Event {
        Event {
            package_id: EVENT_PACKAGE,
            transaction_module: Identifier::new("DUMMY").unwrap(),
            sender: SuiAddress::ZERO,
            type_: StructTag {
                address: AccountAddress::from(EVENT_PACKAGE),
                module: Identifier::new("DUMMY").unwrap(),
                name: Identifier::new("Bar").unwrap(),
                type_params: vec![],
            },
            contents: bcs::to_bytes(&x).unwrap(),
        }
    }

    /// The fixture's checkpoints, then one with two transactions of five events each whose JSON
    /// renders, so a small JSON budget runs out partway through the checkpoint.
    pub(super) fn checkpoints_with_json_events() -> Vec<Checkpoint> {
        let mut checkpoints = checkpoints();
        let mut builder = TestCheckpointBuilder::new(checkpoints.len() as u64);
        for sender in 0..2u8 {
            let events = (0..5)
                .map(|index| json_event(u64::from(sender) * 5 + index))
                .collect();
            builder = builder
                .start_transaction(sender)
                .with_events(events)
                .finish_transaction();
        }
        checkpoints.push(builder.build_checkpoint());
        checkpoints
    }

    /// What `GetCheckpoint` returns for each checkpoint, in order, and the frames
    /// `SubscribeCheckpoints` streams for them.
    struct Rendered {
        get: Vec<Result<GetCheckpointResponse, tonic::Status>>,
        subscribed: Vec<Result<SubscribeCheckpointsResponse, tonic::Status>>,
    }

    /// Reads every checkpoint of `checkpoints` with `GetCheckpoint`, then streams them through a
    /// `SubscribeCheckpoints` subscription, as certified checkpoints or as checkpoints this
    /// validator built before the network certified them.
    async fn render(
        checkpoints: &[Checkpoint],
        config: crate::Config,
        read_mask: &str,
        locally_built: bool,
    ) -> Rendered {
        let mut store = StubStore::with_checkpoints(checkpoints.to_vec());
        store.objects.push(event_package());
        let mut service = store.into_service();
        service.with_config(config);

        let mut get = Vec::with_capacity(checkpoints.len());
        for checkpoint in checkpoints {
            let mut request = GetCheckpointRequest::default();
            request.checkpoint_id = Some(V2CheckpointId::SequenceNumber(
                checkpoint.summary.sequence_number,
            ));
            request.read_mask = Some(FieldMask::from_str(read_mask));
            get.push(
                V2LedgerService::get_checkpoint(&service, tonic::Request::new(request))
                    .await
                    .map(tonic::Response::into_inner),
            );
        }

        let publish = super::attach_subscription(&mut service, checkpoints, locally_built);
        let mut request = SubscribeCheckpointsRequest::default();
        request.read_mask = Some(FieldMask::from_str(read_mask));
        let stream = super::subscribe_checkpoints(&service, request).await;
        publish();
        let subscribed = stream.collect().await;
        Rendered { get, subscribed }
    }

    /// The parts of an error a client reads.
    fn error_parts(status: &tonic::Status) -> (tonic::Code, String, Option<ErrorInfo>) {
        let details =
            <sui_rpc::proto::google::rpc::Status as prost::Message>::decode(status.details())
                .unwrap();
        let error_info = details
            .details
            .iter()
            .find_map(|detail| detail.to_msg::<ErrorInfo>().ok());
        (status.code(), status.message().to_owned(), error_info)
    }

    /// Asserts that the subscription streamed each checkpoint as `GetCheckpoint` returned it, up
    /// to the first checkpoint `GetCheckpoint` refused, and then ended with the same error. A
    /// locally built checkpoint's message lacks only the signature.
    fn assert_rendered_alike(rendered: &Rendered, locally_built: bool, context: &str) {
        let frames = rendered
            .get
            .iter()
            .position(Result::is_err)
            .map_or(rendered.get.len(), |refused| refused + 1);
        assert_eq!(rendered.subscribed.len(), frames, "{context}");
        // `GetCheckpoint` answers for every checkpoint; the stream ends at the first refusal.
        for (sequence_number, (get, subscribed)) in rendered.get[..frames]
            .iter()
            .zip_debug_eq(&rendered.subscribed)
            .enumerate()
        {
            match (get, subscribed) {
                (Ok(response), Ok(frame)) => {
                    assert_eq!(frame.cursor, Some(sequence_number as u64), "{context}");
                    let mut expected = response.checkpoint.clone().unwrap();
                    if locally_built {
                        expected.signature = None;
                    }
                    assert_eq!(
                        frame.checkpoint.as_ref(),
                        Some(&expected),
                        "{context}, checkpoint {sequence_number}"
                    );
                }
                (Err(get), Err(subscribed)) => assert_eq!(
                    error_parts(get),
                    error_parts(subscribed),
                    "{context}, checkpoint {sequence_number}"
                ),
                (get, subscribed) => panic!(
                    "{context}, checkpoint {sequence_number}: GetCheckpoint returned {get:?}, \
                     the subscription sent {subscribed:?}"
                ),
            }
        }
    }

    /// Whether each event of `checkpoint`, in order, carries JSON.
    fn event_json_rendered(checkpoint: &ProtoCheckpoint) -> Vec<bool> {
        checkpoint
            .transactions
            .iter()
            .flat_map(|transaction| transaction.events.iter())
            .flat_map(|events| events.events.iter())
            .map(|event| event.json.is_some())
            .collect()
    }

    #[tokio::test]
    async fn get_checkpoint_and_subscribe_checkpoints_render_alike() {
        let checkpoints = checkpoints_with_json_events();
        let json_checkpoint = checkpoints.len() - 1;
        let mut json_rendered_by_budget = Vec::new();
        for budget in [None, Some(0), Some(100), Some(250), Some(500)] {
            for read_mask in MASKS {
                for locally_built in [false, true] {
                    let config = crate::Config {
                        max_json_move_value_response_size: budget,
                        ..Default::default()
                    };
                    let rendered = render(&checkpoints, config, read_mask, locally_built).await;
                    let context = format!(
                        "mask {read_mask}, JSON budget {budget:?}, locally built {locally_built}"
                    );
                    assert!(
                        rendered.get.iter().all(Result::is_ok),
                        "{context}: {:?}",
                        rendered.get
                    );
                    assert_rendered_alike(&rendered, locally_built, &context);
                    if read_mask == JSON_MASK && !locally_built {
                        let checkpoint = rendered.get[json_checkpoint].as_ref().unwrap();
                        json_rendered_by_budget.push((
                            budget,
                            event_json_rendered(checkpoint.checkpoint.as_ref().unwrap()),
                        ));
                    }
                }
            }
        }

        // The default budget renders every event's JSON, and some small budget runs out partway
        // through the checkpoint, so the comparisons above covered the shared budget.
        let (_, default_budget) = &json_rendered_by_budget[0];
        assert_eq!(default_budget, &vec![true; 10]);
        assert!(
            json_rendered_by_budget
                .iter()
                .any(|(_, rendered)| rendered.contains(&true) && rendered.contains(&false)),
            "{json_rendered_by_budget:?}"
        );
    }

    #[tokio::test]
    async fn get_checkpoint_and_subscribe_checkpoints_refuse_alike() {
        let checkpoints = checkpoints_with_json_events();
        for read_mask in [
            "*",
            "objects",
            "transactions.balance_changes,transactions.effects",
        ] {
            let unlimited = render(&checkpoints, crate::Config::default(), read_mask, false).await;
            let response_sizes = unlimited
                .get
                .iter()
                .map(|response| prost::Message::encoded_len(response.as_ref().unwrap()))
                .collect::<Vec<_>>();
            let frame_sizes = unlimited
                .subscribed
                .iter()
                .map(|frame| prost::Message::encoded_len(frame.as_ref().unwrap()))
                .collect::<Vec<_>>();

            // A limit just below each response, which `GetCheckpoint` checks once the checkpoint
            // is rendered, and a limit that stops rendering at the first item.
            let limits = response_sizes.iter().map(|size| size - 1).chain([1]);
            let mut refused_partway = false;
            for limit in limits {
                // A subscription frame carries a cursor beside the checkpoint, so it can exceed a
                // limit the `GetCheckpoint` response fits. Such limits test the envelopes, not
                // the rendering.
                if response_sizes
                    .iter()
                    .zip_debug_eq(&frame_sizes)
                    .any(|(response, frame)| *response <= limit && limit < *frame)
                {
                    continue;
                }
                let config = crate::Config {
                    max_checkpoint_message_size: Some(limit),
                    ..Default::default()
                };
                let rendered = render(&checkpoints, config, read_mask, false).await;
                let context = format!("mask {read_mask}, limit {limit}");
                assert_rendered_alike(&rendered, false, &context);

                let refused = rendered.get.iter().position(Result::is_err).unwrap();
                refused_partway |= refused > 0;
                let (code, _, error_info) =
                    error_parts(rendered.get[refused].as_ref().unwrap_err());
                assert_eq!(code, tonic::Code::ResourceExhausted, "{context}");
                let error_info = error_info.unwrap();
                assert_eq!(error_info.reason, "RESPONSE_TOO_LARGE", "{context}");
                assert_eq!(error_info.domain, "sui.io", "{context}");
                assert_eq!(
                    error_info.metadata.get("checkpoint"),
                    Some(&refused.to_string()),
                    "{context}"
                );
                assert_eq!(
                    error_info.metadata.get("maxMessageBytes"),
                    Some(&limit.to_string()),
                    "{context}"
                );
            }
            assert!(refused_partway, "mask {read_mask}: {response_sizes:?}");
        }
    }

    /// A subscription sends no frame larger than the message limit, cursor included, and ends
    /// with `RESPONSE_TOO_LARGE` at the first checkpoint whose frame would exceed it.
    #[tokio::test]
    async fn subscription_frames_fit_the_message_limit() {
        let checkpoints = checkpoints_with_json_events();
        let unlimited = render(&checkpoints, crate::Config::default(), "*", false).await;
        let frame_sizes = unlimited
            .subscribed
            .iter()
            .map(|frame| prost::Message::encoded_len(frame.as_ref().unwrap()))
            .collect::<Vec<_>>();
        for limit in frame_sizes.iter().map(|size| size - 1) {
            let config = crate::Config {
                max_checkpoint_message_size: Some(limit),
                ..Default::default()
            };
            let rendered = render(&checkpoints, config, "*", false).await;
            let refused = frame_sizes.iter().position(|size| *size > limit).unwrap();
            let (sent, ended) = rendered.subscribed.split_at(refused);
            for frame in sent {
                assert!(prost::Message::encoded_len(frame.as_ref().unwrap()) <= limit);
            }
            let [error] = ended else {
                panic!("limit {limit}: the stream ends with one error, got {ended:?}");
            };
            let (code, _, error_info) = error_parts(error.as_ref().unwrap_err());
            assert_eq!(code, tonic::Code::ResourceExhausted, "limit {limit}");
            let error_info = error_info.unwrap();
            assert_eq!(error_info.reason, "RESPONSE_TOO_LARGE", "limit {limit}");
            assert_eq!(
                error_info.metadata.get("checkpoint"),
                Some(&refused.to_string()),
                "limit {limit}"
            );
        }
    }

    #[tokio::test]
    async fn checkpoint_transactions_carry_their_index() {
        let checkpoints = checkpoints_with_json_events();
        let rendered = render(
            &checkpoints,
            crate::Config::default(),
            "transactions.transaction_index",
            false,
        )
        .await;
        assert_rendered_alike(&rendered, false, "transaction_index");
        for response in &rendered.get {
            let checkpoint = response.as_ref().unwrap().checkpoint.as_ref().unwrap();
            let indexes = checkpoint
                .transactions
                .iter()
                .map(|transaction| transaction.transaction_index)
                .collect::<Vec<_>>();
            let expected = (0..checkpoint.transactions.len() as u64)
                .map(Some)
                .collect::<Vec<_>>();
            assert_eq!(indexes, expected);
        }
    }
}
