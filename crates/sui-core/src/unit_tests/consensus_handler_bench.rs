// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Measures consensus handler cost under duplicate-heavy commits shaped like the
//! 2026-11-21 mainnet spikes: about 100 blocks per commit, each unique transaction
//! copied into many blocks. Run in release mode; it is ignored by default.
//!
//! Shapes marked `mainnet` replay real transactions from a JSON file named by
//! `MAINNET_TXS_JSON`: an array of objects with base64 `transactionBcs` (BCS `TransactionData`)
//! and `signatures[].signatureBytes`, as returned by GraphQL `multiGetTransactions`. They are
//! skipped when the variable is unset. `BENCH_SHAPE` selects one shape by index and
//! `BENCH_COMMITS` sets the number of measured commits.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::num::NonZeroUsize;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use consensus_core::{
    BlockAPI, CommitDigest, CommitRef, CommittedSubDag, TestBlock, Transaction, VerifiedBlock,
};
use fastcrypto::encoding::{Base64, Encoding};
use fastcrypto::traits::ToFromBytes;
use move_core_types::{account_address::AccountAddress, ident_str};
use nonempty::NonEmpty;
use prometheus::Registry;
use sui_types::{
    SUI_FRAMEWORK_PACKAGE_ID,
    base_types::{AuthorityName, ObjectID, ObjectRef, SuiAddress, random_object_ref},
    crypto::{AccountKeyPair, deterministic_random_account_key},
    digests::TransactionDigest,
    messages_consensus::ConsensusTransaction,
    object::Object,
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    signature::GenericSignature,
    transaction::{
        CallArg, ObjectArg, PlainTransactionWithClaims, SharedObjectMutability,
        TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS, TransactionData, TransactionDataAPI, TransactionKind,
    },
    utils::to_sender_signed_transaction,
};
use tracing::info;

use super::*;
use crate::{
    authority::test_authority_builder::TestAuthorityBuilder, checkpoints::CheckpointServiceNoop,
    traffic_controller::TrafficController,
};
use sui_types::traffic_control::PolicyConfig;

const COMMITTEE_SIZE: usize = 100;
const WARMUP_COMMITS: usize = 3;
const MEASURED_COMMITS: usize = 12;
const NUM_SHARED_OBJECTS: usize = 4;

#[derive(Clone, Copy, Debug)]
struct Shape {
    unique_per_commit: usize,
    copies: usize,
    pad_bytes: usize,
    spam_fraction: f64,
    mainnet: bool,
}

const SHAPES: &[Shape] = &[
    Shape {
        unique_per_commit: 1_000,
        copies: 1,
        pad_bytes: 0,
        spam_fraction: 0.0,
        mainnet: true,
    },
    Shape {
        unique_per_commit: 66,
        copies: 44,
        pad_bytes: 1_800,
        spam_fraction: 0.67,
        mainnet: false,
    },
    Shape {
        unique_per_commit: 66,
        copies: 7,
        pad_bytes: 0,
        spam_fraction: 0.67,
        mainnet: true,
    },
    Shape {
        unique_per_commit: 66,
        copies: 44,
        pad_bytes: 0,
        spam_fraction: 0.0,
        mainnet: true,
    },
    Shape {
        unique_per_commit: 66,
        copies: 44,
        pad_bytes: 0,
        spam_fraction: 0.67,
        mainnet: true,
    },
];

fn mainnet_transactions() -> &'static Vec<(TransactionData, Vec<GenericSignature>)> {
    static TXS: OnceLock<Vec<(TransactionData, Vec<GenericSignature>)>> = OnceLock::new();
    TXS.get_or_init(|| {
        let path = std::env::var("MAINNET_TXS_JSON").expect("MAINNET_TXS_JSON must be set");
        let json: Vec<serde_json::Value> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let txs = json
            .iter()
            .filter_map(|tx| {
                let data: TransactionData =
                    bcs::from_bytes(&Base64::decode(tx.get("transactionBcs")?.as_str()?).unwrap())
                        .unwrap();
                let sigs = tx["signatures"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| {
                        GenericSignature::from_bytes(
                            &Base64::decode(s["signatureBytes"].as_str().unwrap()).unwrap(),
                        )
                        .unwrap()
                    })
                    .collect();
                Some((data, sigs))
            })
            .filter(|(data, sigs): &(TransactionData, Vec<GenericSignature>)| {
                !data.is_system_tx() && !sigs.is_empty() && sigs.len() <= u8::MAX as usize
            })
            .collect::<Vec<_>>();
        assert!(
            !txs.is_empty(),
            "MAINNET_TXS_JSON has no signed user transactions"
        );
        txs
    })
}

fn make_mainnet_transaction(
    name: &AuthorityName,
    index: usize,
) -> (TransactionDigest, ConsensusTransaction) {
    let txs = mainnet_transactions();
    let (data, sigs) = &txs[index % txs.len()];
    let mut data = data.clone();
    let gas_data = data.gas_data_mut();
    gas_data.budget += index as u64 + 1;
    for payment in gas_data.payment.iter_mut() {
        *payment = random_object_ref();
    }
    let TransactionData::V1(v1) = &mut data;
    if let TransactionKind::ProgrammableTransaction(ptb) = &mut v1.kind {
        for input in ptb.inputs.iter_mut() {
            if let CallArg::Object(ObjectArg::ImmOrOwnedObject(object_ref)) = input {
                *object_ref = random_object_ref();
            }
        }
    }
    let tx = sui_types::transaction::Transaction::from_generic_sig_data(data, sigs.clone());
    let aliases = NonEmpty::from_vec((0..sigs.len() as u8).map(|i| (i, None)).collect()).unwrap();
    let digest = *tx.digest();
    (
        digest,
        ConsensusTransaction::new_user_transaction_v2_message(
            name,
            PlainTransactionWithClaims::from_aliases(tx, aliases),
        ),
    )
}

struct ShapeResult {
    shape: Shape,
    copy_bytes: usize,
    deserialize: Duration,
    handle: Duration,
    scopes: Vec<(String, f64)>,
    dropped_lock_conflict: u64,
}

const SCOPES: &[&str] = &[
    "ConsensusCommitHandler::handle_consensus_commit",
    "ConsensusCommitHandler::filter_consensus_txns",
    "ConsensusCommitHandler::deduplicate_consensus_txns",
    "ConsensusCommitHandler::build_commit_handler_input",
    "ConsensusCommitHandler::collect_transactions_to_schedule",
    "ConsensusCommitHandler::create_pending_checkpoints",
    "ConsensusCommitHandler::process_execution_time_observations",
    "AuthorityPerEpochStore::insert_tx_key",
];

fn scope_totals() -> BTreeMap<String, i64> {
    let metrics = mysten_metrics::get_metrics().unwrap();
    SCOPES
        .iter()
        .map(|name| {
            (
                name.to_string(),
                metrics.scope_duration_ns.with_label_values(&[name]).get(),
            )
        })
        .collect()
}

fn make_transaction(
    epoch_store: &AuthorityPerEpochStore,
    name: &AuthorityName,
    sender: SuiAddress,
    keypair: &AccountKeyPair,
    gas: ObjectRef,
    shared: (ObjectID, SequenceNumber),
    pad_bytes: usize,
    rgp: u64,
) -> (TransactionDigest, ConsensusTransaction) {
    let mut builder = ProgrammableTransactionBuilder::new();
    if pad_bytes > 0 {
        builder.pure_bytes(vec![7u8; pad_bytes], true);
    }
    builder
        .move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            ident_str!("object_basics").to_owned(),
            ident_str!("create").to_owned(),
            vec![],
            vec![
                CallArg::Object(ObjectArg::SharedObject {
                    id: shared.0,
                    initial_shared_version: shared.1,
                    mutability: SharedObjectMutability::Mutable,
                }),
                CallArg::Pure(16u64.to_le_bytes().to_vec()),
                CallArg::Pure(bcs::to_bytes(&AccountAddress::from(sender)).unwrap()),
            ],
        )
        .unwrap();
    let data = TransactionData::new_programmable(
        sender,
        vec![gas],
        builder.finish(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
        rgp,
    );
    let tx = epoch_store
        .verify_transaction_with_current_aliases(to_sender_signed_transaction(data, keypair))
        .unwrap();
    (
        *tx.tx().digest(),
        ConsensusTransaction::new_user_transaction_v2_message(name, tx.into()),
    )
}

async fn run_shape(shape: Shape) -> ShapeResult {
    let measured_commits: usize = std::env::var("BENCH_COMMITS")
        .map(|v| v.parse().unwrap())
        .unwrap_or(MEASURED_COMMITS);
    assert!(measured_commits > 0, "BENCH_COMMITS must be positive");
    let (sender, keypair) = deterministic_random_account_key();
    let num_unique = shape.unique_per_commit * (WARMUP_COMMITS + measured_commits);
    let num_gas_objects = if shape.mainnet { 0 } else { num_unique };
    let gas_objects: Vec<Object> = (0..num_gas_objects)
        .map(|_| Object::with_id_owner_for_testing(ObjectID::random(), sender))
        .collect();
    let shared_objects: Vec<Object> = (0..NUM_SHARED_OBJECTS)
        .map(|_| Object::shared_for_testing())
        .collect();
    let mut all_objects = gas_objects.clone();
    all_objects.extend(shared_objects.clone());

    let network_config =
        sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(COMMITTEE_SIZE).unwrap())
            .with_objects(all_objects)
            .build();
    let state = TestAuthorityBuilder::new()
        .with_network_config(&network_config, 0)
        .build()
        .await;

    let epoch_store = state.epoch_store_for_testing().clone();
    let rgp = epoch_store.reference_gas_price();
    let consensus_committee = epoch_store.epoch_start_state().get_consensus_committee();
    assert_eq!(consensus_committee.size(), COMMITTEE_SIZE);

    let shared_refs: Vec<(ObjectID, SequenceNumber)> = shared_objects
        .iter()
        .map(|o| {
            let o = state.get_object(&o.id()).unwrap();
            (o.id(), o.version())
        })
        .collect();

    let mut unique_bytes = Vec::with_capacity(num_unique);
    for i in 0..num_unique {
        let (digest, tx) = if shape.mainnet {
            make_mainnet_transaction(&state.name, i)
        } else {
            let gas = state
                .get_object(&gas_objects[i].id())
                .unwrap()
                .compute_object_reference();
            make_transaction(
                &epoch_store,
                &state.name,
                sender,
                &keypair,
                gas,
                shared_refs[i % NUM_SHARED_OBJECTS],
                shape.pad_bytes,
                rgp,
            )
        };
        if ((i % 100) as f64) < shape.spam_fraction * 100.0 {
            epoch_store.submitted_transaction_cache.record_submitted_tx(
                &digest,
                1,
                Some(IpAddr::V4(Ipv4Addr::new(
                    10,
                    0,
                    (i / 256 % 256) as u8,
                    (i % 256) as u8,
                ))),
            );
        }
        unique_bytes.push(bcs::to_bytes(&tx).unwrap());
    }
    let copy_bytes = unique_bytes.iter().map(Vec::len).sum::<usize>() / unique_bytes.len();

    let epoch_start_ms = epoch_store.epoch_start_config().epoch_start_timestamp_ms();
    let mut commits = Vec::new();
    for c in 0..(WARMUP_COMMITS + measured_commits) {
        let round = 100 + c as u32;
        let mut per_block: Vec<Vec<Transaction>> = vec![Vec::new(); COMMITTEE_SIZE];
        for u in 0..shape.unique_per_commit {
            let bytes = &unique_bytes[c * shape.unique_per_commit + u];
            for copy in 0..shape.copies {
                let author = (u * 7 + copy) % COMMITTEE_SIZE;
                per_block[author].push(Transaction::new(bytes.clone()));
            }
        }
        let blocks: Vec<VerifiedBlock> = per_block
            .into_iter()
            .enumerate()
            .map(|(author, txs)| {
                VerifiedBlock::new_for_test(
                    TestBlock::new(round, author as u32)
                        .set_timestamp_ms(epoch_start_ms + 1_000 + c as u64 * 100)
                        .set_transactions(txs)
                        .build(),
                )
            })
            .collect();
        let leader = blocks[0].clone();
        commits.push(CommittedSubDag::new(
            leader.reference(),
            blocks,
            leader.timestamp_ms(),
            CommitRef::new(1 + c as u32, CommitDigest::MIN),
        ));
    }

    let metrics = Arc::new(AuthorityMetrics::new(&Registry::new()));
    let throughput_calculator = ConsensusThroughputCalculator::new(None, metrics.clone());
    let backpressure_manager = BackpressureManager::new_for_tests();
    let settlement_scheduler = SettlementScheduler::new(
        state.execution_scheduler().as_ref().clone(),
        state.get_transaction_cache_reader().clone(),
        state.metrics.clone(),
    );
    let mut handler = ConsensusHandler::new(
        epoch_store,
        Arc::new(CheckpointServiceNoop {}),
        settlement_scheduler,
        state.get_object_cache_reader().clone(),
        consensus_committee,
        metrics.clone(),
        Arc::new(throughput_calculator),
        backpressure_manager.subscribe(),
        Some(Arc::new(
            TrafficController::init_for_test(PolicyConfig::default(), None).await,
        )),
        None,
        state.consensus_gasless_counter.clone(),
        state.transaction_deny_config_manager().clone(),
    );

    let mut deserialize = Duration::ZERO;
    let mut handle = Duration::ZERO;
    let mut before = BTreeMap::new();
    let lock_conflicts = || {
        metrics
            .consensus_handler_dropped_transactions
            .with_label_values(&["lock_conflict"])
            .get()
    };
    let mut lock_conflicts_before = 0;
    for (i, commit) in commits.into_iter().enumerate() {
        if i == WARMUP_COMMITS {
            before = scope_totals();
            lock_conflicts_before = lock_conflicts();
            deserialize = Duration::ZERO;
            handle = Duration::ZERO;
        }
        let start = Instant::now();
        let transactions = commit.transactions();
        deserialize += start.elapsed();
        let start = Instant::now();
        handler
            .handle_consensus_commit(commit, transactions)
            .await
            .unwrap();
        handle += start.elapsed();
    }
    let after = scope_totals();
    let mut scopes: Vec<(String, f64)> = after
        .iter()
        .map(|(name, v)| {
            let delta = v - before.get(name).copied().unwrap_or(0);
            (name.clone(), delta as f64 / measured_commits as f64 / 1e6)
        })
        .filter(|(_, ms)| *ms > 0.01)
        .collect();
    scopes.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

    ShapeResult {
        shape,
        copy_bytes,
        deserialize: deserialize / measured_commits as u32,
        handle: handle / measured_commits as u32,
        scopes,
        dropped_lock_conflict: lock_conflicts() - lock_conflicts_before,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn bench_consensus_handler_duplicate_copies() {
    telemetry_subscribers::init_for_testing();
    let registry = Registry::new();
    mysten_metrics::init_metrics(&registry);

    let only: Option<usize> = std::env::var("BENCH_SHAPE")
        .ok()
        .map(|v| v.parse().unwrap());
    for (i, shape) in SHAPES.iter().enumerate() {
        if only.is_some_and(|o| o != i) {
            continue;
        }
        if shape.mainnet && std::env::var("MAINNET_TXS_JSON").is_err() {
            info!("BENCH skipping shape {i}: MAINNET_TXS_JSON is unset");
            continue;
        }
        let r = run_shape(*shape).await;
        let copies = r.shape.unique_per_commit * r.shape.copies;
        let handle_ms = r.handle.as_secs_f64() * 1e3;
        info!(
            "BENCH mainnet={} unique/commit={} copies/unique={} spam_fraction={} copies/commit={} bytes/copy={} \
             deserialize_ms={:.2} handle_ms={:.2} handle_us_per_copy={:.1} \
             max_commits_per_s={:.1} dropped_lock_conflict={} scopes_ms_per_commit={:?}",
            r.shape.mainnet,
            r.shape.unique_per_commit,
            r.shape.copies,
            r.shape.spam_fraction,
            copies,
            r.copy_bytes,
            r.deserialize.as_secs_f64() * 1e3,
            handle_ms,
            handle_ms * 1e3 / copies as f64,
            1e3 / handle_ms,
            r.dropped_lock_conflict,
            r.scopes
                .iter()
                .map(|(n, ms)| format!(
                    "{}={:.2}",
                    n.trim_start_matches("ConsensusCommitHandler::"),
                    ms
                ))
                .collect::<Vec<_>>(),
        );
    }
}
