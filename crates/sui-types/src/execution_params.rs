// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashSet;

use mysten_common::assert_reachable;
use nonempty::NonEmpty;
use once_cell::sync::Lazy;

use crate::{
    base_types::SequenceNumber,
    digests::TransactionDigest,
    execution_status::CongestedObjects,
    execution_status::ExecutionErrorKind,
    transaction::{CheckedInputObjects, TransactionExpiration},
};

/// Execution inputs computed before running a transaction: whether to fail it early (and with
/// which errors), plus context for gas charging. An execution input only - never serialized into
/// `TransactionEffects`, so adding fields here does not change effects or their digests.
#[derive(Debug, Clone)]
pub struct ExecutionOrEarlyError {
    early_errors: Option<NonEmpty<ExecutionErrorKind>>,
    /// Accumulator (settlement) root version assigned to this transaction. Gates the mainnet
    /// address-balance gas-smash short-circuit. Populated only for mainnet committed execution;
    /// `None` elsewhere, leaving that gate inert.
    accumulator_version: Option<SequenceNumber>,
}

impl ExecutionOrEarlyError {
    /// Execute the transaction normally (no predetermined early error).
    pub fn ok(accumulator_version: Option<SequenceNumber>) -> Self {
        Self {
            early_errors: None,
            accumulator_version,
        }
    }

    /// Skip execution and fail the transaction with `errors`.
    pub fn failed(
        errors: NonEmpty<ExecutionErrorKind>,
        accumulator_version: Option<SequenceNumber>,
    ) -> Self {
        Self {
            early_errors: Some(errors),
            accumulator_version,
        }
    }

    pub fn is_ok(&self) -> bool {
        self.early_errors.is_none()
    }

    /// The predetermined early errors, if any.
    pub fn early_errors(&self) -> Option<&NonEmpty<ExecutionErrorKind>> {
        self.early_errors.as_ref()
    }

    /// Consume self, returning the predetermined early errors, if any.
    pub fn into_early_errors(self) -> Option<NonEmpty<ExecutionErrorKind>> {
        self.early_errors
    }

    pub fn accumulator_version(&self) -> Option<SequenceNumber> {
        self.accumulator_version
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FundsWithdrawStatus {
    /// Either we don't know yet whether the funds withdrawals are sufficient or not,
    /// or we know for sure that the funds withdrawals are sufficient.
    /// The reason we don't need to distinguish between unknown and sufficient funds is that
    /// in either case we would have to go ahead and execute the transaction anyway.
    MaybeSufficient,
    // TODO(address-funds): Add information on the address and type?
    /// We know for sure that the funds withdrawals in this transaction do not all have enough funds.
    /// This takes account of both address and object funds withdrawals.
    Insufficient,
}

/// Determine if a transaction is predetermined to fail execution.
/// Returns all matching error kinds, or `None` if there is no early failure.
/// When we pass this to the execution engine, we will not execute the transaction
/// if it is predetermined to fail execution.
pub fn get_early_execution_error(
    transaction_digest: &TransactionDigest,
    input_objects: &CheckedInputObjects,
    config_certificate_deny_set: &HashSet<TransactionDigest>,
    funds_withdraw_status: &FundsWithdrawStatus,
    expiration: &TransactionExpiration,
    consensus_commit_timestamp_ms: Option<u64>,
) -> Option<NonEmpty<ExecutionErrorKind>> {
    let mut errors = vec![];
    if is_certificate_denied(transaction_digest, config_certificate_deny_set) {
        errors.push(ExecutionErrorKind::CertificateDenied);
    }

    if input_objects
        .inner()
        .contains_consensus_stream_ended_objects()
    {
        errors.push(ExecutionErrorKind::InputObjectDeleted);
    }

    let cancelled_objects = input_objects.inner().get_cancelled_objects();
    if let Some((cancelled_objects, reason)) = cancelled_objects {
        match reason {
            SequenceNumber::CONGESTED => {
                errors.push(
                    ExecutionErrorKind::ExecutionCancelledDueToSharedObjectCongestion {
                        congested_objects: CongestedObjects(cancelled_objects),
                    },
                );
            }
            SequenceNumber::RANDOMNESS_UNAVAILABLE => {
                errors.push(ExecutionErrorKind::ExecutionCancelledDueToRandomnessUnavailable);
            }
            _ => panic!("invalid cancellation reason SequenceNumber: {reason}"),
        }
    }

    if matches!(funds_withdraw_status, FundsWithdrawStatus::Insufficient) {
        assert_reachable!("insufficient funds for withdraw");
        errors.push(ExecutionErrorKind::InsufficientFundsForWithdraw);
    }

    // Expiry goes last, so that effects report any other early error, and the insufficient-funds
    // short-circuit still applies. When effects report `TransactionExpired` as the head error,
    // checkpoint execution uses the first expired millisecond and not the commit timestamp, so no
    // other early error may depend on the exact timestamp. For other failures it uses the commit
    // timestamp, so execution reproduces an expiry that effects do not report. Do not add an early
    // error after this one.
    if consensus_commit_timestamp_ms.is_some_and(|ts| expiration.is_expired_at(ts)) {
        errors.push(ExecutionErrorKind::TransactionExpired);
    }

    NonEmpty::from_vec(errors)
}

/// If a transaction digest shows up in this list, when executing such transaction,
/// we will always return `ExecutionError::CertificateDenied` without executing it (but still do
/// gas smashing). Because this list is not gated by protocol version, there are a few important
/// criteria for adding a digest to this list:
/// 1. The certificate must be causing all validators to either panic or hang forever deterministically.
/// 2. If we ever ship a fix to make it no longer panic or hang when executing such transaction, we
///    must make sure the transaction is already in this list. Otherwise nodes running the newer
///    version without these transactions in the list will generate forked result.
///
/// Below is a scenario of when we need to use this list:
/// 1. We detect that a specific transaction is causing all validators to either panic or hang forever deterministically.
/// 2. We push a CertificateDenyConfig to deny such transaction to all validators asap.
/// 3. To make sure that all fullnodes are able to sync to the latest version, we need to add the
///    transaction digest to this list as well asap, and ship this binary to all fullnodes, so that
///    they can sync past this transaction.
/// 4. We then can start fixing the issue, and ship the fix to all nodes.
/// 5. Unfortunately, we can't remove the transaction digest from this list, because if we do so,
///    any future node that sync from genesis will fork on this transaction. We may be able to
///    remove it once we have stable snapshots and the binary has a minimum supported protocol
///    version past the epoch.
fn get_denied_certificates() -> &'static HashSet<TransactionDigest> {
    static DENIED_CERTIFICATES: Lazy<HashSet<TransactionDigest>> = Lazy::new(|| HashSet::from([]));
    Lazy::force(&DENIED_CERTIFICATES)
}

// This is needed to initialize static variables in the simtest environment.
#[cfg(msim)]
pub fn get_denied_certificates_for_sim_test() -> &'static HashSet<TransactionDigest> {
    get_denied_certificates()
}

fn is_certificate_denied(
    transaction_digest: &TransactionDigest,
    certificate_deny_set: &HashSet<TransactionDigest>,
) -> bool {
    certificate_deny_set.contains(transaction_digest)
        || get_denied_certificates().contains(transaction_digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        base_types::ObjectID,
        transaction::{
            CheckedInputObjects, InputObjectKind, InputObjects, ObjectReadResult,
            ObjectReadResultKind, SharedObjectMutability,
        },
    };

    fn create_test_input_objects() -> CheckedInputObjects {
        let input_objects = InputObjects::new(vec![]);
        CheckedInputObjects::new_for_replay(input_objects)
    }

    #[test]
    fn test_early_execution_error_insufficient_balance() {
        let tx_digest = crate::digests::TransactionDigest::random();
        let input_objects = create_test_input_objects();
        let deny_set = HashSet::new();

        // Test with insufficient balance
        let result = get_early_execution_error(
            &tx_digest,
            &input_objects,
            &deny_set,
            &FundsWithdrawStatus::Insufficient,
            &TransactionExpiration::None,
            None,
        );
        assert_eq!(
            result.unwrap().into_iter().collect::<Vec<_>>(),
            vec![ExecutionErrorKind::InsufficientFundsForWithdraw],
        );

        // Test with sufficient balance
        let result = get_early_execution_error(
            &tx_digest,
            &input_objects,
            &deny_set,
            &FundsWithdrawStatus::MaybeSufficient,
            &TransactionExpiration::None,
            None,
        );
        assert!(result.is_none());
    }

    #[test]
    fn test_early_execution_error_expired() {
        let tx_digest = crate::digests::TransactionDigest::random();
        let input_objects = create_test_input_objects();
        let deny_set = HashSet::new();
        let expiration = TransactionExpiration::ValidDuring {
            min_epoch: None,
            max_epoch: None,
            min_timestamp: Some(1000),
            max_timestamp: Some(2000),
            chain: crate::digests::ChainIdentifier::default(),
            nonce: 0,
        };
        let errors = |status: &FundsWithdrawStatus, timestamp_ms: Option<u64>| {
            get_early_execution_error(
                &tx_digest,
                &input_objects,
                &deny_set,
                status,
                &expiration,
                timestamp_ms,
            )
            .map(|e| e.into_iter().collect::<Vec<_>>())
        };

        // `max_timestamp` covers the whole second, and `min_timestamp` is not checked.
        assert_eq!(errors(&FundsWithdrawStatus::MaybeSufficient, None), None);
        assert_eq!(errors(&FundsWithdrawStatus::MaybeSufficient, Some(0)), None);
        assert_eq!(
            errors(&FundsWithdrawStatus::MaybeSufficient, Some(2_000_999)),
            None
        );
        assert_eq!(
            errors(&FundsWithdrawStatus::MaybeSufficient, Some(2_001_000)),
            Some(vec![ExecutionErrorKind::TransactionExpired])
        );
        // Expiry follows other early errors.
        assert_eq!(
            errors(&FundsWithdrawStatus::Insufficient, Some(2_001_000)),
            Some(vec![
                ExecutionErrorKind::InsufficientFundsForWithdraw,
                ExecutionErrorKind::TransactionExpired,
            ])
        );
        assert_eq!(expiration.first_expired_timestamp_ms(), Some(2_001_000));
    }

    #[test]
    fn test_early_execution_error_collects_all() {
        let tx_digest = crate::digests::TransactionDigest::random();
        let input_objects = create_test_input_objects();

        // Certificate denial + insufficient balance collected together.
        let mut deny_set = HashSet::new();
        deny_set.insert(tx_digest);
        let result = get_early_execution_error(
            &tx_digest,
            &input_objects,
            &deny_set,
            &FundsWithdrawStatus::Insufficient,
            &TransactionExpiration::None,
            None,
        );
        assert_eq!(
            result.unwrap().into_iter().collect::<Vec<_>>(),
            vec![
                ExecutionErrorKind::CertificateDenied,
                ExecutionErrorKind::InsufficientFundsForWithdraw,
            ],
        );

        // Deleted input objects + insufficient balance.
        let input_objects = InputObjects::new(vec![ObjectReadResult {
            input_object_kind: InputObjectKind::SharedMoveObject {
                id: ObjectID::random(),
                initial_shared_version: SequenceNumber::MIN,
                mutability: SharedObjectMutability::Immutable,
            },
            object: ObjectReadResultKind::ObjectConsensusStreamEnded(
                SequenceNumber::MIN, // doesn't matter
                tx_digest,
            ),
        }]);
        deny_set.clear();
        let result = get_early_execution_error(
            &tx_digest,
            &CheckedInputObjects::new_for_replay(input_objects),
            &deny_set,
            &FundsWithdrawStatus::Insufficient,
            &TransactionExpiration::None,
            None,
        );
        assert_eq!(
            result.unwrap().into_iter().collect::<Vec<_>>(),
            vec![
                ExecutionErrorKind::InputObjectDeleted,
                ExecutionErrorKind::InsufficientFundsForWithdraw,
            ],
        );

        // Cancelled (congestion) + insufficient balance.
        let input_objects = InputObjects::new(vec![ObjectReadResult {
            input_object_kind: InputObjectKind::SharedMoveObject {
                id: ObjectID::random(),
                initial_shared_version: SequenceNumber::MIN,
                mutability: SharedObjectMutability::Immutable,
            },
            object: ObjectReadResultKind::CancelledTransactionSharedObject(
                SequenceNumber::CONGESTED,
            ),
        }]);
        let result = get_early_execution_error(
            &tx_digest,
            &CheckedInputObjects::new_for_replay(input_objects),
            &deny_set,
            &FundsWithdrawStatus::Insufficient,
            &TransactionExpiration::None,
            None,
        );
        let result: Vec<_> = result.unwrap().into_iter().collect();
        assert_eq!(result.len(), 2);
        assert!(matches!(
            result[0],
            ExecutionErrorKind::ExecutionCancelledDueToSharedObjectCongestion { .. }
        ));
        assert_eq!(result[1], ExecutionErrorKind::InsufficientFundsForWithdraw);
    }
}
