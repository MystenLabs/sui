// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use itertools::Itertools as _;
use nonempty::NonEmpty;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::{
    base_types::ObjectID,
    crypto::deterministic_random_account_key,
    object::Object,
    transaction::{AllowedProposers, Transaction, TransactionExpiration},
};

use super::*;
use crate::{
    authority::test_authority_builder::TestAuthorityBuilder,
    checkpoints::CheckpointServiceNoop,
    consensus_test_utils::{
        TestConsensusCommit, TestConsensusHandlerSetup, setup_consensus_handler_for_testing,
    },
};

/// Sets up a handler without the volume floor, so that a few copies can move the signal.
async fn setup(
    gas_price: u64,
    proposer_epoch: Option<u64>,
    defer_unpaid_amplification: bool,
) -> (
    Arc<AuthorityState>,
    TestConsensusHandlerSetup<CheckpointServiceNoop>,
    ConsensusTransaction,
) {
    setup_with_min_consensus_user_transactions_per_commit(
        gas_price,
        proposer_epoch,
        defer_unpaid_amplification,
        0,
    )
    .await
}

async fn setup_with_min_consensus_user_transactions_per_commit(
    gas_price: u64,
    proposer_epoch: Option<u64>,
    defer_unpaid_amplification: bool,
    min_consensus_user_transactions_per_commit: u64,
) -> (
    Arc<AuthorityState>,
    TestConsensusHandlerSetup<CheckpointServiceNoop>,
    ConsensusTransaction,
) {
    setup_with_options(
        gas_price,
        proposer_epoch,
        defer_unpaid_amplification,
        min_consensus_user_transactions_per_commit,
        true,
    )
    .await
}

/// `enable_staggered_submission_signal` sets the node config property of the same name.
async fn setup_with_options(
    gas_price: u64,
    proposer_epoch: Option<u64>,
    defer_unpaid_amplification: bool,
    min_consensus_user_transactions_per_commit: u64,
    enable_staggered_submission_signal: bool,
) -> (
    Arc<AuthorityState>,
    TestConsensusHandlerSetup<CheckpointServiceNoop>,
    ConsensusTransaction,
) {
    let (sender, keypair) = deterministic_random_account_key();
    let gas = Object::with_id_owner_for_testing(ObjectID::random(), sender);
    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_allowed_proposers_for_testing(true);
    config.set_staggered_submission_signal_for_testing(true);
    config.set_defer_unpaid_amplification_for_testing(defer_unpaid_amplification);
    config.set_staggered_submission_signal_min_consensus_user_transactions_per_commit_for_testing(
        min_consensus_user_transactions_per_commit,
    );
    let state = TestAuthorityBuilder::new()
        .with_starting_objects(std::slice::from_ref(&gas))
        .with_reference_gas_price(1)
        .with_protocol_config(config)
        .with_enable_staggered_submission_signal(enable_staggered_submission_signal)
        .build()
        .await;

    let mut data = TestTransactionBuilder::new(sender, gas.compute_object_reference(), gas_price)
        .transfer_sui(None, sender)
        .build();
    if let Some(epoch) = proposer_epoch {
        *data.expiration_mut_for_testing() = TransactionExpiration::Validity {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: state.get_chain_identifier(),
            nonce: 0,
            allowed_proposers: Some(AllowedProposers {
                epoch,
                proposers: NonEmpty::new(0),
            }),
        };
    }
    let transaction = WithAliases::<VerifiedTransaction>::no_aliases(
        VerifiedTransaction::new_unchecked(Transaction::from_data_and_signer(data, vec![&keypair])),
    );
    let transaction =
        ConsensusTransaction::new_user_transaction_v2_message(&state.name, transaction.into());
    let handler = setup_consensus_handler_for_testing(&state).await;
    (state, handler, transaction)
}

async fn commit_copies(
    setup: &mut TestConsensusHandlerSetup<CheckpointServiceNoop>,
    transaction: &ConsensusTransaction,
    round: u64,
    copies: usize,
) {
    setup
        .consensus_handler
        .handle_consensus_commit_for_test(TestConsensusCommit::new(
            vec![transaction.clone(); copies],
            round,
            round * 1_000,
            round,
        ))
        .await;
}

#[tokio::test]
async fn cross_commit_copies_share_one_free_or_paid_allowance() {
    for (gas_price, copies, excess) in [
        (1, [1, 2, 1, 2], [0, 0, 1, 2]),
        // At 5x the reference gas price, five copies are paid for. The sixth copy is
        // the first excess one.
        (5, [1, 4, 1, 2], [0, 0, 1, 2]),
    ] {
        let (_state, mut setup, transaction) = setup(gas_price, None, false).await;
        let mut total_excess = 0;
        for (index, (copies, excess)) in copies.into_iter().zip_eq(excess).enumerate() {
            commit_copies(&mut setup, &transaction, index as u64 + 1, copies).await;
            total_excess += excess;
            assert_eq!(
                setup
                    .metrics
                    .staggered_submission_excess_copies
                    .get_sample_sum(),
                total_excess as f64,
            );
            // The transaction counts once as a unique transaction, so the ratio equals
            // the excess count.
            assert_eq!(
                setup.metrics.staggered_submission_duplication_ratio.get(),
                total_excess as f64,
            );
        }
    }
}

#[tokio::test]
async fn late_copies_activate_band_two() {
    let (state, mut setup, transaction) = setup(1, None, false).await;
    let epoch_store = state.epoch_store_for_testing();
    let min_excess_copies = epoch_store
        .staggered_submission()
        .config()
        .min_excess_copies;
    commit_copies(&mut setup, &transaction, 1, 1).await;
    assert_eq!(setup.metrics.staggered_submission_active.get(), 0);

    // The first commit used one of the three free copies. Two remain, so all but two
    // of these copies are excess.
    commit_copies(&mut setup, &transaction, 2, min_excess_copies as usize + 2).await;
    assert_eq!(
        setup
            .metrics
            .staggered_submission_excess_copies
            .get_sample_sum(),
        min_excess_copies as f64,
    );
    assert_eq!(setup.metrics.staggered_submission_signal_band.get(), 2);
    assert_eq!(setup.metrics.staggered_submission_active.get(), 1);
    assert!(epoch_store.staggered_submission().is_active());
}

#[tokio::test]
async fn volume_floor_delays_activation_until_the_window_has_enough_transactions() {
    let min_consensus_user_transactions_per_commit = 3;
    let (state, mut setup, transaction) = setup_with_min_consensus_user_transactions_per_commit(
        1,
        None,
        false,
        min_consensus_user_transactions_per_commit,
    )
    .await;
    let epoch_store = state.epoch_store_for_testing();
    let config = epoch_store.staggered_submission().config().clone();
    assert_eq!(
        config.min_consensus_user_txns,
        min_consensus_user_transactions_per_commit
            * epoch_store
                .protocol_config()
                .staggered_submission_signal_window_commits()
    );

    // The excess copies pass the excess floor and band 2's ratio. The window holds
    // three more user transactions than that, which is below the volume floor.
    commit_copies(&mut setup, &transaction, 1, 1).await;
    commit_copies(
        &mut setup,
        &transaction,
        2,
        config.min_excess_copies as usize + 2,
    )
    .await;
    assert_eq!(
        setup
            .metrics
            .staggered_submission_excess_copies
            .get_sample_sum(),
        config.min_excess_copies as f64,
    );
    assert_eq!(setup.metrics.staggered_submission_signal_band.get(), 0);
    assert_eq!(setup.metrics.staggered_submission_active.get(), 0);

    // The first copy and the two free duplicates count towards the volume floor.
    let window_consensus_user_txns = config.min_excess_copies + 3;
    assert_eq!(
        setup
            .metrics
            .staggered_submission_window_consensus_user_transactions
            .get(),
        window_consensus_user_txns as i64
    );
    assert!(window_consensus_user_txns < config.min_consensus_user_txns);
    let missing = (config.min_consensus_user_txns - window_consensus_user_txns) as usize;
    commit_copies(&mut setup, &transaction, 3, missing - 1).await;
    assert_eq!(
        setup
            .metrics
            .staggered_submission_window_consensus_user_transactions
            .get(),
        config.min_consensus_user_txns as i64 - 1
    );
    assert_eq!(setup.metrics.staggered_submission_signal_band.get(), 0);
    commit_copies(&mut setup, &transaction, 4, 1).await;
    assert_eq!(
        setup
            .metrics
            .staggered_submission_window_consensus_user_transactions
            .get(),
        config.min_consensus_user_txns as i64
    );
    assert_eq!(setup.metrics.staggered_submission_signal_band.get(), 2);
    assert_eq!(setup.metrics.staggered_submission_active.get(), 1);
}

#[tokio::test]
async fn restricted_duplicates_count_towards_the_volume_floor() {
    let (_state, mut setup, transaction) =
        setup_with_min_consensus_user_transactions_per_commit(1, Some(0), false, 1).await;
    commit_copies(&mut setup, &transaction, 1, 4).await;
    commit_copies(&mut setup, &transaction, 2, 2).await;
    // The ratio ignores restricted duplicates, but the window total counts all six
    // user transactions.
    assert_eq!(
        setup.metrics.staggered_submission_duplication_ratio.get(),
        0.0
    );
    assert_eq!(
        setup
            .metrics
            .staggered_submission_window_consensus_user_transactions
            .get(),
        6
    );
}

#[tokio::test]
async fn restricted_copies_are_exempt_but_stale_proposer_lists_are_not() {
    for (proposer_epoch, expected_excess) in [(0, 0.0), (1, 3.0)] {
        let (_state, mut setup, transaction) = setup(1, Some(proposer_epoch), false).await;
        commit_copies(&mut setup, &transaction, 1, 4).await;
        commit_copies(&mut setup, &transaction, 2, 2).await;
        assert_eq!(
            setup
                .metrics
                .staggered_submission_excess_copies
                .get_sample_sum(),
            expected_excess,
        );
        assert_eq!(
            setup.metrics.staggered_submission_duplication_ratio.get(),
            expected_excess,
        );
    }
}

#[tokio::test]
async fn deferred_reload_does_not_recount_unique_or_change_deferral() {
    let (_state, mut setup, transaction) = setup(1, None, true).await;
    commit_copies(&mut setup, &transaction, 1, 5).await;
    assert_eq!(
        setup
            .metrics
            .consensus_handler_unpaid_amplification_deferrals
            .get(),
        1,
    );
    assert_eq!(
        setup.metrics.staggered_submission_duplication_ratio.get(),
        2.0
    );

    // The deferred transaction is reloaded with two new copies. It must not count
    // as a new unique transaction. It must not be deferred again based on its
    // total count of seven copies.
    commit_copies(&mut setup, &transaction, 2, 2).await;
    assert_eq!(
        setup
            .metrics
            .consensus_handler_unpaid_amplification_deferrals
            .get(),
        1,
    );
    assert_eq!(
        setup
            .metrics
            .staggered_submission_excess_copies
            .get_sample_sum(),
        4.0,
    );
    assert_eq!(
        setup.metrics.staggered_submission_duplication_ratio.get(),
        4.0
    );
    commit_copies(&mut setup, &transaction, 3, 0).await;
    assert_eq!(
        setup.metrics.staggered_submission_duplication_ratio.get(),
        4.0
    );
}

#[tokio::test]
async fn lost_cache_history_regrants_allowance_without_recounting_unique() {
    let (state, mut setup, transaction) = setup(1, None, false).await;
    commit_copies(&mut setup, &transaction, 1, 2).await;
    let key = SequencedConsensusTransactionKey::External(transaction.key());
    assert!(
        state
            .epoch_store_for_testing()
            .is_consensus_message_processed(&key)
            .unwrap()
    );

    // Evict the transaction from the cache. The store still knows it was processed,
    // but the count of copies already seen is lost.
    setup
        .consensus_handler
        .processed_cache
        .resize(NonZeroUsize::new(1).unwrap());
    setup.consensus_handler.processed_cache.put(
        SequencedConsensusTransactionKey::System(TransactionDigest::random()),
        1,
    );
    commit_copies(&mut setup, &transaction, 2, 3).await;
    assert_eq!(
        setup.metrics.staggered_submission_duplication_ratio.get(),
        0.0
    );
    commit_copies(&mut setup, &transaction, 3, 1).await;
    assert_eq!(
        setup
            .metrics
            .staggered_submission_excess_copies
            .get_sample_sum(),
        1.0,
    );
    assert_eq!(
        setup.metrics.staggered_submission_duplication_ratio.get(),
        1.0
    );
}

#[tokio::test]
async fn within_commit_eviction_preserves_known_counts_and_ignores_system_messages() {
    let (state, mut setup, transaction) = setup(1, None, false).await;
    let epoch_store = state.epoch_store_for_testing();
    let authority = *epoch_store.committee().authority_by_index(0).unwrap();
    let system = ConsensusTransaction::new_end_of_publish(authority);
    setup
        .consensus_handler
        .processed_cache
        .resize(NonZeroUsize::new(1).unwrap());
    let mut commit_state = CommitHandlerState::new(&epoch_store, 1);
    let commit_info = ConsensusCommitInfo::new_for_test(1, 1_000, None, true);
    let transactions = (0..4)
        .flat_map(|_| [transaction.clone(), system.clone()])
        .map(|tx| {
            (
                SequencedConsensusTransactionKind::External(Arc::new(tx)),
                0,
                1,
            )
        })
        .collect();
    let unique = setup.consensus_handler.deduplicate_consensus_txns(
        &mut commit_state,
        &commit_info,
        transactions,
    );
    assert_eq!(unique.len(), 2);
    assert_eq!(commit_state.staggering_counts.unique_user_txns, 1);
    assert_eq!(commit_state.staggering_counts.excess_copies, 1);
    assert_eq!(
        commit_state
            .occurrence_counts
            .values()
            .copied()
            .collect::<Vec<_>>(),
        vec![4]
    );
}

#[tokio::test]
async fn node_config_gates_staggering() {
    for enabled in [true, false] {
        let (state, mut setup, transaction) = setup_with_options(1, None, false, 0, enabled).await;
        assert_eq!(
            state.metrics.staggered_submission_node_config_enabled.get(),
            enabled as i64,
        );
        let epoch_store = state.epoch_store_for_testing();
        let min_excess_copies = epoch_store
            .staggered_submission()
            .config()
            .min_excess_copies;
        commit_copies(&mut setup, &transaction, 1, 1).await;
        commit_copies(&mut setup, &transaction, 2, min_excess_copies as usize + 2).await;
        // The signal escalates as in `late_copies_activate_band_two`. Staggering follows
        // it only when the node config enables it.
        assert_eq!(setup.metrics.staggered_submission_signal_band.get(), 2);
        assert_eq!(
            setup.metrics.staggered_submission_active.get(),
            enabled as i64
        );
        assert_eq!(epoch_store.staggered_submission().is_active(), enabled);
    }
}

#[tokio::test]
async fn deduplication_leaves_shared_copies_with_one_owner() {
    let (state, mut setup, transaction) = setup(1, None, false).await;
    let epoch_store = state.epoch_store_for_testing();
    let mut commit_state = CommitHandlerState::new(&epoch_store, 1);
    let commit_info = ConsensusCommitInfo::new_for_test(1, 1_000, None, true);
    let shared = Arc::new(transaction);
    let transactions = (0..3)
        .map(|_| {
            (
                SequencedConsensusTransactionKind::External(Arc::clone(&shared)),
                0,
                1,
            )
        })
        .collect();
    drop(shared);
    let unique = setup.consensus_handler.deduplicate_consensus_txns(
        &mut commit_state,
        &commit_info,
        transactions,
    );
    assert_eq!(unique.len(), 1);
    let SequencedConsensusTransactionKind::External(survivor) = &unique[0].0.transaction else {
        panic!("expected an external transaction");
    };
    assert_eq!(Arc::strong_count(survivor), 1);
}
