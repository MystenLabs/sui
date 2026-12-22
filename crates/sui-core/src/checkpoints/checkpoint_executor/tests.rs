// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use fastcrypto::traits::Signer;
use sui_types::base_types::{AuthorityName, SequenceNumber};
use sui_types::committee::Committee;
use sui_types::crypto::{AuthoritySignature, RandomnessRound};
use sui_types::effects::{TransactionEffects, TransactionEffectsAPI};
use sui_types::execution_status::{ExecutionErrorKind, ExecutionFailure, ExecutionStatus};
use sui_types::transaction::VerifiedTransaction;

use super::{CheckpointExecutor, expiry_check_timestamp_ms};
use crate::authority::AuthorityState;
use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use crate::authority::test_authority_builder::TestAuthorityBuilder;
use crate::global_state_hasher::GlobalStateHasher;
use crate::mock_checkpoint_builder::{MockCheckpointBuilder, ValidatorKeypairProvider};

struct Keys(Arc<AuthorityState>, Arc<AuthorityPerEpochStore>);

impl ValidatorKeypairProvider for Keys {
    fn get_validator_key(&self, name: &AuthorityName) -> &dyn Signer<AuthoritySignature> {
        assert_eq!(name, &self.0.name);
        &*self.0.secret
    }

    fn get_committee(&self) -> &Committee {
        self.1.committee().as_ref()
    }
}

enum Tx {
    Prologue(u64),
    Other,
}

async fn executor_with_checkpoints(full_contents: bool) -> CheckpointExecutor {
    let state = TestAuthorityBuilder::new()
        .insert_genesis_checkpoint()
        .build()
        .await;
    let checkpoint_store = state.get_checkpoint_store().clone();
    let keys = Keys(state.clone(), state.epoch_store_for_testing().clone());
    let mut builder = MockCheckpointBuilder::new(
        checkpoint_store
            .get_latest_certified_checkpoint()
            .unwrap()
            .unwrap(),
    );

    // Checkpoint 0 is genesis and holds no prologue.
    let checkpoints = [
        vec![Tx::Prologue(100), Tx::Other, Tx::Prologue(200), Tx::Other],
        vec![Tx::Prologue(300), Tx::Other],
        vec![Tx::Other],
        vec![Tx::Prologue(400), Tx::Other],
    ];
    let mut round = 0;
    for txs in checkpoints {
        for tx in txs {
            round += 1;
            let transaction = match tx {
                Tx::Prologue(timestamp_ms) => {
                    VerifiedTransaction::new_consensus_commit_prologue(0, round, timestamp_ms)
                }
                Tx::Other => VerifiedTransaction::new_randomness_state_update(
                    0,
                    RandomnessRound::new(round),
                    vec![],
                    SequenceNumber::new(),
                ),
            };
            let mut effects = TransactionEffects::default();
            *effects.transaction_digest_mut_for_testing() = *transaction.digest();
            builder.push_transaction(transaction, effects);
        }
        let (checkpoint, contents, full) = builder.build(&keys, 0);
        checkpoint_store
            .insert_verified_checkpoint(&checkpoint)
            .unwrap();
        if full_contents {
            checkpoint_store
                .insert_verified_checkpoint_contents(&checkpoint, full)
                .unwrap();
        } else {
            checkpoint_store
                .insert_checkpoint_contents_digests(&checkpoint, &contents)
                .unwrap();
            state
                .get_state_sync_store()
                .multi_insert_transaction_and_effects(full.transactions());
        }
    }

    let hasher = Arc::new(GlobalStateHasher::new_for_tests(
        state.get_global_state_hash_store().clone(),
    ));
    CheckpointExecutor::new_for_tests(
        state.epoch_store_for_testing().clone(),
        checkpoint_store,
        state.clone(),
        hasher,
    )
}

async fn last_prologue_timestamps(full_contents: bool) -> Vec<Option<u64>> {
    let executor = executor_with_checkpoints(full_contents).await;
    (2..=5)
        .map(|seq| executor.last_prologue_timestamp_before(seq, 0))
        .collect()
}

// Each checkpoint takes the last prologue of the closest earlier checkpoint that has one, not the
// first prologue, and not a prologue of its own checkpoint or a later one.
const EXPECTED: [Option<u64>; 4] = [Some(200), Some(300), Some(300), Some(400)];

#[tokio::test]
async fn test_last_prologue_timestamp_from_full_contents() {
    assert_eq!(last_prologue_timestamps(true).await, EXPECTED);
}

#[tokio::test]
async fn test_last_prologue_timestamp_from_transactions() {
    assert_eq!(last_prologue_timestamps(false).await, EXPECTED);
}

#[tokio::test]
#[should_panic(expected = "no commit prologue in epoch 1 before checkpoint 2")]
async fn test_last_prologue_timestamp_stops_at_epoch_start() {
    let executor = executor_with_checkpoints(true).await;
    executor.last_prologue_timestamp_before(2, 1);
}

fn insufficient_gas() -> ExecutionStatus {
    ExecutionStatus::Failure(ExecutionFailure {
        error: ExecutionErrorKind::InsufficientGas,
        command: None,
    })
}

#[test]
fn test_expiry_check_timestamp() {
    let commit = || Some(150);
    let expired = ExecutionStatus::Failure(ExecutionFailure {
        error: ExecutionErrorKind::TransactionExpired,
        command: None,
    });
    assert_eq!(
        expiry_check_timestamp_ms(&ExecutionStatus::Success, 100, 200, || unreachable!()),
        None
    );
    assert_eq!(
        expiry_check_timestamp_ms(&expired, 100, 200, || unreachable!()),
        Some(100)
    );
    // The transaction can have expired only if its expiry is at or before the checkpoint's
    // timestamp.
    assert_eq!(
        expiry_check_timestamp_ms(&insufficient_gas(), 199, 200, commit),
        Some(150)
    );
    assert_eq!(
        expiry_check_timestamp_ms(&insufficient_gas(), 200, 200, commit),
        Some(150)
    );
    assert_eq!(
        expiry_check_timestamp_ms(&insufficient_gas(), 201, 200, || unreachable!()),
        None
    );
    assert_eq!(
        expiry_check_timestamp_ms(&insufficient_gas(), 100, 200, || None),
        None
    );
}
