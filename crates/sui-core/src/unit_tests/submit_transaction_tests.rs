// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;
use sui_macros::sim_test;

use consensus_core::{BlockStatus, TransactionPool as _};
use consensus_types::block::{BlockRef, PING_TRANSACTION_INDEX};
use fastcrypto::traits::KeyPair;
use nonempty::NonEmpty;
use shared_crypto::intent::{Intent, IntentScope};
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::base_types::{ObjectRef, SuiAddress, random_object_ref};
use sui_types::crypto::{AccountKeyPair, AuthoritySignInfo, get_account_key_pair};
use sui_types::digests::TransactionEffectsDigest;
use sui_types::effects::{TransactionEffects, TransactionEffectsAPI as _};
use sui_types::error::{SuiError, SuiErrorKind, UserInputError};
use sui_types::executable_transaction::VerifiedExecutableTransaction;
use sui_types::message_envelope::Message as _;
use sui_types::messages_consensus::{
    ConsensusPosition, ConsensusTransaction, ConsensusTransactionKey,
};
use sui_types::messages_grpc::{
    RawSubmitTxRequest, SubmitTxRequest, SubmitTxResponse, SubmitTxResult, SubmitTxType,
};
use sui_types::object::Object;
use sui_types::traffic_control::{ClientIdSource, Weight};
use sui_types::transaction::{
    AllowedProposers, Transaction, TransactionDataAPI, TransactionExpiration, VerifiedTransaction,
};
use sui_types::utils::to_sender_signed_transaction;

use crate::admission_queue::AdmissionQueueMetrics;
use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use crate::authority::test_authority_builder::TestAuthorityBuilder;
use crate::authority::{AuthorityState, ExecutionEnv};
use crate::authority_client::{AuthorityAPI, NetworkAuthorityClient};
use crate::authority_server::AuthorityServer;
use crate::consensus_adapter::{ConsensusAdapter, ConsensusClient};
use crate::consensus_handler::SequencedConsensusTransactionKey;
use crate::consensus_test_utils::{
    make_consensus_adapter_for_test, make_consensus_adapter_with_client_for_test,
};
use crate::consensus_transaction_pool::{
    ConsensusTransactionPool, SubmissionPriority, TransactionPoolContext,
};
use crate::mock_consensus::with_block_status;

use super::{AuthorityServerHandle, UserSubmissionPath, ValidatorService, ValidatorServiceMetrics};

struct TestContext {
    state: Arc<AuthorityState>,
    _server_handle: AuthorityServerHandle,
    client: NetworkAuthorityClient,
    sender: SuiAddress,
    keypair: AccountKeyPair,
    gas_object_ref: ObjectRef,
}

impl TestContext {
    async fn new() -> Self {
        // Default: transactions execute, blocks immediately sequenced; extra responses cover
        // tests that submit multiple transactions.
        Self::new_with_consensus(
            true,
            vec![
                with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
                with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
                with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
                with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
                with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
            ],
        )
        .await
    }

    async fn new_with_consensus(
        execute: bool,
        block_status_receivers: Vec<crate::consensus_adapter::BlockStatusReceiver>,
    ) -> Self {
        Self::new_with_adapter(|authority| {
            make_consensus_adapter_for_test(
                authority,
                HashSet::new(),
                execute,
                block_status_receivers,
            )
        })
        .await
    }

    async fn new_with_consensus_client(consensus_client: Arc<dyn ConsensusClient>) -> Self {
        Self::new_with_adapter(|authority| {
            make_consensus_adapter_with_client_for_test(&authority, consensus_client, 100_000)
        })
        .await
    }

    async fn new_with_adapter(
        make_adapter: impl FnOnce(Arc<AuthorityState>) -> Arc<ConsensusAdapter>,
    ) -> Self {
        Self::new_with_committee_size_and_adapter(None, make_adapter).await
    }

    async fn new_with_committee_size_and_adapter(
        committee_size: Option<NonZeroUsize>,
        make_adapter: impl FnOnce(Arc<AuthorityState>) -> Arc<ConsensusAdapter>,
    ) -> Self {
        telemetry_subscribers::init_for_testing();
        let (sender, keypair) = get_account_key_pair();
        let gas_object = Object::with_owner_for_testing(sender);
        let gas_object_ref = gas_object.compute_object_reference();
        let builder = TestAuthorityBuilder::new()
            // Several tests assert that a resubmission is still suppressed as a recent duplicate;
            // pin a dedup window far longer than any test's runtime so entries cannot expire
            // mid-test under CI load (the default window is only 1s of wall-clock time).
            .with_recent_submission_dedup_window_ms(600_000);
        // Hold the config alive for as long as the builder borrows it.
        let network_config = committee_size.map(|size| {
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(size)
                .with_objects(vec![gas_object.clone()])
                .build()
        });
        let authority = match &network_config {
            Some(network_config) => builder.with_network_config(network_config, 0).build().await,
            None => builder.with_starting_objects(&[gas_object]).build().await,
        };

        let adapter = make_adapter(authority.clone());
        let server =
            AuthorityServer::new_for_test_with_consensus_adapter(authority.clone(), adapter);
        let server_handle = server.spawn_for_test().await.unwrap();
        let client = NetworkAuthorityClient::connect(
            server_handle.address(),
            authority.config.network_key_pair().public().to_owned(),
        )
        .await
        .unwrap();

        Self {
            state: authority,
            _server_handle: server_handle,
            client,
            sender,
            keypair,
            gas_object_ref,
        }
    }

    fn build_test_transaction(&self) -> Transaction {
        let tx_data = TestTransactionBuilder::new(
            self.sender,
            self.gas_object_ref,
            self.state.reference_gas_price_for_testing().unwrap(),
        )
        .transfer_sui(None, self.sender)
        .build();
        to_sender_signed_transaction(tx_data, &self.keypair)
    }

    fn build_submit_request(&self, transaction: Transaction) -> SubmitTxRequest {
        SubmitTxRequest {
            transaction: Some(transaction),
            ping_type: None,
        }
    }
}

struct BlockingConsensusClient {
    first_submit_seen: tokio::sync::watch::Sender<bool>,
    release_first_submit: tokio::sync::watch::Sender<bool>,
    submit_count: AtomicUsize,
}

impl BlockingConsensusClient {
    fn new() -> Arc<Self> {
        let (first_submit_seen, _) = tokio::sync::watch::channel(false);
        let (release_first_submit, _) = tokio::sync::watch::channel(false);
        Arc::new(Self {
            first_submit_seen,
            release_first_submit,
            submit_count: AtomicUsize::new(0),
        })
    }

    fn subscribe_first_submit(&self) -> tokio::sync::watch::Receiver<bool> {
        self.first_submit_seen.subscribe()
    }

    fn release_first_submit(&self) {
        let _ = self.release_first_submit.send(true);
    }

    fn submit_count(&self) -> usize {
        self.submit_count.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl ConsensusClient for BlockingConsensusClient {
    async fn submit(
        &self,
        transactions: &[ConsensusTransaction],
        epoch_store: &Arc<AuthorityPerEpochStore>,
    ) -> sui_types::error::SuiResult<(
        Vec<ConsensusPosition>,
        crate::consensus_adapter::BlockStatusReceiver,
    )> {
        let submit_index = self.submit_count.fetch_add(1, Ordering::SeqCst);
        if submit_index == 0 {
            let _ = self.first_submit_seen.send(true);
            let mut release_first_submit = self.release_first_submit.subscribe();
            while !*release_first_submit.borrow() {
                release_first_submit
                    .changed()
                    .await
                    .map_err(|_| SuiError::from("blocking consensus release channel closed"))?;
            }
        }

        let consensus_positions = transactions
            .iter()
            .enumerate()
            .map(|(index, _)| ConsensusPosition {
                epoch: epoch_store.epoch(),
                block: BlockRef::MIN,
                index: index as u16,
            })
            .collect();

        Ok((
            consensus_positions,
            with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
        ))
    }
}

#[sim_test]
async fn test_submit_transaction_success() {
    let test_context = TestContext::new().await;

    let transaction = test_context.build_test_transaction();
    let request = test_context.build_submit_request(transaction);

    let response = test_context
        .client
        .submit_transaction(request, None)
        .await
        .unwrap();

    // Verify we got a consensus position back
    assert_eq!(response.results.len(), 1);
    match &response.results[0] {
        SubmitTxResult::Submitted { consensus_position } => {
            assert_eq!(consensus_position.index, 0);
        }
        _ => panic!("Expected Submitted response"),
    };
}

#[sim_test]
async fn test_duplicate_submission_suppressed_within_window() {
    // `execute = false` so the duplicate reaches the recent-submission check rather than being
    // short-circuited by the executed-effects path.
    let test_context = TestContext::new_with_consensus(
        false,
        vec![with_block_status(BlockStatus::Sequenced(BlockRef::MIN))],
    )
    .await;

    let transaction = test_context.build_test_transaction();
    let tx_digest = *transaction.digest();

    // First submission is accepted.
    let first = test_context
        .client
        .submit_transaction(test_context.build_submit_request(transaction.clone()), None)
        .await
        .unwrap();
    assert!(
        matches!(first.results[0], SubmitTxResult::Submitted { .. }),
        "first submission should be accepted, got {:?}",
        first.results[0]
    );

    // Resubmitting the same transaction within the window is suppressed.
    let second = test_context
        .client
        .submit_transaction(test_context.build_submit_request(transaction), None)
        .await
        .unwrap();
    match &second.results[0] {
        SubmitTxResult::Rejected { error } => match error.clone().into_inner() {
            SuiErrorKind::TransactionSubmitted { digest } => assert_eq!(digest, tx_digest),
            other => panic!("unexpected rejection error kind: {other:?}"),
        },
        other => panic!("expected duplicate submission to be rejected, got {other:?}"),
    }
}

#[sim_test]
async fn test_concurrent_duplicate_submission_rejected_as_inflight() {
    let consensus_client = BlockingConsensusClient::new();
    let mut first_submit_seen = consensus_client.subscribe_first_submit();
    let test_context = TestContext::new_with_consensus_client(consensus_client.clone()).await;

    let transaction = test_context.build_test_transaction();
    let tx_digest = *transaction.digest();

    let first_client = test_context.client.clone();
    let first_request = test_context.build_submit_request(transaction.clone());
    let first_submit =
        tokio::spawn(async move { first_client.submit_transaction(first_request, None).await });

    tokio::time::timeout(Duration::from_secs(10), async {
        while !*first_submit_seen.borrow() {
            first_submit_seen
                .changed()
                .await
                .expect("blocking consensus client should remain alive");
        }
    })
    .await
    .expect("first submission should reach consensus client");
    assert_eq!(consensus_client.submit_count(), 1);

    let second = test_context
        .client
        .submit_transaction(test_context.build_submit_request(transaction), None)
        .await
        .unwrap();

    assert_eq!(second.results.len(), 1);
    match &second.results[0] {
        SubmitTxResult::Rejected { error } => match error.as_inner() {
            SuiErrorKind::TransactionSubmitted { digest } => {
                assert_eq!(*digest, tx_digest);
            }
            other => panic!("unexpected rejection error kind: {other:?}"),
        },
        other => panic!("expected concurrent duplicate to be rejected, got {other:?}"),
    }
    assert_eq!(
        consensus_client.submit_count(),
        1,
        "concurrent duplicate should be rejected before consensus submission"
    );

    consensus_client.release_first_submit();
    let first = first_submit.await.unwrap().unwrap();
    assert_eq!(first.results.len(), 1);
    assert!(
        matches!(first.results[0], SubmitTxResult::Submitted { .. }),
        "first submission should complete after release, got {:?}",
        first.results[0]
    );
}

#[sim_test]
async fn test_submit_ping_request() {
    let test_context = TestContext::new().await;

    println!("Case 1. Ping request cannot contain transactions.");
    {
        let request = RawSubmitTxRequest {
            transactions: vec![vec![0xFF, 0xFF, 0xFF].into()],
            submit_type: SubmitTxType::Ping.into(),
        };

        let response = test_context
            .client
            .client()
            .unwrap()
            .submit_transaction(request)
            .await;
        assert!(response.is_err());
        let error: SuiError = response.unwrap_err().into();
        assert!(matches!(
            error.into_inner(),
            SuiErrorKind::InvalidRequest { .. }
        ));
    }

    println!("Case 2. Valid ping request.");
    {
        // Submit an empty array of transactions.
        // The request should explicitly set type to `ping` to indicate a ping check.
        let request = RawSubmitTxRequest {
            transactions: vec![],
            submit_type: SubmitTxType::Ping.into(),
        };

        let response = test_context
            .client
            .client()
            .unwrap()
            .submit_transaction(request)
            .await
            .unwrap();

        // Verify we got a consensus position back
        let response: SubmitTxResponse = response.into_inner().try_into().unwrap();
        assert_eq!(response.results.len(), 1);
        match &response.results[0] {
            SubmitTxResult::Submitted { consensus_position } => {
                assert_eq!(consensus_position.index, PING_TRANSACTION_INDEX);
                assert_eq!(consensus_position.block, BlockRef::MIN);
            }
            _ => panic!("Expected Submitted response"),
        };
    }
}

#[sim_test]
async fn test_submit_transaction_invalid_transaction() {
    let test_context = TestContext::new().await;

    // Create an invalid request with malformed transaction bytes
    let request = RawSubmitTxRequest {
        transactions: vec![vec![0xFF, 0xFF, 0xFF].into()],
        ..Default::default()
    };

    // Submit request with GRPC client directly.
    let response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await;

    assert!(response.is_err());
}

// test transaction submission after already executed.
#[sim_test]
async fn test_submit_transaction_already_executed() {
    let test_context = TestContext::new().await;

    let transaction = test_context.build_test_transaction();
    let request = test_context.build_submit_request(transaction.clone());

    let epoch_store = test_context.state.epoch_store_for_testing();
    let verified_transaction = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(transaction),
        epoch_store.epoch(),
        1,
    );
    test_context
        .state
        .try_execute_immediately(&verified_transaction, ExecutionEnv::new(), &epoch_store)
        .unwrap();

    // Submit the same transaction that has already been executed.
    let response2 = test_context
        .client
        .submit_transaction(request, None)
        .await
        .unwrap();
    // Verify we got the full effects back.
    assert_eq!(response2.results.len(), 1);
    match &response2.results[0] {
        SubmitTxResult::Executed {
            effects_digest,
            details,
        } => {
            let details = details.as_ref().unwrap();
            assert_eq!(*effects_digest, details.effects.digest());
            assert_eq!(
                verified_transaction.digest(),
                details.effects.transaction_digest()
            );
        }
        _ => panic!("Expected Executed response"),
    };
}

// Test that the already-executed fast path refuses to report effects that contradict
// effects the validator previously signed for the same transaction.
#[sim_test]
async fn test_submit_transaction_refuses_contradicting_previously_signed() {
    let test_context = TestContext::new().await;

    let transaction = test_context.build_test_transaction();
    let request = test_context.build_submit_request(transaction.clone());

    let epoch_store = test_context.state.epoch_store_for_testing();
    let verified_transaction = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(transaction),
        epoch_store.epoch(),
        1,
    );
    let tx_digest = *verified_transaction.digest();
    let (effects, _) = test_context
        .state
        .try_execute_immediately(&verified_transaction, ExecutionEnv::new(), &epoch_store)
        .unwrap();

    // Record a signed digest that differs from the executed effects, simulating divergent
    // re-execution after the effects were signed.
    let previously_signed_digest = TransactionEffectsDigest::random();
    assert_ne!(previously_signed_digest, effects.digest());
    let signature = AuthoritySignInfo::new(
        epoch_store.epoch(),
        &TransactionEffects::default(),
        Intent::sui_app(IntentScope::TransactionEffects),
        test_context.state.name,
        &*test_context.state.secret,
    );
    epoch_store
        .insert_effects_digest_and_signature(&tx_digest, &previously_signed_digest, &signature)
        .unwrap();

    let response = test_context
        .client
        .submit_transaction(request, None)
        .await
        .unwrap();
    assert_eq!(response.results.len(), 1);
    match &response.results[0] {
        SubmitTxResult::Rejected { error } => {
            assert!(matches!(
                error.as_inner(),
                SuiErrorKind::GenericAuthorityError { error }
                    if error.contains("differs from previously signed effects digest")
            ));
        }
        _ => panic!("Expected Rejected response"),
    }
}

// Test that a transaction already processed by consensus this epoch but not yet executed
// (e.g. deferred) is suppressed rather than resubmitted to consensus.
#[sim_test]
async fn test_submit_transaction_consensus_message_processed() {
    let test_context = TestContext::new().await;

    let transaction = test_context.build_test_transaction();
    let tx_digest = *transaction.digest();
    let request = test_context.build_submit_request(transaction);

    // Mark the transaction as processed by consensus without executing it, simulating a
    // sequenced-but-deferred transaction. Its gas object is still unspent, so without the
    // is_consensus_message_processed check it would be resubmitted to consensus.
    let epoch_store = test_context.state.epoch_store_for_testing();
    epoch_store.test_insert_user_signature(tx_digest, vec![]);

    let response = test_context
        .client
        .submit_transaction(request, None)
        .await
        .unwrap();
    assert_eq!(response.results.len(), 1);
    match &response.results[0] {
        SubmitTxResult::Rejected { error } => {
            assert!(
                matches!(
                    error.as_inner(),
                    SuiErrorKind::TransactionProcessing { digest, .. } if *digest == tx_digest
                ),
                "unexpected rejection error: {error}"
            );
        }
        other => panic!("Expected Rejected response, got {other:?}"),
    };
}

// Test that resubmitting a consensus-processed transaction whose owned inputs are no
// longer live (e.g. a dropped owned-object conflict loser after the winner executed)
// returns the concrete, non-retriable validation error instead of the generic,
// retriable TransactionProcessing suppression.
#[sim_test]
async fn test_submit_transaction_consensus_message_processed_with_stale_inputs() {
    let test_context = TestContext::new().await;
    let epoch_store = test_context.state.epoch_store_for_testing();

    // The "loser" spends the gas object at its current version.
    let loser = test_context.build_test_transaction();
    let loser_digest = *loser.digest();
    let request = test_context.build_submit_request(loser);

    // Execute a different transaction spending the same gas object, advancing its
    // version past the loser's input.
    let winner_data = TestTransactionBuilder::new(
        test_context.sender,
        test_context.gas_object_ref,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(Some(1), test_context.sender)
    .build();
    let winner = to_sender_signed_transaction(winner_data, &test_context.keypair);
    assert_ne!(*winner.digest(), loser_digest);
    let winner = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(winner),
        epoch_store.epoch(),
        1,
    );
    test_context
        .state
        .try_execute_immediately(&winner, ExecutionEnv::new(), &epoch_store)
        .unwrap();

    // Mark the loser as consensus-processed, as the commit handler does for dropped
    // transactions.
    epoch_store.test_insert_user_signature(loser_digest, vec![]);

    let response = test_context
        .client
        .submit_transaction(request, None)
        .await
        .unwrap();
    assert_eq!(response.results.len(), 1);
    match &response.results[0] {
        SubmitTxResult::Rejected { error } => {
            assert!(
                matches!(
                    error.as_inner(),
                    SuiErrorKind::UserInputError {
                        error: UserInputError::ObjectVersionUnavailableForConsumption { .. }
                    }
                ),
                "expected stale-version rejection, got: {error}"
            );
        }
        other => panic!("Expected Rejected response, got {other:?}"),
    };
}

// Test that resubmitting a consensus-processed transaction whose owned input is locked
// by a different transaction (a dropped conflict loser whose winner has not executed
// yet, so version validation alone still passes) returns the terminal
// ObjectLockConflict instead of the retriable TransactionProcessing suppression.
#[sim_test]
async fn test_submit_transaction_consensus_message_processed_with_lock_conflict() {
    let test_context = TestContext::new().await;
    let epoch_store = test_context.state.epoch_store_for_testing();

    let loser = test_context.build_test_transaction();
    let loser_digest = *loser.digest();
    let request = test_context.build_submit_request(loser);

    // The winner holds the epoch lock on the shared gas object but has not executed.
    let winner_digest = sui_types::digests::TransactionDigest::random();
    epoch_store.insert_object_locks_for_test(&[(test_context.gas_object_ref, winner_digest)]);
    epoch_store.test_insert_user_signature(loser_digest, vec![]);

    let response = test_context
        .client
        .submit_transaction(request, None)
        .await
        .unwrap();
    assert_eq!(response.results.len(), 1);
    match &response.results[0] {
        SubmitTxResult::Rejected { error } => {
            assert!(
                matches!(
                    error.as_inner(),
                    SuiErrorKind::ObjectLockConflict { pending_transaction, .. }
                        if *pending_transaction == winner_digest
                ),
                "expected lock-conflict rejection, got: {error}"
            );
        }
        other => panic!("Expected Rejected response, got {other:?}"),
    };
}

#[sim_test]
async fn test_submit_transaction_wrong_epoch() {
    let test_context = TestContext::new().await;
    test_context.state.reconfigure_for_testing().await;

    // Build a transaction with wrong epoch
    let tx_data = TestTransactionBuilder::new(
        test_context.sender,
        test_context.gas_object_ref,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();

    // Manually set wrong epoch
    let mut tx_data = tx_data;
    *tx_data.expiration_mut_for_testing() = TransactionExpiration::Epoch(0);

    let transaction = to_sender_signed_transaction(tx_data, &test_context.keypair);
    let request = test_context.build_submit_request(transaction);

    let response = test_context.client.submit_transaction(request, None).await;
    assert!(response.is_err());
}

/// A transaction that does not name this validator among its proposers must be rejected at
/// admission rather than submitted to consensus.
#[sim_test]
async fn test_submit_transaction_disallowed_proposer() {
    const COMMITTEE_SIZE: u32 = 4;
    let test_context = TestContext::new_with_committee_size_and_adapter(
        NonZeroUsize::new(COMMITTEE_SIZE as usize),
        |authority| {
            make_consensus_adapter_for_test(
                authority,
                HashSet::new(),
                true,
                vec![with_block_status(BlockStatus::Sequenced(BlockRef::MIN))],
            )
        },
    )
    .await;

    let epoch_store = test_context.state.epoch_store_for_testing();
    assert!(epoch_store.protocol_config().allowed_proposers());
    let own_index = epoch_store.own_committee_index().unwrap();
    let others: Vec<u32> = (0..COMMITTEE_SIZE).filter(|i| *i != own_index).collect();

    let build = |proposers: Vec<u32>| {
        let mut tx_data = TestTransactionBuilder::new(
            test_context.sender,
            test_context.gas_object_ref,
            test_context
                .state
                .reference_gas_price_for_testing()
                .unwrap(),
        )
        .transfer_sui(None, test_context.sender)
        .build();
        *tx_data.expiration_mut_for_testing() = TransactionExpiration::Validity {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: test_context.state.get_chain_identifier(),
            nonce: 0,
            allowed_proposers: Some(AllowedProposers {
                epoch: epoch_store.epoch(),
                proposers: NonEmpty::from_vec(proposers).unwrap(),
            }),
        };
        test_context
            .build_submit_request(to_sender_signed_transaction(tx_data, &test_context.keypair))
    };

    let response = test_context
        .client
        .submit_transaction(build(others.clone()), None)
        .await;
    assert!(response.is_err(), "{response:?}");

    let response = test_context
        .client
        .submit_transaction(build(vec![own_index]), None)
        .await;
    assert!(response.is_ok(), "{response:?}");
}

#[sim_test]
async fn test_submit_transaction_signature_verification_failure() {
    let test_context = TestContext::new().await;

    let tx_data = TestTransactionBuilder::new(
        test_context.sender,
        test_context.gas_object_ref,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();

    // Sign with a different keypair to cause signature verification failure
    let (_, wrong_keypair) = get_account_key_pair();
    let transaction = to_sender_signed_transaction(tx_data, &wrong_keypair);
    let request = test_context.build_submit_request(transaction);

    let response = test_context.client.submit_transaction(request, None).await;
    assert!(response.is_err());
}

#[sim_test]
async fn test_submit_transaction_gas_object_validation() {
    let test_context = TestContext::new().await;

    // Build a transaction with an invalid gas object reference
    let invalid_gas_ref = random_object_ref();
    let tx_data = TestTransactionBuilder::new(
        test_context.sender,
        invalid_gas_ref,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();

    let transaction = to_sender_signed_transaction(tx_data, &test_context.keypair);
    let request = test_context.build_submit_request(transaction);

    // Because the error comes from validating transaction input, the response should contain SubmitTxResult
    // with the Rejected variant.
    let response = test_context.client.submit_transaction(request, None).await;
    let result: SubmitTxResult = response.unwrap().results.first().unwrap().clone();
    assert!(
        matches!(result, SubmitTxResult::Rejected { error } if matches!(error.as_inner(), SuiErrorKind::UserInputError {
                        error: UserInputError::ObjectNotFound { .. }
        }))
    );
}

#[sim_test]
async fn test_submit_batched_transactions() {
    let test_context = TestContext::new().await;

    let tx1 = test_context.build_test_transaction();

    // Build a distinct, non-conflicting second transaction from its own gas object so both are
    // submitted (identical transactions would be deduped as duplicate resubmissions).
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);
    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    // Build request with batched transactions.
    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        ..Default::default()
    };

    // Submit request with batched transactions, using grpc client directly.
    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    // Verify we got results for both transactions
    assert_eq!(raw_response.results.len(), 2);

    // Both should be submitted to consensus
    for result in raw_response.results {
        match result.inner {
            Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_)) => {
                // Expected: transactions were submitted to consensus
            }
            _ => panic!("Expected Submitted status for all transactions"),
        }
    }
}

// A repeated transaction in a plain batch rejects only the repeated index with
// `RepeatedTransactions`; the first occurrence is still submitted.
#[sim_test]
async fn test_submit_batched_transactions_with_repeated_transaction() {
    let test_context = TestContext::new().await;

    let tx = test_context.build_test_transaction();
    let tx_digest = *tx.digest();

    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx).unwrap().into(),
            bcs::to_bytes(&tx).unwrap().into(),
        ],
        ..Default::default()
    };

    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(raw_response.results.len(), 2);
    let result0: SubmitTxResult = raw_response.results[0].clone().try_into().unwrap();
    let result1: SubmitTxResult = raw_response.results[1].clone().try_into().unwrap();

    assert!(
        matches!(result0, SubmitTxResult::Submitted { .. }),
        "expected first occurrence to be submitted, got: {result0:?}"
    );
    match result1 {
        SubmitTxResult::Rejected { error } => assert!(
            matches!(
                error.as_inner(),
                SuiErrorKind::UserInputError {
                    error: UserInputError::RepeatedTransactions { digest }
                } if *digest == tx_digest
            ),
            "expected RepeatedTransactions for repeated index, got: {error}"
        ),
        other => panic!("expected repeated index to be rejected, got: {other:?}"),
    }
}

#[sim_test]
async fn test_submit_batched_transactions_with_already_executed() {
    let test_context = TestContext::new().await;

    // Create 1st transaction and execute it
    let tx1 = test_context.build_test_transaction();
    let epoch_store = test_context.state.epoch_store_for_testing();
    let verified_tx1 = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(tx1.clone()),
        epoch_store.epoch(),
        1,
    );
    test_context
        .state
        .try_execute_immediately(&verified_tx1, ExecutionEnv::new(), &epoch_store)
        .unwrap();

    // Create 2nd transaction (not executed)
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);

    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    // Build request with both transactions
    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        ..Default::default()
    };

    // Submit both transactions, using grpc client directly.
    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    // Verify we got results for both transactions
    assert_eq!(raw_response.results.len(), 2);

    // First should be already executed, second should be submitted
    match &raw_response.results[0].inner {
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Executed(_)) => {
            // Expected: first transaction was already executed
        }
        _ => panic!("Expected Executed status for first transaction"),
    }

    match &raw_response.results[1].inner {
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_)) => {
            // Expected: second transaction was submitted to consensus
        }
        _ => panic!("Expected Submitted status for second transaction"),
    }
}

// A batch containing a transaction that is already being processed by consensus must NOT fail the
// whole request. The already-processing transaction is reported per-tx as
// `Rejected { TransactionProcessing }` (a retriable rejection), while the rest of the batch still
// returns its consensus position.
#[sim_test]
async fn test_submit_batched_transactions_with_already_processing() {
    let test_context = TestContext::new().await;
    let epoch_store = test_context.state.epoch_store_for_testing();

    // tx1: mark as already sequenced by consensus so the validator must not resubmit it.
    let tx1 = test_context.build_test_transaction();
    epoch_store.test_insert_user_signature(*tx1.digest(), vec![]);

    // tx2: a distinct, fresh transaction that should be submitted normally.
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);
    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        ..Default::default()
    };

    // The whole RPC must still succeed (no top-level error).
    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(raw_response.results.len(), 2);

    let result0: SubmitTxResult = raw_response.results[0].clone().try_into().unwrap();
    let result1: SubmitTxResult = raw_response.results[1].clone().try_into().unwrap();

    // tx1 is rejected specifically because it is already being processed by consensus.
    match result0 {
        SubmitTxResult::Rejected { error } => assert!(
            matches!(
                error.as_inner(),
                SuiErrorKind::TransactionProcessing { digest, .. } if *digest == *tx1.digest()
            ),
            "expected TransactionProcessing for tx1, got: {error}"
        ),
        other => {
            panic!("Expected Rejected status for already-processing transaction, got: {other:?}")
        }
    }

    // tx2 is still submitted to consensus.
    match result1 {
        SubmitTxResult::Submitted { .. } => {}
        other => panic!("Expected Submitted status for fresh transaction, got: {other:?}"),
    }
}

#[sim_test]
async fn test_submit_soft_bundle_transactions() {
    let test_context = TestContext::new().await;

    let tx1 = test_context.build_test_transaction();

    // tx2 must be distinct from tx1: a soft bundle may not repeat a transaction.
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);
    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    // Build request with batched transactions.
    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        submit_type: SubmitTxType::SoftBundle.into(),
    };

    // Submit request with batched transactions, using grpc client directly.
    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    // Verify we got results for both transactions
    assert_eq!(raw_response.results.len(), 2);

    // Both should be submitted to consensus
    for result in raw_response.results {
        match result.inner {
            Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_)) => {
                // Expected: transactions were submitted to consensus
            }
            _ => panic!("Expected Submitted status for all transactions"),
        }
    }
}

// A soft bundle that repeats the same transaction is rejected outright, without reserving the
// transaction's digest.
#[sim_test]
async fn test_submit_soft_bundle_with_repeated_transaction() {
    let test_context = TestContext::new().await;

    let tx = test_context.build_test_transaction();
    let tx_digest = *tx.digest();

    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx).unwrap().into(),
            bcs::to_bytes(&tx).unwrap().into(),
        ],
        submit_type: SubmitTxType::SoftBundle.into(),
    };

    let response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await;
    assert!(response.is_err());
    let error: SuiError = response.unwrap_err().into();
    assert!(
        matches!(
            error.into_inner(),
            SuiErrorKind::UserInputError {
                error: UserInputError::RepeatedTransactions { digest }
            } if digest == tx_digest
        ),
        "expected RepeatedTransactions error"
    );

    // The refused request submitted nothing, so it does not leave the digest recorded as
    // recently submitted, and a request with the transaction alone is submitted.
    let request = RawSubmitTxRequest {
        transactions: vec![bcs::to_bytes(&tx).unwrap().into()],
        submit_type: SubmitTxType::Default.into(),
    };
    let response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();
    assert!(
        matches!(
            response.results[0].inner,
            Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_))
        ),
        "expected the transaction to be submitted, got {:?}",
        response.results[0]
    );
}

#[sim_test]
async fn test_submit_soft_bundle_transactions_with_already_executed() {
    let test_context = TestContext::new().await;

    // Create 1st transaction and execute it
    let tx1 = test_context.build_test_transaction();
    let epoch_store = test_context.state.epoch_store_for_testing();
    let verified_tx1 = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(tx1.clone()),
        epoch_store.epoch(),
        1,
    );
    test_context
        .state
        .try_execute_immediately(&verified_tx1, ExecutionEnv::new(), &epoch_store)
        .unwrap();

    // Create 2nd transaction (not executed)
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);

    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    // Build request with both transactions
    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        submit_type: SubmitTxType::SoftBundle.into(),
    };

    // Submit request with batched transactions, using grpc client directly.
    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    // First should be already executed, second should be submitted
    match &raw_response.results[0].inner {
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Executed(_)) => {
            // Expected: first transaction was already executed
        }
        _ => panic!("Expected Executed status for first transaction"),
    }

    match &raw_response.results[1].inner {
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_)) => {
            // Expected: second transaction was submitted to consensus
        }
        _ => panic!("Expected Submitted status for second transaction"),
    }
}

// Test that a transaction already processed by consensus (but not executed) is removed from a
// soft bundle before submission, while the remaining transactions in the bundle are still
// submitted to consensus.
#[sim_test]
async fn test_submit_soft_bundle_transactions_with_consensus_message_processed() {
    let test_context = TestContext::new().await;

    // 1st transaction: mark as already processed by consensus without executing it.
    let tx1 = test_context.build_test_transaction();
    let tx1_digest = *tx1.digest();
    let epoch_store = test_context.state.epoch_store_for_testing();
    epoch_store.test_insert_user_signature(tx1_digest, vec![]);

    // 2nd transaction: a fresh, unprocessed transaction with its own gas object.
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);

    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        submit_type: SubmitTxType::SoftBundle.into(),
    };

    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(raw_response.results.len(), 2);

    // The already-processed transaction is rejected and excluded from the bundle submitted to
    // consensus; the remaining transaction is still submitted.
    match &raw_response.results[0].inner {
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Rejected(_)) => {}
        other => {
            panic!("Expected Rejected status for already-processed transaction, got {other:?}")
        }
    }
    match &raw_response.results[1].inner {
        Some(sui_types::messages_grpc::RawValidatorSubmitStatus::Submitted(_)) => {}
        other => panic!("Expected Submitted status for remaining transaction, got {other:?}"),
    }
}

#[sim_test]
async fn test_submit_oversized_transaction() {
    use sui_types::base_types::dbg_addr;
    use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
    use sui_types::transaction::TransactionData;

    let test_context = TestContext::new().await;

    let max_txn_size = test_context
        .state
        .epoch_store_for_testing()
        .protocol_config()
        .max_tx_size_bytes() as usize;

    // Get the gas object to use for the transaction
    let gas_object = test_context
        .state
        .get_object(&test_context.gas_object_ref.0)
        .unwrap();
    let full_object_ref = gas_object.compute_full_object_reference();
    let recipient = dbg_addr(2);

    // Construct an oversized transaction by putting lots of commands in it
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        // Put a lot of commands in the txn so it's large
        for _ in 0..(1024 * 16) {
            builder.transfer_object(recipient, full_object_ref).unwrap();
        }
        builder.finish()
    };

    let txn_data = TransactionData::new_programmable(
        test_context.sender,
        vec![test_context.gas_object_ref],
        pt,
        0,
        0,
    );

    let txn = to_sender_signed_transaction(txn_data, &test_context.keypair);
    let tx_size = bcs::serialized_size(&txn).unwrap();

    // Making sure the txn is larger than the max txn size
    assert!(tx_size > max_txn_size);

    let request = test_context.build_submit_request(txn);
    let response = test_context.client.submit_transaction(request, None).await;

    // The txn should be rejected due to its size
    assert!(response.is_err());
    let error_str = response.unwrap_err().to_string();
    assert!(
        error_str.contains("serialized transaction size exceeded maximum"),
        "Expected size limit error but got: {error_str}"
    );
}

// A batch containing a transaction that was already submitted (and is now in the recent-submission
// window) rejects only that index with `TransactionSubmitted`, while a fresh transaction in the
// same batch is still submitted.
#[sim_test]
async fn test_batch_with_recently_processed_duplicate_rejects_only_that_index() {
    // `execute = false` so the prior submission is suppressed via the recent-submission window
    // rather than short-circuited by the executed-effects path.
    let test_context = TestContext::new_with_consensus(
        false,
        vec![
            with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
            with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
        ],
    )
    .await;

    // tx1: submit it once so it is demoted into the recent-submission cache when the handler returns.
    let tx1 = test_context.build_test_transaction();
    let first = test_context
        .client
        .submit_transaction(test_context.build_submit_request(tx1.clone()), None)
        .await
        .unwrap();
    assert!(
        matches!(first.results[0], SubmitTxResult::Submitted { .. }),
        "first submission of tx1 should be accepted, got {:?}",
        first.results[0]
    );

    // tx2: a distinct, fresh transaction from its own gas object.
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);
    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    // Batch [tx1, tx2]: tx1 is a recent duplicate, tx2 is fresh.
    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        ..Default::default()
    };

    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(raw_response.results.len(), 2);
    let result0: SubmitTxResult = raw_response.results[0].clone().try_into().unwrap();
    let result1: SubmitTxResult = raw_response.results[1].clone().try_into().unwrap();

    // tx1 rejected specifically as a recent duplicate.
    match result0 {
        SubmitTxResult::Rejected { error } => match error.as_inner() {
            SuiErrorKind::TransactionSubmitted { digest } => {
                assert_eq!(*digest, *tx1.digest());
            }
            other => panic!("unexpected rejection error kind: {other:?}"),
        },
        other => panic!("expected tx1 to be rejected as recent duplicate, got: {other:?}"),
    }

    // tx2 still submitted to consensus.
    match result1 {
        SubmitTxResult::Submitted { .. } => {}
        other => panic!("expected tx2 to be submitted, got: {other:?}"),
    }
}

// Same per-index dedup inside an atomic soft bundle: a previously-submitted member is rejected
// with `TransactionSubmitted` while the fresh member is still submitted. Confirms the dedup is
// req_type-agnostic (the per-tx loop sets `results[idx]` regardless of submit type).
#[sim_test]
async fn test_soft_bundle_with_recently_processed_duplicate_rejects_only_that_index() {
    let test_context = TestContext::new_with_consensus(
        false,
        vec![
            with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
            with_block_status(BlockStatus::Sequenced(BlockRef::MIN)),
        ],
    )
    .await;

    // tx1: submit once so it is demoted into the recent-submission cache on handler return.
    let tx1 = test_context.build_test_transaction();
    let first = test_context
        .client
        .submit_transaction(test_context.build_submit_request(tx1.clone()), None)
        .await
        .unwrap();
    assert!(
        matches!(first.results[0], SubmitTxResult::Submitted { .. }),
        "first submission of tx1 should be accepted, got {:?}",
        first.results[0]
    );

    // tx2: distinct, fresh, same gas price (soft bundle requires a single shared gas price).
    let gas_object2 = Object::with_owner_for_testing(test_context.sender);
    let gas_object_ref2 = gas_object2.compute_object_reference();
    test_context.state.insert_genesis_object(gas_object2);
    let tx_data2 = TestTransactionBuilder::new(
        test_context.sender,
        gas_object_ref2,
        test_context
            .state
            .reference_gas_price_for_testing()
            .unwrap(),
    )
    .transfer_sui(None, test_context.sender)
    .build();
    let tx2 = to_sender_signed_transaction(tx_data2, &test_context.keypair);

    // Soft bundle [tx1, tx2]: tx1 is a recent duplicate, tx2 is fresh.
    let request = RawSubmitTxRequest {
        transactions: vec![
            bcs::to_bytes(&tx1).unwrap().into(),
            bcs::to_bytes(&tx2).unwrap().into(),
        ],
        submit_type: SubmitTxType::SoftBundle.into(),
    };

    let raw_response = test_context
        .client
        .client()
        .unwrap()
        .submit_transaction(request)
        .await
        .unwrap()
        .into_inner();

    assert_eq!(raw_response.results.len(), 2);
    let result0: SubmitTxResult = raw_response.results[0].clone().try_into().unwrap();
    let result1: SubmitTxResult = raw_response.results[1].clone().try_into().unwrap();

    match result0 {
        SubmitTxResult::Rejected { error } => match error.as_inner() {
            SuiErrorKind::TransactionSubmitted { digest } => {
                assert_eq!(*digest, *tx1.digest());
            }
            other => panic!("unexpected rejection error kind: {other:?}"),
        },
        other => panic!("expected tx1 to be rejected as recent duplicate, got: {other:?}"),
    }

    match result1 {
        SubmitTxResult::Submitted { .. } => {}
        other => panic!("expected tx2 to be submitted, got: {other:?}"),
    }
}

// Pull-mode (transaction pool) counterpart of `test_submit_batched_transactions_with_already_processing`:
// the pool reports an already-processed transaction with the same retriable
// `TransactionProcessing` error, whether it detects it when the transaction is inserted or when
// the proposer skips it. Both must surface as a per-transaction rejection, leaving the rest of
// the batch — and the request as a whole — unaffected.
#[sim_test]
async fn test_pool_mode_reports_processed_transactions_per_transaction() {
    telemetry_subscribers::init_for_testing();
    let (sender, keypair) = get_account_key_pair();
    let gas_objects: Vec<Object> = (0..3)
        .map(|_| Object::with_owner_for_testing(sender))
        .collect();
    let gas_object_refs: Vec<ObjectRef> = gas_objects
        .iter()
        .map(|object| object.compute_object_reference())
        .collect();
    let state = TestAuthorityBuilder::new()
        .with_starting_objects(&gas_objects)
        .build()
        .await;
    let epoch_store = state.epoch_store_for_testing().clone();

    let metrics = Arc::new(AdmissionQueueMetrics::new_for_tests());
    let pool = Arc::new(ConsensusTransactionPool::new_for_tests(
        epoch_store.clone(),
        state.get_cache_writer().clone(),
        10,
        metrics.clone(),
    ));
    let context = Arc::new(TransactionPoolContext::new_for_tests(
        metrics,
        state.get_cache_writer().clone(),
    ));
    context.set_active(epoch_store.epoch(), pool.clone());
    let service = ValidatorService::new(
        state.clone(),
        make_consensus_adapter_for_test(state.clone(), HashSet::new(), false, vec![]),
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
        // The socket-address source panics on a request without a peer address; no header is
        // set, so this resolves to no client address instead.
        Some(ClientIdSource::XForwardedFor(1)),
        UserSubmissionPath::Pool(context),
    );

    let gas_price = state.reference_gas_price_for_testing().unwrap();
    let transactions: Vec<Transaction> = gas_object_refs
        .iter()
        .map(|gas_object_ref| {
            let tx_data = TestTransactionBuilder::new(sender, *gas_object_ref, gas_price)
                .transfer_sui(None, sender)
                .build();
            to_sender_signed_transaction(tx_data, &keypair)
        })
        .collect();

    // The first transaction is recorded as executed in a checkpoint, which the pool rejects at
    // insert time. The other two are admitted.
    epoch_store
        .insert_finalized_transactions(&[*transactions[0].digest()], 1)
        .unwrap();

    let request = RawSubmitTxRequest {
        transactions: transactions
            .iter()
            .map(|transaction| bcs::to_bytes(transaction).unwrap().into())
            .collect(),
        ..Default::default()
    };
    let submit = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .handle_submit_transaction(sui_network::tonic::Request::new(request))
                .await
        }
    });
    while pool.queue_depth("user") < 2 {
        tokio::task::yield_now().await;
    }

    // The second transaction becomes processed while queued, so the proposer skips it.
    epoch_store.process_notifications(std::iter::once(
        &SequencedConsensusTransactionKey::External(ConsensusTransactionKey::Certificate(
            *transactions[1].digest(),
        )),
    ));
    let (taken, ack, _) = pool.take(10, usize::MAX);
    assert_eq!(taken.len(), 1, "only the live transaction is proposed");
    ack(BlockRef::MIN);

    let (response, _weight) = submit
        .await
        .unwrap()
        .expect("a processed transaction must not fail the request");
    let results = response.into_inner().results;
    assert_eq!(results.len(), 3);
    for (index, transaction) in transactions.iter().enumerate().take(2) {
        let result: SubmitTxResult = results[index].clone().try_into().unwrap();
        match result {
            SubmitTxResult::Rejected { error } => assert!(
                matches!(
                    error.as_inner(),
                    SuiErrorKind::TransactionProcessing { digest, .. }
                        if *digest == *transaction.digest()
                ),
                "expected TransactionProcessing at index {index}, got: {error}"
            ),
            other => panic!("expected Rejected at index {index}, got: {other:?}"),
        }
    }
    let result: SubmitTxResult = results[2].clone().try_into().unwrap();
    match result {
        SubmitTxResult::Submitted { .. } => {}
        other => panic!("expected the live transaction to be submitted, got: {other:?}"),
    }
}

/// Admission rejects a transaction before its `min_timestamp`, or more than the grace period
/// after its `max_timestamp`, by the local clock. A retry of an executed transaction gets its
/// effects even after its `max_timestamp`.
#[sim_test]
async fn test_submit_transaction_timestamp_window() {
    // The flag is devnet-only, and simtest-mainnet runs with the mainnet chain.
    let _guard = sui_protocol_config::ProtocolConfig::apply_overrides_for_testing(|_, mut c| {
        c.set_enable_timestamp_transaction_expiration_for_testing(true);
        c
    });
    let test_context = TestContext::new_with_consensus(
        false,
        (0..4)
            .map(|_| with_block_status(BlockStatus::Sequenced(BlockRef::MIN)))
            .collect(),
    )
    .await;
    let epoch_store = test_context.state.epoch_store_for_testing();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let build = |min_timestamp, max_timestamp, nonce| {
        let mut tx_data = TestTransactionBuilder::new(
            test_context.sender,
            test_context.gas_object_ref,
            test_context
                .state
                .reference_gas_price_for_testing()
                .unwrap(),
        )
        .transfer_sui(None, test_context.sender)
        .build();
        *tx_data.expiration_mut_for_testing() = TransactionExpiration::ValidDuring {
            min_epoch: Some(epoch_store.epoch()),
            max_epoch: Some(epoch_store.epoch()),
            min_timestamp,
            max_timestamp,
            chain: test_context.state.get_chain_identifier(),
            nonce,
        };
        to_sender_signed_transaction(tx_data, &test_context.keypair)
    };
    let submit = |transaction: Transaction| {
        let request = test_context.build_submit_request(transaction);
        async { test_context.client.submit_transaction(request, None).await }
    };

    let rejection = |response: Result<SubmitTxResponse, SuiError>| match response {
        Err(error) => error,
        Ok(response) => match &response.results[0] {
            SubmitTxResult::Rejected { error } => error.clone(),
            other => panic!("expected a rejection, got {other:?}"),
        },
    };

    let error = rejection(submit(build(Some(now_secs + 3_600), None, 0)).await);
    assert!(
        matches!(
            error.as_inner(),
            SuiErrorKind::TransactionNotYetValid { .. }
        ),
        "{error:?}"
    );

    let error = rejection(submit(build(None, Some(now_secs - 60), 1)).await);
    assert!(
        matches!(error.as_inner(), SuiErrorKind::TransactionExpired),
        "{error:?}"
    );

    // Within the grace period after `max_timestamp`.
    let response = submit(build(None, Some(now_secs - 2), 2)).await.unwrap();
    assert!(
        matches!(response.results[0], SubmitTxResult::Submitted { .. }),
        "{response:?}"
    );

    let response = submit(build(Some(now_secs - 60), Some(now_secs + 3_600), 3))
        .await
        .unwrap();
    assert!(
        matches!(response.results[0], SubmitTxResult::Submitted { .. }),
        "{response:?}"
    );

    let executed = build(None, Some(now_secs - 60), 4);
    let verified_transaction = VerifiedExecutableTransaction::new_from_checkpoint(
        VerifiedTransaction::new_unchecked(executed.clone()),
        epoch_store.epoch(),
        1,
    );
    test_context
        .state
        .try_execute_immediately(&verified_transaction, ExecutionEnv::new(), &epoch_store)
        .unwrap();
    let response = submit(executed).await.unwrap();
    assert!(
        matches!(response.results[0], SubmitTxResult::Executed { .. }),
        "{response:?}"
    );
}

// A transaction refused at admission because another queued transaction holds its gas object
// is reported per transaction, like a duplicate: the request succeeds for the admitted
// transaction and still counts as spam.
#[sim_test]
async fn test_pool_mode_reports_owned_object_conflict_per_transaction() {
    telemetry_subscribers::init_for_testing();
    let (sender, keypair) = get_account_key_pair();
    let gas_object = Object::with_owner_for_testing(sender);
    let gas_object_ref = gas_object.compute_object_reference();
    let state = TestAuthorityBuilder::new()
        .with_starting_objects(&[gas_object])
        .build()
        .await;
    let epoch_store = state.epoch_store_for_testing().clone();

    let metrics = Arc::new(AdmissionQueueMetrics::new_for_tests());
    let pool = Arc::new(ConsensusTransactionPool::new_for_tests(
        epoch_store.clone(),
        state.get_cache_writer().clone(),
        10,
        metrics.clone(),
    ));
    let context = Arc::new(TransactionPoolContext::new_for_tests(
        metrics.clone(),
        state.get_cache_writer().clone(),
    ));
    context.set_active(epoch_store.epoch(), pool.clone());
    let service = ValidatorService::new(
        state.clone(),
        make_consensus_adapter_for_test(state.clone(), HashSet::new(), false, vec![]),
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
        Some(ClientIdSource::XForwardedFor(1)),
        UserSubmissionPath::Pool(context),
    );

    let gas_price = state.reference_gas_price_for_testing().unwrap();
    let transactions: Vec<Transaction> = (0..2)
        .map(|_| {
            let tx_data = TestTransactionBuilder::new(sender, gas_object_ref, gas_price)
                .transfer_sui(None, SuiAddress::random_for_testing_only())
                .build();
            to_sender_signed_transaction(tx_data, &keypair)
        })
        .collect();

    let request = RawSubmitTxRequest {
        transactions: transactions
            .iter()
            .map(|transaction| bcs::to_bytes(transaction).unwrap().into())
            .collect(),
        ..Default::default()
    };
    let submit = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .handle_submit_transaction(sui_network::tonic::Request::new(request))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(30), async {
        while metrics.owned_object_conflicts.get() < 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the second transaction was never refused on the shared gas object");

    let (taken, ack, _) = pool.take(10, usize::MAX);
    assert_eq!(taken.len(), 1);
    ack(BlockRef::MIN);

    let (response, weight) = submit
        .await
        .unwrap()
        .expect("an owned-object conflict must not fail the request");
    assert_eq!(weight, Weight::one());
    let results = response.into_inner().results;
    assert_eq!(results.len(), 2);
    let first: SubmitTxResult = results[0].clone().try_into().unwrap();
    assert!(
        matches!(first, SubmitTxResult::Submitted { .. }),
        "expected the first transaction to be submitted, got: {first:?}"
    );
    let second: SubmitTxResult = results[1].clone().try_into().unwrap();
    match second {
        SubmitTxResult::Rejected { error } => assert!(
            matches!(
                error.as_inner(),
                SuiErrorKind::OwnedObjectConflict { object_id }
                    if *object_id == gas_object_ref.0
            ),
            "expected an owned-object conflict, got: {error}"
        ),
        other => panic!("expected the second transaction to be rejected, got: {other:?}"),
    }
}

const ALLOWED: usize = 0;
const OTHER: usize = 1;

/// A transaction in a handler test request: `(sender, gas price as a multiple of the reference
/// gas price, gas object)`. The sender is `ALLOWED` or `OTHER`, and the gas object is an index
/// into that sender's gas objects, so that two transactions can contend for one.
type TestTransaction = (usize, u64, usize);

/// Counts of `validator_service_priority_submission_outcomes` by label.
#[derive(Debug, Default, PartialEq, Eq)]
struct FastlaneOutcomes {
    admitted: u64,
    duplicate: u64,
    over_quota: u64,
    refused: u64,
}

impl FastlaneOutcomes {
    fn admitted(admitted: u64) -> Self {
        Self {
            admitted,
            ..Self::default()
        }
    }
}

// A transaction from an allowed sender is proposed ahead of a queued transaction that pays a
// higher gas price.
#[sim_test]
async fn test_pool_mode_allowed_sender_is_proposed_first() {
    let (indices, outcomes) = pool_mode_proposal_indices(
        true,
        100,
        vec![
            (SubmitTxType::Default, vec![(OTHER, 10, 0)]),
            (SubmitTxType::Default, vec![(ALLOWED, 1, 0)]),
        ],
    )
    .await;
    assert_eq!(indices, vec![vec![Some(1)], vec![Some(0)]]);
    assert_eq!(outcomes, FastlaneOutcomes::admitted(1));
}

// Without an allowed sender, transactions are ordered by gas price.
#[sim_test]
async fn test_pool_mode_orders_other_senders_by_gas_price() {
    let (indices, outcomes) = pool_mode_proposal_indices(
        false,
        100,
        vec![
            (SubmitTxType::Default, vec![(OTHER, 10, 0)]),
            (SubmitTxType::Default, vec![(ALLOWED, 1, 0)]),
        ],
    )
    .await;
    assert_eq!(indices, vec![vec![Some(0)], vec![Some(1)]]);
    assert_eq!(outcomes, FastlaneOutcomes::default());
}

// In a batch, each transaction's sender decides its own priority.
#[sim_test]
async fn test_pool_mode_batch_checks_each_sender() {
    let (indices, outcomes) = pool_mode_proposal_indices(
        true,
        100,
        vec![(SubmitTxType::Default, vec![(OTHER, 10, 0), (ALLOWED, 1, 0)])],
    )
    .await;
    assert_eq!(indices, vec![vec![Some(1), Some(0)]]);
    assert_eq!(outcomes, FastlaneOutcomes::admitted(1));
}

// A soft bundle is one group: it gets fastlane priority when every member's sender is allowed,
// and a bundle that mixes allowed and other senders is refused.
#[sim_test]
async fn test_pool_mode_soft_bundle_checks_every_sender() {
    let (indices, outcomes) = pool_mode_proposal_indices(
        true,
        100,
        vec![
            (SubmitTxType::Default, vec![(OTHER, 10, 0)]),
            (
                SubmitTxType::SoftBundle,
                vec![(ALLOWED, 1, 0), (ALLOWED, 1, 1)],
            ),
            (
                SubmitTxType::SoftBundle,
                vec![(ALLOWED, 2, 2), (OTHER, 2, 1)],
            ),
            (SubmitTxType::SoftBundle, vec![(OTHER, 2, 2), (OTHER, 2, 3)]),
        ],
    )
    .await;
    assert_eq!(
        indices,
        vec![
            vec![Some(2)],
            vec![Some(0), Some(1)],
            vec![],
            vec![Some(3), Some(4)]
        ]
    );
    assert_eq!(outcomes, FastlaneOutcomes::admitted(1));
}

// A group from allowed senders over the fastlane quota gets regular priority. A group that the
// pool refuses is counted as refused, even when it was over the quota first.
#[sim_test]
async fn test_pool_mode_counts_over_quota_and_refused_groups() {
    // 10% of capacity 10 allows only the first fastlane entry.
    let (indices, outcomes) = pool_mode_proposal_indices(
        true,
        10,
        vec![
            (SubmitTxType::Default, vec![(ALLOWED, 1, 0)]),
            (SubmitTxType::Default, vec![(ALLOWED, 1, 1)]),
            // Over the quota, it falls to regular priority and ties with the regular holder
            // of gas object 1, so it is refused.
            (SubmitTxType::Default, vec![(ALLOWED, 1, 1)]),
            (SubmitTxType::Default, vec![(OTHER, 10, 0)]),
        ],
    )
    .await;
    assert_eq!(
        indices,
        vec![vec![Some(0)], vec![Some(2)], vec![None], vec![Some(1)]]
    );
    assert_eq!(
        outcomes,
        FastlaneOutcomes {
            admitted: 1,
            duplicate: 0,
            over_quota: 1,
            refused: 1,
        }
    );
}

/// Submits each request in order to a pool-mode validator, waiting for each to reach the pool
/// or be refused. When `allow` is set, the validator allows `ALLOWED`; otherwise it allows
/// only an unrelated address. Returns the block index of every transaction, `None` for a
/// transaction refused as an owned-object conflict, or no indices for a request refused as a
/// whole, and the priority outcome counts.
async fn pool_mode_proposal_indices(
    allow: bool,
    fastlane_quota_percent: u8,
    requests: Vec<(SubmitTxType, Vec<TestTransaction>)>,
) -> (Vec<Vec<Option<u64>>>, FastlaneOutcomes) {
    telemetry_subscribers::init_for_testing();
    let senders: Vec<(SuiAddress, AccountKeyPair)> =
        (0..2).map(|_| get_account_key_pair()).collect();
    let gas_objects: Vec<Vec<Object>> = (0..2)
        .map(|sender| {
            let count = requests
                .iter()
                .flat_map(|(_, transactions)| transactions)
                .filter(|transaction| transaction.0 == sender)
                .map(|transaction| transaction.2 + 1)
                .max()
                .unwrap_or(0);
            (0..count)
                .map(|_| Object::with_owner_for_testing(senders[sender].0))
                .collect()
        })
        .collect();
    let state = TestAuthorityBuilder::new()
        .with_starting_objects(&gas_objects.concat())
        .build()
        .await;
    let epoch_store = state.epoch_store_for_testing().clone();

    let metrics = Arc::new(AdmissionQueueMetrics::new_for_tests());
    let pool = Arc::new(ConsensusTransactionPool::new(
        epoch_store.clone(),
        state.get_cache_writer().clone(),
        10,
        None,
        None,
        None,
        sui_config::node::DEFAULT_STAGGERED_HELD_QUOTA_PERCENT,
        fastlane_quota_percent,
        metrics.clone(),
        crate::consensus_adapter::ConsensusAdapterMetrics::new_test(),
    ));
    // A non-empty allowlist without the sender exercises the sender check, not just the
    // empty-set default.
    let allowed_sender = if allow {
        senders[ALLOWED].0
    } else {
        SuiAddress::random_for_testing_only()
    };
    let context = Arc::new(
        TransactionPoolContext::new_for_tests(metrics.clone(), state.get_cache_writer().clone())
            .with_priority_senders([allowed_sender]),
    );
    context.set_active(epoch_store.epoch(), pool.clone());
    let service_metrics = Arc::new(ValidatorServiceMetrics::new_for_tests());
    let service = ValidatorService::new(
        state.clone(),
        make_consensus_adapter_for_test(state.clone(), HashSet::new(), false, vec![]),
        service_metrics.clone(),
        Some(ClientIdSource::XForwardedFor(1)),
        UserSubmissionPath::Pool(context),
    );

    let rgp = state.reference_gas_price_for_testing().unwrap();
    let mut submissions = Vec::new();
    // Each queued entry or refusal is one step of progress: a batch transaction is its own
    // entry, and a soft bundle is one entry.
    let mut progress = 0;
    for (submit_type, request) in requests {
        let request_progress = match submit_type {
            SubmitTxType::SoftBundle => 1,
            _ => request.len() as u64,
        };
        progress += request_progress;
        let transactions = request
            .iter()
            .map(|&(sender, multiple, gas)| {
                let (address, keypair) = &senders[sender];
                let tx_data = TestTransactionBuilder::new(
                    *address,
                    gas_objects[sender][gas].compute_object_reference(),
                    rgp * multiple,
                )
                .transfer_sui(None, SuiAddress::random_for_testing_only())
                .build();
                bcs::to_bytes(&to_sender_signed_transaction(tx_data, keypair))
                    .unwrap()
                    .into()
            })
            .collect();
        let request = RawSubmitTxRequest {
            transactions,
            submit_type: submit_type.into(),
        };
        let service = service.clone();
        let submission = tokio::spawn(async move {
            service
                .handle_submit_transaction(sui_network::tonic::Request::new(request))
                .await
        });
        // A request that is queued waits for its proposal, so one that finishes without
        // reaching the pool was refused as a whole.
        let reached_pool =
            || pool.queue_depth("user") as u64 + metrics.owned_object_conflicts.get() >= progress;
        tokio::time::timeout(Duration::from_secs(30), async {
            while !reached_pool() && !submission.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("submission never reached the pool");
        if !reached_pool() {
            progress -= request_progress;
        }
        submissions.push(submission);
    }

    let (_, ack, _) = pool.take(100, usize::MAX);
    assert_eq!(pool.queue_depth("user"), 0);
    ack(BlockRef::MIN);

    let mut indices = Vec::new();
    for submission in submissions {
        let (response, _) = match submission.await.unwrap() {
            Ok(response) => response,
            Err(status) => {
                assert!(
                    status.message().contains("fastlane"),
                    "unexpected request error: {status:?}"
                );
                indices.push(Vec::new());
                continue;
            }
        };
        indices.push(
            response
                .into_inner()
                .results
                .into_iter()
                .map(|result| match SubmitTxResult::try_from(result).unwrap() {
                    SubmitTxResult::Submitted { consensus_position } => {
                        Some(u64::from(consensus_position.index))
                    }
                    SubmitTxResult::Rejected { error }
                        if matches!(error.as_inner(), SuiErrorKind::OwnedObjectConflict { .. }) =>
                    {
                        None
                    }
                    other => panic!("expected a submitted transaction, got: {other:?}"),
                })
                .collect(),
        );
    }
    pool.close();
    let count = |label| {
        service_metrics
            .priority_submission_outcomes
            .with_label_values(&[label])
            .get()
    };
    let outcomes = FastlaneOutcomes {
        admitted: count("admitted"),
        duplicate: count("duplicate"),
        over_quota: count("over_quota"),
        refused: count("refused"),
    };
    (indices, outcomes)
}

// A submission refused because the validator's held submissions are at capacity is not recorded
// as recently submitted, so a resubmission within the dedup window is handled afresh instead of
// being suppressed as a duplicate.
#[sim_test]
async fn test_hold_quota_rejection_does_not_suppress_resubmission() {
    use crate::consensus_adapter::consensus_tests::test_user_transaction;
    use crate::staggered_submission::{StaggerParams, stagger_seed, stagger_slot};
    use sui_protocol_config::ProtocolConfig;
    use sui_types::base_types::ObjectID;
    use sui_types::crypto::deterministic_random_account_key;
    use sui_types::transaction::MAX_UNPAID_ALLOWED_PROPOSERS;

    telemetry_subscribers::init_for_testing();
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut c| {
        c.set_allowed_proposers_for_testing(true);
        c
    });

    // With ten equal-stake validators, slot `MAX_UNPAID_ALLOWED_PROPOSERS` is held. Each
    // candidate gas object lands there with odds 1/10. The test needs four such objects, and
    // 256 candidates make a miss negligible (about 1e-8 per seed).
    let (sender, keypair) = deterministic_random_account_key();
    let candidates: Vec<Object> = (0..256)
        .map(|_| Object::with_id_owner_for_testing(ObjectID::random(), sender))
        .collect();
    let network_config =
        sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(10).unwrap())
            .with_objects(candidates.clone())
            .build();
    // A long dedup window keeps the test from passing when wall-clock time expires the entry
    // between attempts.
    let state = TestAuthorityBuilder::new()
        .with_network_config(&network_config, 0)
        .with_recent_submission_dedup_window_ms(600_000)
        .build()
        .await;
    let epoch_store = state.epoch_store_for_testing().clone();
    let slot_of = |object: &Object| {
        let seed = stagger_seed(&[object.id()], &[], epoch_store.epoch());
        stagger_slot(
            &seed,
            epoch_store.committee(),
            epoch_store.own_committee_index().unwrap(),
        )
    };
    let (held, mut others): (Vec<Object>, Vec<Object>) = candidates
        .into_iter()
        .partition(|object| slot_of(object) == MAX_UNPAID_ALLOWED_PROPOSERS);
    let mut held_gas = held.into_iter();
    let free_gas_index = others
        .iter()
        .position(|object| slot_of(object) < MAX_UNPAID_ALLOWED_PROPOSERS)
        .expect("no free-slot gas object");
    let free_gas = others.swap_remove(free_gas_index);
    let extra_input = others.pop().expect("no extra input object");

    // Capacity 3 gives a held quota of 2 entries (75% of 3, rounded down).
    let metrics = Arc::new(AdmissionQueueMetrics::new_for_tests());
    let pool = Arc::new(ConsensusTransactionPool::new_for_tests(
        epoch_store.clone(),
        state.get_cache_writer().clone(),
        3,
        metrics.clone(),
    ));
    let context = Arc::new(TransactionPoolContext::new_for_tests(
        metrics.clone(),
        state.get_cache_writer().clone(),
    ));
    context.set_active(epoch_store.epoch(), pool.clone());
    let service = ValidatorService::new(
        state.clone(),
        make_consensus_adapter_for_test(state.clone(), HashSet::new(), false, vec![]),
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
        Some(ClientIdSource::XForwardedFor(1)),
        UserSubmissionPath::Pool(context),
    );

    let staggered = epoch_store.staggered_submission();
    staggered.set_params_for_testing(StaggerParams {
        step: Duration::from_secs(60),
        max_delay: Duration::from_secs(60),
    });
    staggered.set_active(true);

    // Fill the held quota directly through the pool, because a held submission does not return
    // before its delay elapses.
    let mut receivers = Vec::new();
    for _ in 0..2 {
        let gas = held_gas.next().expect("not enough held-slot gas objects");
        let tx = test_user_transaction(&state, sender, &keypair, gas, vec![]).await;
        let consensus_tx =
            ConsensusTransaction::new_user_transaction_v2_message(&state.name, tx.into());
        let (receiver, _) = pool
            .try_insert(pool.epoch(), 1, vec![consensus_tx])
            .unwrap();
        receivers.push(receiver);
    }

    let mut transactions: Vec<Transaction> = Vec::new();
    for _ in 0..2 {
        let gas = held_gas.next().expect("not enough held-slot gas objects");
        let transaction = test_user_transaction(&state, sender, &keypair, gas, vec![])
            .await
            .into_tx()
            .into_inner();
        transactions.push(transaction);
    }
    let submit = |transactions: &[Transaction]| {
        let request = RawSubmitTxRequest {
            transactions: transactions
                .iter()
                .map(|transaction| bcs::to_bytes(transaction).unwrap().into())
                .collect(),
            ..Default::default()
        };
        service.handle_submit_transaction(sui_network::tonic::Request::new(request))
    };

    // A request with both transactions submits each as its own group, and both groups reach
    // the full quota. Each transaction is then resubmitted on its own within the dedup window.
    // Without the release, a resubmission would be suppressed with a per-transaction
    // `TransactionSubmitted` instead of reaching the quota again. Resubmitting the second
    // transaction covers a refused group after the first refused group of a request.
    for (attempt, request) in [&transactions[..], &transactions[1..], &transactions[..1]]
        .into_iter()
        .enumerate()
    {
        let status = submit(request)
            .await
            .expect_err("a submission at the full hold quota must fail the request");
        let error = SuiError::from(status);
        assert!(
            matches!(
                error.as_inner(),
                SuiErrorKind::StaggeredSubmissionHoldQuotaFull
            ),
            "attempt {attempt}: unexpected error: {error}"
        );
    }

    // A group refused for an owned object conflict is released too, also when an earlier
    // group of the request fails the whole request. `holder` queues the free-slot gas object
    // at the highest priority, so `conflicting` conflicts with it on every attempt.
    let holder = test_user_transaction(&state, sender, &keypair, free_gas.clone(), vec![]).await;
    let (holder_receiver, _, _) = pool
        .try_insert_with_priority(
            pool.epoch(),
            1,
            SubmissionPriority::Fastlane,
            vec![ConsensusTransaction::new_user_transaction_v2_message(
                &state.name,
                holder.into(),
            )],
        )
        .unwrap();
    receivers.push(holder_receiver);
    let conflicting = test_user_transaction(&state, sender, &keypair, free_gas, vec![extra_input])
        .await
        .into_tx()
        .into_inner();

    let status = submit(&[transactions[0].clone(), conflicting.clone()])
        .await
        .expect_err("the refused first group must fail the request");
    let error = SuiError::from(status);
    assert!(
        matches!(
            error.as_inner(),
            SuiErrorKind::StaggeredSubmissionHoldQuotaFull
        ),
        "unexpected error: {error}"
    );

    // Without the release, the resubmission would be suppressed with `TransactionSubmitted`.
    let response: SubmitTxResponse = submit(&[conflicting])
        .await
        .unwrap()
        .0
        .into_inner()
        .try_into()
        .unwrap();
    match &response.results[..] {
        [SubmitTxResult::Rejected { error }] => assert!(
            matches!(error.as_inner(), SuiErrorKind::OwnedObjectConflict { .. }),
            "unexpected rejection: {error}"
        ),
        results => panic!("unexpected results: {results:?}"),
    }

    drop(receivers);
    pool.close();
}

// A request that the pool refuses as a whole, here because it is outbid, queued nothing. Its
// digest is released, so a resubmission within the dedup window reaches the pool again instead
// of being suppressed as recently submitted.
#[sim_test]
async fn test_pool_refusal_does_not_suppress_resubmission() {
    use crate::consensus_adapter::consensus_tests::test_user_transaction;
    use sui_types::crypto::deterministic_random_account_key;

    telemetry_subscribers::init_for_testing();
    let (sender, keypair) = deterministic_random_account_key();
    let gas: Vec<Object> = (0..2)
        .map(|_| Object::with_owner_for_testing(sender))
        .collect();
    let state = TestAuthorityBuilder::new()
        .with_starting_objects(&gas)
        .with_recent_submission_dedup_window_ms(600_000)
        .build()
        .await;
    let epoch_store = state.epoch_store_for_testing().clone();
    let metrics = Arc::new(AdmissionQueueMetrics::new_for_tests());
    let pool = Arc::new(ConsensusTransactionPool::new_for_tests(
        epoch_store.clone(),
        state.get_cache_writer().clone(),
        1,
        metrics.clone(),
    ));
    let context = Arc::new(TransactionPoolContext::new_for_tests(
        metrics.clone(),
        state.get_cache_writer().clone(),
    ));
    context.set_active(epoch_store.epoch(), pool.clone());
    let service = ValidatorService::new(
        state.clone(),
        make_consensus_adapter_for_test(state.clone(), HashSet::new(), false, vec![]),
        Arc::new(ValidatorServiceMetrics::new_for_tests()),
        Some(ClientIdSource::XForwardedFor(1)),
        UserSubmissionPath::Pool(context),
    );

    let transaction = test_user_transaction(&state, sender, &keypair, gas[1].clone(), vec![])
        .await
        .into_tx()
        .into_inner();
    let submit = || {
        let service = service.clone();
        let request = RawSubmitTxRequest {
            transactions: vec![bcs::to_bytes(&transaction).unwrap().into()],
            ..Default::default()
        };
        tokio::spawn(async move {
            service
                .handle_submit_transaction(sui_network::tonic::Request::new(request))
                .await
        })
    };
    let expect_outbid = |result: Result<_, sui_network::tonic::Status>, attempt: &str| {
        let error = SuiError::from(result.expect_err("an outbid submission must fail the request"));
        assert!(
            matches!(
                error.as_inner(),
                SuiErrorKind::TransactionRejectedDueToOutbiddingDuringCongestion { .. }
            ),
            "{attempt}: unexpected error: {error}"
        );
    };

    // The first attempt is admitted to the pool's only slot, then evicted by an entry that no
    // gas price outbids.
    let first = submit();
    while pool.queue_depth("user") < 1 {
        tokio::task::yield_now().await;
    }
    let holder = test_user_transaction(&state, sender, &keypair, gas[0].clone(), vec![]).await;
    let (holder_receiver, _) = pool
        .try_insert(
            pool.epoch(),
            u64::MAX,
            vec![ConsensusTransaction::new_user_transaction_v2_message(
                &state.name,
                holder.into(),
            )],
        )
        .unwrap();
    expect_outbid(first.await.unwrap(), "evicted attempt");

    // Without the release, the second attempt would get a per-transaction
    // `TransactionSubmitted` instead of reaching the pool, which refuses it at insert.
    expect_outbid(submit().await.unwrap(), "refused attempt");

    drop(holder_receiver);
    pool.close();
}

fn decode_submit_response(results: Vec<SubmitTxResult>) -> Vec<SubmitTxResult> {
    let raw =
        ValidatorService::try_from_submit_tx_response(results.into_iter().map(Some).collect())
            .unwrap();
    // `SubmitTxResponse` accepts one result per response, so the results are decoded one at
    // a time, as a client decodes them.
    raw.results
        .into_iter()
        .map(|result| SubmitTxResult::try_from(result).unwrap())
        .collect()
}

fn test_consensus_position() -> ConsensusPosition {
    ConsensusPosition {
        epoch: 0,
        block: BlockRef::MIN,
        index: 1,
    }
}

#[test]
fn submit_response_conversion_keeps_other_results() {
    let overloaded: SuiError = SuiErrorKind::ValidatorOverloadedRetryAfter {
        retry_after_secs: 5,
    }
    .into();
    let conflict: SuiError = SuiErrorKind::OwnedObjectConflict {
        object_id: sui_types::base_types::ObjectID::ZERO,
    }
    .into();
    let results = decode_submit_response(vec![
        SubmitTxResult::Submitted {
            consensus_position: test_consensus_position(),
        },
        SubmitTxResult::Rejected {
            error: overloaded.clone(),
        },
        SubmitTxResult::Rejected {
            error: conflict.clone(),
        },
    ]);
    match &results[..] {
        [
            SubmitTxResult::Submitted { consensus_position },
            SubmitTxResult::Rejected { error: first },
            SubmitTxResult::Rejected { error: second },
        ] => {
            assert_eq!(*consensus_position, test_consensus_position());
            assert_eq!(first, &overloaded);
            assert_eq!(second, &conflict);
        }
        results => panic!("unexpected results: {results:?}"),
    }
}

// In tests `debug_fatal!` panics, so a per-transaction hold-quota rejection fails the test.
#[test]
#[should_panic(expected = "StaggeredSubmissionHoldQuotaFull in a per-transaction rejection")]
fn per_transaction_hold_quota_rejection_is_fatal_in_tests() {
    decode_submit_response(vec![SubmitTxResult::Rejected {
        error: SuiErrorKind::StaggeredSubmissionHoldQuotaFull.into(),
    }]);
}

// Simtests can intercept `debug_fatal!`, which then behaves as in a release build: the
// rejection is replaced with an error that released clients decode.
#[cfg(msim)]
#[sim_test]
async fn per_transaction_hold_quota_rejection_is_replaced() {
    let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fired_in_handler = fired.clone();
    mysten_common::register_debug_fatal_handler!(
        "StaggeredSubmissionHoldQuotaFull in a per-transaction rejection",
        move || fired_in_handler.store(true, Ordering::Relaxed)
    );
    let results = decode_submit_response(vec![
        SubmitTxResult::Submitted {
            consensus_position: test_consensus_position(),
        },
        SubmitTxResult::Rejected {
            error: SuiErrorKind::StaggeredSubmissionHoldQuotaFull.into(),
        },
    ]);
    assert!(fired.load(Ordering::Relaxed));
    match &results[..] {
        [
            SubmitTxResult::Submitted { consensus_position },
            SubmitTxResult::Rejected { error },
        ] => {
            assert_eq!(*consensus_position, test_consensus_position());
            assert_eq!(
                error.as_inner(),
                &SuiErrorKind::ValidatorOverloadedRetryAfter {
                    retry_after_secs: 1
                }
            );
        }
        results => panic!("unexpected results: {results:?}"),
    }
}
