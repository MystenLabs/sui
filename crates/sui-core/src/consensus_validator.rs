// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use consensus_core::{TransactionVerifier, ValidationError};
use consensus_types::block::{BlockRef, TransactionIndex};
use fastcrypto_threshold::dkg_v1;
use itertools::Itertools;
use mysten_common::ZipDebugEqIteratorExt;
use mysten_common::assert_reachable;
use mysten_metrics::monitored_scope;
use nonempty::NonEmpty;
use prometheus::{
    IntCounter, IntCounterVec, Registry, register_int_counter_vec_with_registry,
    register_int_counter_with_registry,
};
use sui_macros::fail_point_arg;
#[cfg(msim)]
use sui_types::base_types::AuthorityName;
use sui_types::{
    base_types::{ObjectID, ObjectRef},
    error::{SuiError, SuiErrorKind, SuiResult, UserInputError},
    messages_checkpoint::CheckpointSignatureMessageV3,
    messages_consensus::{
        ConsensusPosition, ConsensusTransaction, ConsensusTransactionKind,
        SharedTransactionDenyConfig,
    },
    transaction::{InputObjectKind, PlainTransactionWithClaims, TransactionDataAPI},
};
use tap::TapFallible;
use tracing::{debug, info, instrument, warn};

use crate::{
    authority::{AuthorityState, authority_per_epoch_store::AuthorityPerEpochStore},
    checkpoints::{CheckpointServiceNotify, ReceivedCheckpointSignature},
};

/// The BLS signature is not verified here, because the signed summary may not be built yet. So the
/// signer must be the proposer of the block. Otherwise a validator could send invalid signatures in
/// the name of another validator, and the aggregator would then ignore the valid one.
fn check_checkpoint_signature_v3(
    epoch_store: &AuthorityPerEpochStore,
    message: &CheckpointSignatureMessageV3,
    proposer: u32,
) -> SuiResult {
    if !epoch_store.protocol_config().checkpoint_signature_v3() {
        return Err(SuiErrorKind::UnexpectedMessage(
            "CheckpointSignatureV3 is not supported by current protocol version".to_string(),
        )
        .into());
    }
    if message.bls_sig.epoch != epoch_store.epoch() {
        return Err(SuiErrorKind::WrongEpoch {
            expected_epoch: epoch_store.epoch(),
            actual_epoch: message.bls_sig.epoch,
        }
        .into());
    }
    if epoch_store.committee().authority_by_index(proposer) != Some(&message.bls_sig.authority) {
        return Err(SuiErrorKind::UnexpectedMessage(format!(
            "CheckpointSignatureV3 authority {} is not the block author {proposer}",
            message.bls_sig.authority
        ))
        .into());
    }
    // TODO: accept this behind a protocol flag once validators have post-quantum protocol keys.
    if message.pq_sig.is_some() {
        return Err(SuiErrorKind::UnexpectedMessage(
            "CheckpointSignatureV3 must not have a post-quantum signature".to_string(),
        )
        .into());
    }
    Ok(())
}

/// Validates transactions from consensus and votes on whether to execute the transactions
/// based on their validity and the current state of the authority.
#[derive(Clone)]
pub struct SuiTxValidator {
    authority_state: Arc<AuthorityState>,
    epoch_store: Arc<AuthorityPerEpochStore>,
    checkpoint_service: Arc<dyn CheckpointServiceNotify + Send + Sync>,
    metrics: Arc<SuiTxValidatorMetrics>,
}

impl SuiTxValidator {
    pub fn new(
        authority_state: Arc<AuthorityState>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        checkpoint_service: Arc<dyn CheckpointServiceNotify + Send + Sync>,
        metrics: Arc<SuiTxValidatorMetrics>,
    ) -> Self {
        info!(
            "SuiTxValidator constructed for epoch {}",
            epoch_store.epoch()
        );
        Self {
            authority_state,
            epoch_store,
            checkpoint_service,
            metrics,
        }
    }

    fn validate_transactions(
        &self,
        block_ref: &BlockRef,
        txs: &[ConsensusTransactionKind],
    ) -> Result<(), SuiError> {
        let epoch_store = &self.epoch_store;
        // Consensus authority indices and Sui committee indices use the same ordering.
        let proposer = block_ref.author.value_u32();
        let mut ckpt_messages: Vec<ReceivedCheckpointSignature> = Vec::new();
        let mut ckpt_batch = Vec::new();
        for tx in txs.iter() {
            match tx {
                ConsensusTransactionKind::CertifiedTransaction(_) => {
                    return Err(SuiErrorKind::UnexpectedMessage(
                        "CertifiedTransaction cannot be used when preconsensus locking is disabled"
                            .to_string(),
                    )
                    .into());
                }
                ConsensusTransactionKind::CheckpointSignature(_) => {
                    return Err(SuiErrorKind::UnexpectedMessage(
                        "CheckpointSignature V1 is no longer supported".to_string(),
                    )
                    .into());
                }
                ConsensusTransactionKind::CheckpointSignatureV2(signature) => {
                    // Nothing produces a `PQCommittee` yet. Binaries without the type cannot
                    // decode a block that carries one, so every binary must reject such a block.
                    if signature.summary.has_pq_committee() {
                        return Err(SuiErrorKind::UnexpectedMessage(
                            "a checkpoint signature must not carry a PQCommittee".to_string(),
                        )
                        .into());
                    }
                    ckpt_messages
                        .push(ReceivedCheckpointSignature::new(signature, block_ref.round));
                    ckpt_batch.push(&signature.summary);
                }
                ConsensusTransactionKind::CheckpointSignatureV3(signature) => {
                    check_checkpoint_signature_v3(epoch_store, signature, proposer)?;
                    ckpt_messages.push(ReceivedCheckpointSignature::new_v3(
                        signature,
                        block_ref.round,
                    ));
                }
                ConsensusTransactionKind::RandomnessDkgMessage(_, bytes) => {
                    if bytes.len() > dkg_v1::DKG_MESSAGES_MAX_SIZE {
                        warn!("batch verification error: DKG Message too large");
                        return Err(SuiErrorKind::InvalidDkgMessageSize.into());
                    }
                }
                ConsensusTransactionKind::RandomnessDkgConfirmation(_, bytes) => {
                    if bytes.len() > dkg_v1::DKG_MESSAGES_MAX_SIZE {
                        warn!("batch verification error: DKG Confirmation too large");
                        return Err(SuiErrorKind::InvalidDkgMessageSize.into());
                    }
                }

                ConsensusTransactionKind::CapabilityNotification(_) => {
                    return Err(SuiErrorKind::UnexpectedMessage(
                        "CapabilityNotification V1 is no longer supported".to_string(),
                    )
                    .into());
                }

                ConsensusTransactionKind::RandomnessStateUpdate(_, _) => {
                    return Err(SuiErrorKind::UnexpectedMessage(
                        "RandomnessStateUpdate is no longer supported".to_string(),
                    )
                    .into());
                }

                ConsensusTransactionKind::EndOfPublish(_)
                | ConsensusTransactionKind::NewJWKFetched(_, _, _)
                | ConsensusTransactionKind::CapabilityNotificationV2(_) => {}

                ConsensusTransactionKind::UserTransaction(_) => {
                    return Err(SuiErrorKind::UnexpectedMessage(
                        "ConsensusTransactionKind::UserTransaction cannot be used when address aliases is enabled or preconsensus locking is disabled".to_string(),
                    )
                    .into());
                }

                ConsensusTransactionKind::UserTransactionV2(tx) => {
                    if epoch_store.protocol_config().address_aliases() {
                        let has_aliases = if epoch_store
                            .protocol_config()
                            .fix_checkpoint_signature_mapping()
                        {
                            tx.aliases().is_some()
                        } else {
                            tx.aliases_v1().is_some()
                        };
                        if !has_aliases {
                            return Err(SuiErrorKind::UnexpectedMessage(
                                "ConsensusTransactionKind::UserTransactionV2 must contain an aliases claim".to_string(),
                            )
                            .into());
                        }
                    }

                    if let Some(aliases) = tx.aliases() {
                        let num_sigs = tx.tx().tx_signatures().len();
                        for (sig_idx, _) in aliases.iter() {
                            if (*sig_idx as usize) >= num_sigs {
                                return Err(SuiErrorKind::UnexpectedMessage(format!(
                                    "UserTransactionV2 alias contains out-of-bounds signature index {sig_idx} (transaction has {num_sigs} signatures)",
                                )).into());
                            }
                        }
                    }

                    // Older binaries cannot decode secp384r1 and reject the whole block. Until the
                    // flag is on, newer binaries reject it too, so all validators agree.
                    if !epoch_store.protocol_config().secp384r1_auth()
                        && tx
                            .tx()
                            .tx_signatures()
                            .iter()
                            .any(|sig| sig.uses_secp384r1())
                    {
                        return Err(SuiErrorKind::UnexpectedMessage(
                            "UserTransactionV2 uses secp384r1, which is not enabled on this network"
                                .to_string(),
                        )
                        .into());
                    }

                    // Proposing a transaction that restricts its proposers from a validator not
                    // in that set is byzantine behavior, so it invalidates the whole block.
                    epoch_store
                        .check_allowed_proposer(tx.tx().data().transaction_data(), proposer)?;

                    // TODO(fastpath): move deterministic verifications of user transactions here.
                }

                ConsensusTransactionKind::ExecutionTimeObservation(obs) => {
                    // TODO: Use a separate limit for this that may truncate shared observations.
                    if obs.estimates.len()
                        > epoch_store
                            .protocol_config()
                            .max_programmable_tx_commands()
                            .try_into()
                            .unwrap()
                    {
                        return Err(SuiErrorKind::UnexpectedMessage(format!(
                            "ExecutionTimeObservation contains too many estimates: {}",
                            obs.estimates.len()
                        ))
                        .into());
                    }
                }

                ConsensusTransactionKind::UpdateTransactionDenyConfig(msg) => {
                    if !epoch_store
                        .protocol_config()
                        .share_transaction_deny_config_in_consensus()
                    {
                        return Err(SuiErrorKind::UnexpectedMessage(
                            "UpdateTransactionDenyConfig is not supported by current protocol \
                             version"
                                .to_string(),
                        )
                        .into());
                    }
                    if matches!(**msg, SharedTransactionDenyConfig::V2(_))
                        && !epoch_store
                            .protocol_config()
                            .share_transaction_deny_config_v2()
                    {
                        return Err(SuiErrorKind::UnexpectedMessage(
                            "SharedTransactionDenyConfig::V2 is not supported by current \
                             protocol version"
                                .to_string(),
                        )
                        .into());
                    }
                    msg.check_share_limits().map_err(|e| -> SuiError {
                        SuiErrorKind::UnexpectedMessage(format!("UpdateTransactionDenyConfig: {e}"))
                            .into()
                    })?;
                }
            }
        }

        let ckpt_count = ckpt_batch.len();

        crate::signature_verifier::batch_verify_checkpoints(epoch_store.committee(), &ckpt_batch)
            .tap_err(|e| warn!("batch verification error: {}", e))?;

        // The V2 signatures have been verified. The checkpoint service verifies the V3 signatures.
        // The service orders the signatures of a signer by block round, so a block must not deliver
        // a signature of another validator. The commit handler has the same check.
        let author = epoch_store.committee().authority_by_index(proposer);
        for ckpt in ckpt_messages {
            if author == Some(&ckpt.signature.authority) {
                self.checkpoint_service.notify_checkpoint_signature(ckpt)?;
            }
        }

        self.metrics
            .checkpoint_signatures_verified
            .inc_by(ckpt_count as u64);
        Ok(())
    }

    /// Applies deny-config updates carried in a fully-validated block. Applying at block
    /// verification takes effect sooner than waiting for commit processing, but is not
    /// guaranteed to happen for every block. The consensus commit handler applies
    /// committed updates as a backstop, deduplicated by generation.
    fn apply_deny_config_updates(
        &self,
        block_ref: &BlockRef,
        updates: Vec<SharedTransactionDenyConfig>,
    ) {
        if updates.is_empty() {
            return;
        }
        let committee = self.epoch_store.committee();
        let Some(author) = committee.authority_by_index(block_ref.author.value_u32()) else {
            warn!(
                "Dropping UpdateTransactionDenyConfig batch: block author index {} not in committee",
                block_ref.author
            );
            return;
        };
        self.authority_state
            .transaction_deny_config_manager()
            .apply_updates(*author, updates);
    }

    #[instrument(level = "debug", skip_all, fields(block_ref))]
    fn vote_transactions(
        &self,
        block_ref: &BlockRef,
        txs: Vec<ConsensusTransactionKind>,
    ) -> Vec<TransactionIndex> {
        let epoch_store = &self.epoch_store;
        let mut reject_txn_votes = Vec::new();
        for (i, tx) in txs.into_iter().enumerate() {
            let tx: PlainTransactionWithClaims = match tx {
                ConsensusTransactionKind::UserTransactionV2(tx) => *tx,
                _ => continue,
            };

            let tx_digest = *tx.tx().digest();
            if let Err(error) = self.vote_transaction(epoch_store, tx) {
                debug!(?tx_digest, "Voting to reject transaction: {error}");
                self.metrics
                    .transaction_reject_votes
                    .with_label_values(&[error.to_variant_name()])
                    .inc();
                reject_txn_votes.push(i as TransactionIndex);
                // Cache the rejection vote reason (error) for the transaction
                epoch_store.set_rejection_vote_reason(
                    ConsensusPosition {
                        epoch: epoch_store.epoch(),
                        block: *block_ref,
                        index: i as TransactionIndex,
                    },
                    &error,
                );
            } else {
                debug!(?tx_digest, "Voting to accept transaction");
            }
        }

        reject_txn_votes
    }

    #[instrument(level = "debug", skip_all, err(level = "debug"), fields(tx_digest = ?tx.tx().digest()))]
    fn vote_transaction(
        &self,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        tx: PlainTransactionWithClaims,
    ) -> SuiResult<()> {
        // Extract claims before consuming the transaction
        let aliases_v2 = tx.aliases();
        let aliases_v1 = tx.aliases_v1();
        let claimed_immutable_ids = tx.get_immutable_objects();
        let inner_tx = tx.into_tx();

        // Currently validity_check() and verify_transaction() are not required to be consistent across validators,
        // so they do not run in validate_transactions(). They can run there once we confirm it is safe.
        inner_tx.validity_check(&epoch_store.tx_validity_check_context())?;
        epoch_store.check_timestamp_expiration_for_vote(inner_tx.data().transaction_data())?;

        self.authority_state.check_system_overload(
            inner_tx.data(),
            self.authority_state.check_system_overload_at_signing(),
        )?;

        #[allow(unused_mut)]
        let mut fail_point_always_report_aliases_changed = false;
        fail_point_arg!(
            "consensus-validator-always-report-aliases-changed",
            |for_validators: Vec<AuthorityName>| {
                if for_validators.contains(&self.authority_state.name) {
                    // always report aliases changed in simtests
                    fail_point_always_report_aliases_changed = true;
                }
            }
        );

        let verified_tx = epoch_store.verify_transaction_with_current_aliases(inner_tx)?;

        // aliases must have data when address_aliases() is enabled.
        if epoch_store.protocol_config().address_aliases() {
            let aliases_match = if epoch_store
                .protocol_config()
                .fix_checkpoint_signature_mapping()
            {
                // V2 format comparison
                let Some(claimed_v2) = aliases_v2 else {
                    return Err(
                        SuiErrorKind::InvalidRequest("missing address alias claim".into()).into(),
                    );
                };
                *verified_tx.aliases() == claimed_v2
            } else {
                // V1 format comparison: derive V1 from verified_tx and compare
                let Some(claimed_v1) = aliases_v1 else {
                    return Err(
                        SuiErrorKind::InvalidRequest("missing address alias claim".into()).into(),
                    );
                };
                let computed_v1: Vec<_> = verified_tx
                    .tx()
                    .data()
                    .intent_message()
                    .value
                    .required_signers()
                    .into_iter()
                    .zip_eq(verified_tx.aliases().iter().map(|(_, seq)| *seq))
                    .collect();
                let computed_v1 =
                    NonEmpty::from_vec(computed_v1).expect("must have at least one signer");
                computed_v1 == claimed_v1
            };

            if !aliases_match || fail_point_always_report_aliases_changed {
                return Err(SuiErrorKind::AliasesChanged.into());
            }
        }

        let inner_tx = verified_tx.into_tx();
        self.authority_state
            .handle_vote_transaction(epoch_store, inner_tx.clone())?;

        if !claimed_immutable_ids.is_empty() {
            assert_reachable!("transaction has immutable input object claims");
            let owned_object_refs: HashSet<ObjectRef> = inner_tx
                .data()
                .transaction_data()
                .input_objects()?
                .iter()
                .filter_map(|obj| match obj {
                    InputObjectKind::ImmOrOwnedMoveObject(obj_ref) => Some(*obj_ref),
                    _ => None,
                })
                .collect();
            self.verify_immutable_object_claims(&claimed_immutable_ids, owned_object_refs)?;
        }

        Ok(())
    }

    /// Verify immutable object claims are complete and accurate.
    /// This ensures claimed_ids exactly matches the set of immutable objects in owned_object_refs.
    /// This is stricter than general voting because the claim directly controls locking behavior.
    fn verify_immutable_object_claims(
        &self,
        claimed_ids: &[ObjectID],
        owned_object_refs: HashSet<ObjectRef>,
    ) -> SuiResult<()> {
        // Build map from object_id to input ref for version/digest verification
        let input_refs_by_id: HashMap<ObjectID, ObjectRef> = owned_object_refs
            .iter()
            .map(|obj_ref| (obj_ref.0, *obj_ref))
            .collect();

        // First check: all claimed object IDs must be among the input object IDs
        for claimed_id in claimed_ids {
            if !input_refs_by_id.contains_key(claimed_id) {
                return Err(SuiErrorKind::ImmutableObjectClaimNotFoundInInput {
                    object_id: *claimed_id,
                }
                .into());
            }
        }

        // Fetch all input objects and collect the actual immutable ones,
        // verifying existence and version/digest match
        let input_ids: Vec<ObjectID> = input_refs_by_id.keys().copied().collect();
        let objects = self
            .authority_state
            .get_object_cache_reader()
            .get_objects(&input_ids);

        let claimed_immutable_ids = claimed_ids.iter().cloned().collect::<BTreeSet<_>>();
        let mut found_immutable_ids = BTreeSet::new();

        for (obj_opt, object_id) in objects.into_iter().zip_debug_eq(input_ids.iter()) {
            let input_ref = input_refs_by_id.get(object_id).unwrap();
            match obj_opt {
                Some(o) => {
                    // The object read here might drift from the one read earlier in validate_owned_object_versions(),
                    // so re-check if input reference still matches actual object.
                    let actual_ref = o.compute_object_reference();
                    if actual_ref != *input_ref {
                        return Err(SuiErrorKind::UserInputError {
                            error: UserInputError::ObjectVersionUnavailableForConsumption {
                                provided_obj_ref: *input_ref,
                                current_version: actual_ref.1,
                            },
                        }
                        .into());
                    }
                    if o.is_immutable() {
                        found_immutable_ids.insert(*object_id);
                    }
                }
                None => {
                    // Object not found - we can't verify the claim, so we must reject.
                    // This branch should not happen because owned input objects are already validated to exist.
                    return Err(SuiErrorKind::UserInputError {
                        error: UserInputError::ObjectNotFound {
                            object_id: *object_id,
                            version: Some(input_ref.1),
                        },
                    }
                    .into());
                }
            }
        }

        // Compare claimed_ids with actual immutable objects - must match exactly
        if let Some(claimed_id) = claimed_immutable_ids
            .difference(&found_immutable_ids)
            .next()
        {
            let input_ref = input_refs_by_id.get(claimed_id).unwrap();
            return Err(SuiErrorKind::InvalidImmutableObjectClaim {
                claimed_object_id: *claimed_id,
                found_object_ref: *input_ref,
            }
            .into());
        }
        if let Some(found_id) = found_immutable_ids
            .difference(&claimed_immutable_ids)
            .next()
        {
            return Err(SuiErrorKind::ImmutableObjectNotClaimed {
                object_id: *found_id,
            }
            .into());
        }

        Ok(())
    }
}

fn tx_kind_from_bytes(tx: &[u8]) -> Result<ConsensusTransactionKind, ValidationError> {
    bcs::from_bytes::<ConsensusTransaction>(tx)
        .map_err(|e| {
            ValidationError::InvalidTransaction(format!(
                "Failed to parse transaction bytes: {:?}",
                e
            ))
        })
        .map(|tx| tx.kind)
}

impl TransactionVerifier for SuiTxValidator {
    fn verify_batch(&self, block_ref: &BlockRef, batch: &[&[u8]]) -> Result<(), ValidationError> {
        let _scope = monitored_scope("ValidateBatch");

        let txs: Vec<_> = batch
            .iter()
            .map(|tx| tx_kind_from_bytes(tx))
            .collect::<Result<Vec<_>, _>>()?;

        self.validate_transactions(block_ref, &txs)
            .map_err(|e| ValidationError::InvalidTransaction(e.to_string()))
    }

    fn verify_and_vote_batch(
        &self,
        block_ref: &BlockRef,
        batch: &[&[u8]],
    ) -> Result<Vec<TransactionIndex>, ValidationError> {
        let _scope = monitored_scope("VerifyAndVoteBatch");

        let txs: Vec<_> = batch
            .iter()
            .map(|tx| tx_kind_from_bytes(tx))
            .collect::<Result<Vec<_>, _>>()?;

        self.validate_transactions(block_ref, &txs)
            .map_err(|e| ValidationError::InvalidTransaction(e.to_string()))?;

        let deny_config_updates: Vec<_> = txs
            .iter()
            .filter_map(|tx| match tx {
                ConsensusTransactionKind::UpdateTransactionDenyConfig(msg) => Some((**msg).clone()),
                _ => None,
            })
            .collect();
        self.apply_deny_config_updates(block_ref, deny_config_updates);

        Ok(self.vote_transactions(block_ref, txs))
    }
}

pub struct SuiTxValidatorMetrics {
    checkpoint_signatures_verified: IntCounter,
    transaction_reject_votes: IntCounterVec,
}

impl SuiTxValidatorMetrics {
    pub fn new(registry: &Registry) -> Arc<Self> {
        Arc::new(Self {
            checkpoint_signatures_verified: register_int_counter_with_registry!(
                "tx_validator_checkpoint_signatures_verified",
                "Number of checkpoint verified in consensus batch verifier",
                registry
            )
            .unwrap(),
            transaction_reject_votes: register_int_counter_vec_with_registry!(
                "tx_validator_transaction_reject_votes",
                "Number of reject transaction votes per reason",
                &["reason"],
                registry
            )
            .unwrap(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::num::NonZeroUsize;
    use std::sync::Arc;

    use consensus_config::AuthorityIndex;
    use consensus_core::TransactionVerifier as _;
    use consensus_types::block::{BlockDigest, BlockRef, Round};
    use fastcrypto::traits::KeyPair;
    use sui_config::transaction_deny_config::TransactionDenyConfigBuilder;
    use sui_macros::sim_test;
    use sui_protocol_config::ProtocolConfig;
    use sui_protocol_config::ProtocolVersion;
    use sui_types::crypto::deterministic_random_account_key;
    use sui_types::error::{SuiErrorKind, UserInputError};
    use sui_types::executable_transaction::VerifiedExecutableTransaction;
    use sui_types::messages_checkpoint::{
        CheckpointCommitment, CheckpointContents, CheckpointSignatureMessage,
        CheckpointSignatureMessageV3, CheckpointSummary, EndOfEpochData, PQCommittee,
        SignedCheckpointSummary,
    };
    use sui_types::messages_consensus::ConsensusPosition;
    use sui_types::pq_sign_info::{MerkleProof, PqSignInfo};
    use sui_types::{
        base_types::{ExecutionDigests, ObjectID, ObjectRef},
        crypto::Ed25519SuiSignature,
        effects::TransactionEffectsAPI as _,
        messages_consensus::{
            ConsensusTransaction, SharedTransactionDenyConfig, SharedTransactionDenyConfigV1,
            SharedTransactionDenyConfigV2,
        },
        object::Object,
        signature::GenericSignature,
        transaction::{
            AllowedProposers, PlainTransactionWithClaims, Transaction, TransactionDataAPI as _,
            TransactionExpiration,
        },
    };

    use crate::authority::ExecutionEnv;
    use crate::{
        authority::test_authority_builder::TestAuthorityBuilder,
        checkpoints::CheckpointServiceNoop,
        consensus_adapter::consensus_tests::{
            test_gas_objects, test_user_transaction, test_user_transaction_with_expiration,
            test_user_transactions,
        },
        consensus_test_utils::RecordingCheckpointService,
        consensus_validator::{SuiTxValidator, SuiTxValidatorMetrics},
    };

    #[sim_test]
    async fn accept_valid_transaction() {
        // Initialize an authority with a (owned) gas object and a shared object.
        let mut objects = test_gas_objects();
        let shared_object = Object::shared_for_testing();
        objects.push(shared_object.clone());

        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .with_objects(objects.clone())
                .build();

        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;
        let name1 = state.name;
        let transactions = test_user_transactions(&state, shared_object).await;

        let first_transaction = transactions[0].clone();
        let first_transaction_bytes: Vec<u8> =
            bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
                &name1,
                first_transaction.into(),
            ))
            .unwrap();

        let metrics = SuiTxValidatorMetrics::new(&Default::default());
        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            metrics,
        );
        let res = validator.verify_batch(&BlockRef::MIN, &[&first_transaction_bytes]);
        assert!(res.is_ok(), "{res:?}");

        let transaction_bytes: Vec<_> = transactions
            .clone()
            .into_iter()
            .map(|tx| {
                bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
                    &name1,
                    tx.into(),
                ))
                .unwrap()
            })
            .collect();

        let batch: Vec<_> = transaction_bytes.iter().map(|t| t.as_slice()).collect();
        let res_batch = validator.verify_batch(&BlockRef::MIN, &batch);
        assert!(res_batch.is_ok(), "{res_batch:?}");

        let bogus_transaction_bytes: Vec<_> = transactions
            .into_iter()
            .map(|tx| {
                // Create a transaction with an invalid signature
                let aliases = tx.aliases().clone();
                let mut signed_tx: Transaction = tx.into_tx().into();
                signed_tx.tx_signatures_mut_for_testing()[0] =
                    GenericSignature::Signature(sui_types::crypto::Signature::Ed25519SuiSignature(
                        Ed25519SuiSignature::default(),
                    ));
                let tx_with_claims = PlainTransactionWithClaims::from_aliases(signed_tx, aliases);
                bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
                    &name1,
                    tx_with_claims,
                ))
                .unwrap()
            })
            .collect();

        let batch: Vec<_> = bogus_transaction_bytes
            .iter()
            .map(|t| t.as_slice())
            .collect();
        // verify_batch doesn't verify user transaction signatures (that happens in vote_transaction).
        // Use verify_and_vote_batch to test that bogus transactions are rejected during voting.
        let res_batch = validator.verify_and_vote_batch(&BlockRef::MIN, &batch);
        assert!(res_batch.is_ok());
        // All transactions should be in the rejection list since they have invalid signatures
        let rejections = res_batch.unwrap();
        assert_eq!(
            rejections.len(),
            batch.len(),
            "All bogus transactions should be rejected"
        );
    }

    #[sim_test]
    async fn test_verify_and_vote_batch() {
        // 1 account keypair
        let (sender, keypair) = deterministic_random_account_key();

        // 8 gas objects.
        let gas_objects: Vec<Object> = (0..8)
            .map(|_| Object::with_id_owner_for_testing(ObjectID::random(), sender))
            .collect();

        // 2 owned objects.
        let owned_objects: Vec<Object> = (0..2)
            .map(|_| Object::with_id_owner_for_testing(ObjectID::random(), sender))
            .collect();
        let denied_object = owned_objects[1].clone();

        let mut objects = gas_objects.clone();
        objects.extend(owned_objects.clone());

        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(1).unwrap())
                .with_objects(objects.clone())
                .build();

        // Add the 2nd object in the deny list. Once we try to process/vote on the transaction that depends on this object, it will be rejected.
        let transaction_deny_config = TransactionDenyConfigBuilder::new()
            .add_denied_object(denied_object.id())
            .build();
        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .with_transaction_deny_config(transaction_deny_config)
            .build()
            .await;

        // Create two user transactions

        // A valid transaction
        let valid_transaction = test_user_transaction(
            &state,
            sender,
            &keypair,
            gas_objects[0].clone(),
            vec![owned_objects[0].clone()],
        )
        .await;

        // An invalid transaction where the input object is denied
        let invalid_transaction = test_user_transaction(
            &state,
            sender,
            &keypair,
            gas_objects[1].clone(),
            vec![denied_object.clone()],
        )
        .await;

        // Now create the vector with the transactions and serialize them.
        let transactions = vec![valid_transaction, invalid_transaction];
        let serialized_transactions: Vec<_> = transactions
            .into_iter()
            .map(|t| {
                bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
                    &state.name,
                    t.into(),
                ))
                .unwrap()
            })
            .collect();
        let batch: Vec<_> = serialized_transactions
            .iter()
            .map(|t| t.as_slice())
            .collect();

        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );

        // WHEN
        let rejected_transactions = validator
            .verify_and_vote_batch(&BlockRef::MAX, &batch)
            .unwrap();

        // THEN
        // The 2nd transaction should be rejected
        assert_eq!(rejected_transactions, vec![1]);

        // AND
        // The reject reason should get cached
        let epoch_store = state.load_epoch_store_one_call_per_task();
        let reason = epoch_store
            .get_rejection_vote_reason(ConsensusPosition {
                epoch: state.load_epoch_store_one_call_per_task().epoch(),
                block: BlockRef::MAX,
                index: 1,
            })
            .expect("Rejection vote reason should be set");

        assert_eq!(
            reason,
            SuiErrorKind::UserInputError {
                error: UserInputError::TransactionDenied {
                    error: format!(
                        "Access to input object {:?} is temporarily disabled",
                        denied_object.id()
                    )
                }
            }
        );
    }

    #[sim_test]
    async fn accept_checkpoint_signature_v2() {
        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(2).unwrap())
                .build();

        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;

        let epoch_store = state.load_epoch_store_one_call_per_task();

        // Create a minimal checkpoint summary and sign it with the validator's protocol key
        let checkpoint_summary = CheckpointSummary::new(
            &ProtocolConfig::get_for_max_version_UNSAFE(),
            epoch_store.epoch(),
            0,
            0,
            &CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::random()]),
            None,
            Default::default(),
            None,
            0,
            Vec::new(),
            Vec::new(),
        );

        let keypair = network_config.validator_configs()[0].protocol_key_pair();
        let authority = keypair.public().into();
        let signed = SignedCheckpointSummary::new(
            epoch_store.epoch(),
            checkpoint_summary.clone(),
            keypair,
            authority,
        );
        let message = CheckpointSignatureMessage { summary: signed };

        let tx = ConsensusTransaction::new_checkpoint_signature_message_v2(message);
        let bytes = bcs::to_bytes(&tx).unwrap();

        let checkpoint_service = Arc::new(RecordingCheckpointService::default());
        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            checkpoint_service.clone(),
            SuiTxValidatorMetrics::new(&Default::default()),
        );

        // A block with the signature of another validator is valid, but the signature is not delivered.
        let signer = epoch_store.committee().authority_index(&authority).unwrap();
        for (author, round) in [(1 - signer, 8), (signer, 7)] {
            let author = AuthorityIndex::new_for_test(author);
            let block = BlockRef::new(round, author, BlockDigest::MIN);
            let res = validator.verify_batch(&block, &[&bytes]);
            assert!(res.is_ok(), "{res:?}");
        }
        assert_eq!(checkpoint_service.rounds(), [7]);

        // A summary that carries a `PQCommittee` in either list of commitments is rejected. One in
        // `checkpoint_commitments` already fails to decode.
        let pq_committee = CheckpointCommitment::PQCommittee(PQCommittee {
            public_keys: vec![],
            subcommittee_size: 0,
            subcommittee_threshold: 0,
        });
        let mut in_checkpoint = checkpoint_summary.clone();
        in_checkpoint.checkpoint_commitments = vec![pq_committee.clone()];
        let mut in_epoch = checkpoint_summary;
        in_epoch.end_of_epoch_data = Some(EndOfEpochData {
            next_epoch_committee: vec![],
            next_epoch_protocol_version: ProtocolVersion::MAX,
            epoch_commitments: vec![pq_committee],
        });
        for (summary, message) in [
            (in_checkpoint, "more than 0 post-quantum committees"),
            (in_epoch, "must not carry a PQCommittee"),
        ] {
            let signed =
                SignedCheckpointSummary::new(epoch_store.epoch(), summary, keypair, authority);
            let tx = ConsensusTransaction::new_checkpoint_signature_message_v2(
                CheckpointSignatureMessage { summary: signed },
            );
            let bytes = bcs::to_bytes(&tx).unwrap();
            let error = validator
                .verify_batch(&BlockRef::MIN, &[&bytes])
                .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[sim_test]
    async fn checkpoint_signature_v3_validation() {
        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(2).unwrap())
                .build();
        let summary = CheckpointSummary::new(
            &ProtocolConfig::get_for_max_version_UNSAFE(),
            0,
            0,
            0,
            &CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::random()]),
            None,
            Default::default(),
            None,
            0,
            Vec::new(),
            Vec::new(),
        );
        let keypair = network_config.validator_configs()[0].protocol_key_pair();
        let valid =
            CheckpointSignatureMessageV3::new(0, &summary, keypair, keypair.public().into());

        let mut wrong_epoch = valid.clone();
        wrong_epoch.bls_sig.epoch = 1;
        let other_keypair = network_config.validator_configs()[1].protocol_key_pair();
        let wrong_author = CheckpointSignatureMessageV3::new(
            0,
            &summary,
            other_keypair,
            other_keypair.public().into(),
        );
        let mut with_pq_sig = valid.clone();
        with_pq_sig.pq_sig = Some(PqSignInfo {
            epoch: 0,
            authority_index: 0,
            scheme: 0,
            merkle_proof: MerkleProof {
                leaf_index: 0,
                path: vec![],
            },
            signature: vec![],
        });

        for enabled in [true, false] {
            let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
            config.set_checkpoint_signature_v3_for_testing(enabled);
            let state = TestAuthorityBuilder::new()
                .with_network_config(&network_config, 0)
                .with_protocol_config(config)
                .build()
                .await;
            let checkpoint_service = Arc::new(RecordingCheckpointService::default());
            let validator = SuiTxValidator::new(
                state.clone(),
                state.epoch_store_for_testing().clone(),
                checkpoint_service.clone(),
                SuiTxValidatorMetrics::new(&Default::default()),
            );
            let author = state
                .epoch_store_for_testing()
                .committee()
                .authority_index(&state.name)
                .unwrap();
            let block = BlockRef::new(1, AuthorityIndex::new_for_test(author), BlockDigest::MIN);
            let verify = |message: &CheckpointSignatureMessageV3| {
                let tx = ConsensusTransaction::new_checkpoint_signature_message_v3(message.clone());
                validator.verify_batch(&block, &[&bcs::to_bytes(&tx).unwrap()])
            };
            assert_eq!(verify(&valid).is_ok(), enabled);
            for invalid in [&wrong_epoch, &wrong_author, &with_pq_sig] {
                assert!(verify(invalid).is_err());
            }
            let delivered: &[Round] = if enabled { &[1] } else { &[] };
            assert_eq!(checkpoint_service.rounds(), delivered);
            for signature in checkpoint_service.0.lock().iter() {
                assert!(!signature.verified);
                assert_eq!(signature.sequence_number, summary.sequence_number);
                assert_eq!(signature.digest, valid.digest);
            }
        }
    }

    #[sim_test]
    async fn test_verify_immutable_object_claims() {
        let (sender, _keypair) = deterministic_random_account_key();

        // Create owned objects
        let owned_object1 = Object::with_id_owner_for_testing(ObjectID::random(), sender);
        let owned_object2 = Object::with_id_owner_for_testing(ObjectID::random(), sender);

        // Create immutable objects
        let immutable_object1 = Object::immutable_with_id_for_testing(ObjectID::random());
        let immutable_object2 = Object::immutable_with_id_for_testing(ObjectID::random());

        // Save IDs before moving objects
        let owned_id1 = owned_object1.id();
        let owned_id2 = owned_object2.id();
        let immutable_id1 = immutable_object1.id();
        let immutable_id2 = immutable_object2.id();

        let all_objects = vec![
            owned_object1,
            owned_object2,
            immutable_object1,
            immutable_object2,
        ];

        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(1).unwrap())
                .with_objects(all_objects)
                .build();

        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;

        // Retrieve actual object references from the state (as they are after genesis)
        let cache_reader = state.get_object_cache_reader();
        let owned_ref1 = cache_reader
            .get_object(&owned_id1)
            .expect("owned_id1 not found")
            .compute_object_reference();
        let owned_ref2 = cache_reader
            .get_object(&owned_id2)
            .expect("owned_id2 not found")
            .compute_object_reference();
        let immutable_ref1 = cache_reader
            .get_object(&immutable_id1)
            .expect("immutable_id1 not found")
            .compute_object_reference();
        let immutable_ref2 = cache_reader
            .get_object(&immutable_id2)
            .expect("immutable_id2 not found")
            .compute_object_reference();

        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );

        // Test 1: Empty claims with no immutable objects in inputs - should pass
        {
            let owned_refs: HashSet<ObjectRef> = [owned_ref1, owned_ref2].into_iter().collect();

            let result = validator.verify_immutable_object_claims(&[], owned_refs);
            assert!(
                result.is_ok(),
                "Empty claims with only owned objects should pass, got error: {:?}",
                result.err()
            );
        }

        // Test 2: Correct claims - immutable objects properly claimed - should pass
        {
            let refs: HashSet<ObjectRef> = [owned_ref1, immutable_ref1].into_iter().collect();

            let claimed_ids = vec![immutable_id1];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(result.is_ok(), "Correct immutable object claim should pass");
        }

        // Test 3: Multiple correct claims - should pass
        {
            let refs: HashSet<ObjectRef> = [owned_ref1, immutable_ref1, immutable_ref2]
                .into_iter()
                .collect();

            let claimed_ids = vec![immutable_id1, immutable_id2];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(
                result.is_ok(),
                "Multiple correct immutable claims should pass"
            );
        }

        // Test 4: Missing claim - immutable object not claimed - should fail
        {
            let refs: HashSet<ObjectRef> = [owned_ref1, immutable_ref1].into_iter().collect();

            let claimed_ids: Vec<ObjectID> = vec![];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(result.is_err(), "Missing immutable claim should fail");

            let err = result.unwrap_err();
            assert!(
                matches!(
                    err.as_inner(),
                    SuiErrorKind::ImmutableObjectNotClaimed { object_id }
                    if *object_id == immutable_id1
                ),
                "Expected ImmutableObjectNotClaimed error, got: {:?}",
                err.as_inner()
            );
        }

        // Test 5: False claim - owned object claimed as immutable - should fail
        {
            let refs: HashSet<ObjectRef> = [owned_ref1, owned_ref2].into_iter().collect();

            let claimed_ids = vec![owned_id1];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(
                result.is_err(),
                "False immutable claim on owned object should fail"
            );

            let err = result.unwrap_err();
            assert!(
                matches!(
                    err.as_inner(),
                    SuiErrorKind::InvalidImmutableObjectClaim { claimed_object_id, .. }
                    if *claimed_object_id == owned_id1
                ),
                "Expected InvalidImmutableObjectClaim error, got: {:?}",
                err.as_inner()
            );
        }

        // Test 6: Claim not in inputs - should fail
        {
            let refs: HashSet<ObjectRef> = [owned_ref1, owned_ref2].into_iter().collect();

            let claimed_ids = vec![immutable_id1];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(result.is_err(), "Claim not in inputs should fail");

            let err = result.unwrap_err();
            assert!(
                matches!(
                    err.as_inner(),
                    SuiErrorKind::ImmutableObjectClaimNotFoundInInput { object_id }
                    if *object_id == immutable_id1
                ),
                "Expected ImmutableObjectClaimNotFoundInInput error, got: {:?}",
                err.as_inner()
            );
        }

        // Test 7: Object not found (non-existent object) - should fail
        {
            let non_existent_id = ObjectID::random();
            let fake_ref = (
                non_existent_id,
                sui_types::base_types::SequenceNumber::new(),
                sui_types::digests::ObjectDigest::random(),
            );
            let refs: HashSet<ObjectRef> = [owned_ref1, fake_ref].into_iter().collect();

            let claimed_ids: Vec<ObjectID> = vec![];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(result.is_err(), "Non-existent object should fail");

            let err = result.unwrap_err();
            assert!(
                matches!(
                    err.as_inner(),
                    SuiErrorKind::UserInputError { error: UserInputError::ObjectNotFound { object_id, .. } }
                    if *object_id == non_existent_id
                ),
                "Expected ObjectNotFound error, got: {:?}",
                err.as_inner()
            );
        }

        // Test 8: Version/digest mismatch for immutable object - should fail
        {
            // Use a wrong version for the immutable object
            let wrong_version_ref = (
                immutable_ref1.0,
                sui_types::base_types::SequenceNumber::from_u64(999),
                immutable_ref1.2,
            );

            let refs: HashSet<ObjectRef> = [owned_ref1, wrong_version_ref].into_iter().collect();

            let claimed_ids = vec![immutable_id1];
            let result = validator.verify_immutable_object_claims(&claimed_ids, refs);
            assert!(result.is_err(), "Version mismatch should fail");

            let err = result.unwrap_err();
            assert!(
                matches!(
                    err.as_inner(),
                    SuiErrorKind::UserInputError { error: UserInputError::ObjectVersionUnavailableForConsumption { provided_obj_ref, current_version: _ } }
                    if provided_obj_ref.0 == immutable_id1
                ),
                "Expected ObjectVersionUnavailableForConsumption error, got: {:?}",
                err.as_inner()
            );
        }
    }

    #[sim_test]
    async fn accept_already_executed_transaction() {
        let (sender, keypair) = deterministic_random_account_key();

        let gas_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
        let owned_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);

        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(1).unwrap())
                .with_objects(vec![gas_object.clone(), owned_object.clone()])
                .build();

        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;

        let epoch_store = state.load_epoch_store_one_call_per_task();

        // Create a transaction and execute it.
        let transaction = test_user_transaction(
            &state,
            sender,
            &keypair,
            gas_object.clone(),
            vec![owned_object.clone()],
        )
        .await;
        let tx_digest = *transaction.tx().digest();
        let cert =
            VerifiedExecutableTransaction::new_from_consensus(transaction.clone().into_tx(), 0);
        let (executed_effects, _) = state
            .try_execute_immediately(&cert, ExecutionEnv::new(), &state.epoch_store_for_testing())
            .unwrap();

        // Verify the transaction is executed.
        let read_effects = state
            .get_transaction_cache_reader()
            .get_executed_effects(&tx_digest)
            .expect("Transaction should be executed");
        assert_eq!(read_effects, executed_effects);
        assert_eq!(read_effects.executed_epoch(), epoch_store.epoch());

        // Now try to vote on the already executed transaction using UserTransactionV2
        let serialized_tx = bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
            &state.name,
            transaction.into(),
        ))
        .unwrap();
        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );
        let rejected_transactions = validator
            .verify_and_vote_batch(&BlockRef::MAX, &[&serialized_tx])
            .expect("Verify and vote should succeed");

        // The executed transaction should NOT be rejected.
        assert!(rejected_transactions.is_empty());
    }

    #[sim_test]
    async fn test_reject_invalid_alias_signature_index() {
        let (sender, keypair) = deterministic_random_account_key();

        let gas_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
        let owned_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);

        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(1).unwrap())
                .with_objects(vec![gas_object.clone(), owned_object.clone()])
                .build();

        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;

        let transaction = test_user_transaction(
            &state,
            sender,
            &keypair,
            gas_object.clone(),
            vec![owned_object.clone()],
        )
        .await;

        // Extract the inner transaction and construct a PlainTransactionWithClaims
        // with a bogus alias where sig_idx = 255 (far exceeding the 1 signature).
        let inner_tx: Transaction = transaction.into_tx().into();
        let bogus_aliases = nonempty::nonempty![(255u8, None)];
        let tx_with_bogus_alias = PlainTransactionWithClaims::from_aliases(inner_tx, bogus_aliases);

        let serialized_tx = bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
            &state.name,
            tx_with_bogus_alias,
        ))
        .unwrap();

        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );

        let res = validator.verify_batch(&BlockRef::MIN, &[&serialized_tx]);
        assert!(
            res.is_err(),
            "Should reject transaction with out-of-bounds alias signature index"
        );
    }

    /// Proposing a transaction that restricts its proposers is byzantine behavior for any
    /// validator outside that set, and invalidates the whole block.
    #[sim_test]
    async fn test_reject_disallowed_proposer() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut c| {
            c.set_allowed_proposers_for_testing(true);
            c
        });

        let (sender, keypair) = deterministic_random_account_key();
        let gas_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
        let owned_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);

        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(4).unwrap())
                .with_objects(vec![gas_object.clone(), owned_object.clone()])
                .build();

        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;

        let transaction =
            test_user_transaction(&state, sender, &keypair, gas_object, vec![owned_object]).await;

        // Only committee index 2 may propose the transaction. Mutating the expiration changes
        // the digest, but validate_transactions does not check signatures.
        let aliases = transaction.aliases().clone();
        let mut inner_tx: Transaction = transaction.into_tx().into();
        *inner_tx
            .data_mut_for_testing()
            .inner_mut()
            .intent_message
            .value
            .expiration_mut_for_testing() = TransactionExpiration::Validity {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: state.get_chain_identifier(),
            nonce: 0,
            allowed_proposers: Some(AllowedProposers {
                epoch: state.epoch_store_for_testing().epoch(),
                proposers: nonempty::nonempty![2],
            }),
        };

        let serialized_tx = bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
            &state.name,
            PlainTransactionWithClaims::from_aliases(inner_tx, aliases),
        ))
        .unwrap();

        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );

        let block_from = |author: u32| {
            BlockRef::new(
                1,
                AuthorityIndex::new_for_test(author),
                BlockDigest::default(),
            )
        };
        for disallowed in [0, 1, 3] {
            assert!(
                validator
                    .verify_batch(&block_from(disallowed), &[&serialized_tx])
                    .is_err(),
                "block from authority {disallowed} should be rejected"
            );
        }
        let res = validator.verify_batch(&block_from(2), &[&serialized_tx]);
        assert!(res.is_ok(), "{res:?}");
    }

    /// Until `secp384r1_auth` is on, a block with any secp384r1 signature is invalid, except inside
    /// the zkLogin signature of a multisig.
    #[sim_test]
    async fn test_reject_secp384r1_block_until_enabled() {
        use shared_crypto::intent::{Intent, IntentMessage};
        use sui_types::crypto::{Signature, SuiKeyPair, get_key_pair};
        use sui_types::multisig::{MultiSig, MultiSigPublicKey};
        use sui_types::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
        use sui_types::zk_login_authenticator::ZkLoginAuthenticator;
        use sui_types::zk_login_util::get_zklogin_inputs;

        for enabled in [false, true] {
            let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut c| {
                c.set_secp384r1_auth_for_testing(enabled);
                c
            });

            let (sender, keypair) = deterministic_random_account_key();
            let gas_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
            let owned_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
            let network_config =
                sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                    .committee_size(NonZeroUsize::new(1).unwrap())
                    .with_objects(vec![gas_object.clone(), owned_object.clone()])
                    .build();
            let state = TestAuthorityBuilder::new()
                .with_network_config(&network_config, 0)
                .build()
                .await;
            let transaction =
                test_user_transaction(&state, sender, &keypair, gas_object, vec![owned_object])
                    .await;
            let aliases = transaction.aliases().clone();
            let inner_tx: Transaction = transaction.into_tx().into();

            // validate_transactions does not verify signatures, so they only need to decode.
            let intent_msg = IntentMessage::new(
                Intent::sui_transaction(),
                inner_tx.data().transaction_data().clone(),
            );
            let ed25519 = SuiKeyPair::Ed25519(get_key_pair().1);
            let secp384r1 = SuiKeyPair::Secp384r1(get_key_pair().1);
            let ed25519_sig: GenericSignature = Signature::new_secure(&intent_msg, &ed25519).into();
            let secp384r1_sig = Signature::new_secure(&intent_msg, &secp384r1);
            let members = vec![ed25519.public(), secp384r1.public()];
            // The multisigs carry only the Ed25519 signature, so the secp384r1 member alone
            // triggers the check.
            let signatures = [
                secp384r1_sig.clone().into(),
                GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
                    get_zklogin_inputs(),
                    10,
                    secp384r1_sig,
                )),
                GenericSignature::MultiSig(
                    MultiSig::combine(
                        vec![ed25519_sig.clone()],
                        MultiSigPublicKey::new(members.clone(), vec![1, 1], 1).unwrap(),
                    )
                    .unwrap(),
                ),
                GenericSignature::MultiSigLegacy(
                    MultiSigLegacy::combine(
                        vec![ed25519_sig],
                        MultiSigPublicKeyLegacy::new(members, vec![1, 1], 1).unwrap(),
                    )
                    .unwrap(),
                ),
            ];

            let validator = SuiTxValidator::new(
                state.clone(),
                state.epoch_store_for_testing().clone(),
                Arc::new(CheckpointServiceNoop {}),
                SuiTxValidatorMetrics::new(&Default::default()),
            );
            for signature in signatures {
                let mut tx = inner_tx.clone();
                *tx.data_mut_for_testing().tx_signatures_mut_for_testing() = vec![signature];
                let serialized_tx =
                    bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
                        &state.name,
                        PlainTransactionWithClaims::from_aliases(tx, aliases.clone()),
                    ))
                    .unwrap();
                let res = validator.verify_batch(&BlockRef::MIN, &[&serialized_tx]);
                assert_eq!(res.is_ok(), enabled, "enabled = {enabled}: {res:?}");
            }
        }
    }

    /// Validators vote against a transaction before its `min_timestamp`, so that it is not
    /// sequenced and can be submitted again. A transaction after its `max_timestamp` gets an
    /// accept vote, because execution aborts it.
    #[sim_test]
    async fn test_vote_on_timestamp_window() {
        // The flag is devnet-only, and simtest-mainnet runs with the mainnet chain.
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
            config.set_enable_timestamp_transaction_expiration_for_testing(true);
            config
        });
        let (sender, keypair) = deterministic_random_account_key();
        let gas_objects: Vec<Object> = (0..3)
            .map(|_| Object::with_id_owner_for_testing(ObjectID::random(), sender))
            .collect();
        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(1).unwrap())
                .with_objects(gas_objects.clone())
                .build();
        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;
        let epoch_store = state.epoch_store_for_testing();
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let expiration = |min_timestamp, max_timestamp| TransactionExpiration::ValidDuring {
            min_epoch: Some(epoch_store.epoch()),
            max_epoch: Some(epoch_store.epoch()),
            min_timestamp,
            max_timestamp,
            chain: state.get_chain_identifier(),
            nonce: 0,
        };

        let expired = test_user_transaction_with_expiration(
            &state,
            sender,
            &keypair,
            gas_objects[0].clone(),
            vec![],
            expiration(None, Some(now_secs - 60)),
        )
        .await;
        let early = test_user_transaction_with_expiration(
            &state,
            sender,
            &keypair,
            gas_objects[1].clone(),
            vec![],
            expiration(Some(now_secs + 3_600), None),
        )
        .await;
        let open = test_user_transaction_with_expiration(
            &state,
            sender,
            &keypair,
            gas_objects[2].clone(),
            vec![],
            expiration(Some(now_secs - 60), Some(now_secs + 3_600)),
        )
        .await;
        let serialized: Vec<_> = [expired, early, open]
            .into_iter()
            .map(|t| {
                bcs::to_bytes(&ConsensusTransaction::new_user_transaction_v2_message(
                    &state.name,
                    t.into(),
                ))
                .unwrap()
            })
            .collect();
        let batch: Vec<_> = serialized.iter().map(|t| t.as_slice()).collect();

        let validator = SuiTxValidator::new(
            state.clone(),
            epoch_store.clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );
        let rejected = validator
            .verify_and_vote_batch(&BlockRef::MAX, &batch)
            .unwrap();
        assert_eq!(rejected, vec![1]);
        assert!(matches!(
            epoch_store
                .get_rejection_vote_reason(ConsensusPosition {
                    epoch: epoch_store.epoch(),
                    block: BlockRef::MAX,
                    index: 1,
                })
                .map(|e| e.into_inner()),
            Some(SuiErrorKind::TransactionNotYetValid { .. })
        ));
    }

    /// Deny-config updates are applied as a side effect of `verify_and_vote_batch`:
    /// a valid update from the block author lands in the manager, while spoofed
    /// (author mismatch) and far-future-generation updates pass validation but are
    /// not applied.
    #[sim_test]
    async fn deny_config_updates_applied_at_verification() {
        let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut c| {
            c.set_share_transaction_deny_config_in_consensus_for_testing(true);
            c
        });

        // A single-validator committee, so consensus authority index 0 (the author of
        // BlockRef::MIN) maps to `state.name`.
        let network_config =
            sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
                .committee_size(NonZeroUsize::new(1).unwrap())
                .build();
        let state = TestAuthorityBuilder::new()
            .with_network_config(&network_config, 0)
            .build()
            .await;
        let validator = SuiTxValidator::new(
            state.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(CheckpointServiceNoop {}),
            SuiTxValidatorMetrics::new(&Default::default()),
        );
        let manager = state.transaction_deny_config_manager().clone();

        let now_ms = crate::authority::AuthorityState::unixtime_now_ms();
        let msg_bytes = |authority, generation| {
            bcs::to_bytes(&ConsensusTransaction::new_update_transaction_deny_config(
                SharedTransactionDenyConfig::V1(SharedTransactionDenyConfigV1 {
                    authority,
                    generation,
                    rules: Some(sui_types::transaction_deny_rules::TransactionDenyRulesV1 {
                        package_publish_disabled: true,
                        ..Default::default()
                    }),
                }),
            ))
            .unwrap()
        };

        // Far-future generation: validation succeeds, but the update is not applied.
        let far_future = msg_bytes(
            state.name,
            now_ms + SharedTransactionDenyConfig::MAX_GENERATION_FUTURE_DRIFT_MS + 600_000,
        );
        assert!(
            validator
                .verify_and_vote_batch(&BlockRef::MIN, &[&far_future])
                .is_ok()
        );
        assert!(manager.peer_configs_snapshot().is_empty());

        // Authority claim that doesn't match the block author: validation succeeds,
        // but the update is not applied.
        let spoofed = msg_bytes(sui_types::base_types::AuthorityName::ZERO, now_ms);
        assert!(
            validator
                .verify_and_vote_batch(&BlockRef::MIN, &[&spoofed])
                .is_ok()
        );
        assert!(manager.peer_configs_snapshot().is_empty());

        // A sane update from the block author is applied.
        let sane = msg_bytes(state.name, now_ms);
        assert!(
            validator
                .verify_and_vote_batch(&BlockRef::MIN, &[&sane])
                .is_ok()
        );
        let snapshot = manager.peer_configs_snapshot();
        assert_eq!(snapshot.get(&state.name).unwrap().generation(), now_ms);
    }

    #[sim_test]
    async fn deny_config_v2_requires_protocol_flag() {
        for enabled in [false, true] {
            let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut c| {
                c.set_share_transaction_deny_config_in_consensus_for_testing(true);
                c.set_share_transaction_deny_config_v2_for_testing(enabled);
                c
            });
            let state = TestAuthorityBuilder::new().build().await;
            let validator = SuiTxValidator::new(
                state.clone(),
                state.epoch_store_for_testing().clone(),
                Arc::new(CheckpointServiceNoop {}),
                SuiTxValidatorMetrics::new(&Default::default()),
            );
            let msg = bcs::to_bytes(&ConsensusTransaction::new_update_transaction_deny_config(
                SharedTransactionDenyConfig::V2(SharedTransactionDenyConfigV2 {
                    authority: state.name,
                    generation: 1,
                    rules: None,
                }),
            ))
            .unwrap();
            assert_eq!(
                validator.verify_batch(&BlockRef::MIN, &[&msg]).is_ok(),
                enabled
            );

            // A scheme flag byte unknown to this binary must not make the block invalid,
            // since a newer binary may know it.
            let mut rules = sui_types::transaction_deny_rules::TransactionDenyRules::default();
            rules
                .denied_signature_schemes
                .insert("unknown(0xf0)".parse().unwrap());
            let msg = bcs::to_bytes(&ConsensusTransaction::new_update_transaction_deny_config(
                SharedTransactionDenyConfig::V2(SharedTransactionDenyConfigV2 {
                    authority: state.name,
                    generation: 2,
                    rules: Some(rules),
                }),
            ))
            .unwrap();
            assert_eq!(
                validator.verify_batch(&BlockRef::MIN, &[&msg]).is_ok(),
                enabled
            );
        }
    }
}
