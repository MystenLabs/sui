// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::ErrorReason;
use crate::RpcError;
use crate::RpcService;
use crate::grpc::v2::render::{ExecutedAt, RenderContext};
use sui_rpc::field::FieldMaskTree;
use sui_rpc::merge::Merge;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::ExecuteTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::ObjectSet;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::Transaction;
use sui_rpc::proto::sui::rpc::v2::TransactionEffects;
use sui_rpc::proto::sui::rpc::v2::UserSignature;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionService;
use sui_types::balance_change::derive_balance_changes_2;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::effects::UnchangedConsensusKind;
use sui_types::storage::ObjectKey;
use sui_types::transaction_executor::TransactionExecutor;
use tap::Pipe;

pub mod simulate;

#[tonic::async_trait]
impl TransactionExecutionService for RpcService {
    async fn execute_transaction(
        &self,
        request: tonic::Request<ExecuteTransactionRequest>,
    ) -> Result<tonic::Response<ExecuteTransactionResponse>, tonic::Status> {
        let executor = self
            .executor
            .as_ref()
            .ok_or_else(|| tonic::Status::unimplemented("no transaction executor"))?;

        execute_transaction(self, executor, request.into_inner())
            .await
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn simulate_transaction(
        &self,
        request: tonic::Request<SimulateTransactionRequest>,
    ) -> Result<tonic::Response<SimulateTransactionResponse>, tonic::Status> {
        let service = self.clone();
        if let Some(metrics) = &self.metrics {
            metrics.observe_simulate_client_protocol_version(
                crate::client_protocol_version::client_protocol_version_for_metrics(
                    request.metadata(),
                ),
            );
        }
        let client_protocol_version = crate::client_protocol_version(request.metadata());
        let request = request.into_inner();
        tokio::task::spawn_blocking(move || {
            simulate::simulate_transaction(&service, request, client_protocol_version)
        })
        .await
        .map_err(|e| tonic::Status::internal(format!("simulate_transaction task failed: {e}")))?
        .map(tonic::Response::new)
        .map_err(Into::into)
    }
}

pub const EXECUTE_TRANSACTION_READ_MASK_DEFAULT: &str =
    crate::read_mask_defaults::EXECUTE_TRANSACTION;
// Current maximum number of supported UserSignature's,
// one for the sender and one for an optional sponsor
const MAX_NUMBER_OF_SIGNATURES: usize = 2;

/// An `ExecuteTransactionRequest` that passed [`validate_execute_request`].
#[derive(Debug)]
pub struct ValidatedExecuteRequest {
    /// The transaction as the client sent it, for rendering the response.
    pub transaction: sui_sdk_types::Transaction,
    /// The client's user signatures, for rendering the response.
    pub signatures: Vec<sui_sdk_types::UserSignature>,
    /// The transaction with its signatures, for submission.
    pub signed_transaction: sui_types::transaction::Transaction,
    /// The request's read mask, or [`EXECUTE_TRANSACTION_READ_MASK_DEFAULT`] if it has none.
    pub read_mask: FieldMaskTree,
}

/// Decode `request` and check its transaction, its signatures (at most two: the sender's and an
/// optional sponsor's), and its read mask. An invalid field is `InvalidArgument` with a
/// `BadRequest` field violation. Signatures are decoded but not verified.
pub fn validate_execute_request(
    request: ExecuteTransactionRequest,
) -> Result<ValidatedExecuteRequest, RpcError> {
    let transaction = request
        .transaction
        .as_ref()
        .ok_or_else(|| FieldViolation::new("transaction").with_reason(ErrorReason::FieldMissing))?
        .pipe(sui_sdk_types::Transaction::try_from)
        .map_err(|e| {
            FieldViolation::new("transaction")
                .with_description(format!("invalid transaction: {e}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?;

    if request.signatures.len() > MAX_NUMBER_OF_SIGNATURES {
        return Err(FieldViolation::new("signatures")
            .with_description(format!(
                "{} provided signatures exceeds the maximum allowed of {}",
                request.signatures.len(),
                MAX_NUMBER_OF_SIGNATURES
            ))
            .with_reason(ErrorReason::FieldInvalid)
            .into());
    }

    let signatures = request
        .signatures
        .iter()
        .enumerate()
        .map(|(i, signature)| {
            sui_sdk_types::UserSignature::try_from(signature).map_err(|e| {
                FieldViolation::new_at("signatures", i)
                    .with_description(format!("invalid signature: {e}"))
                    .with_reason(ErrorReason::FieldInvalid)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let signed_transaction = sui_sdk_types::SignedTransaction {
        transaction: transaction.clone(),
        signatures: signatures.clone(),
    };

    let read_mask = crate::read_mask_defaults::validate_read_mask::<ExecutedTransaction>(
        request.read_mask,
        EXECUTE_TRANSACTION_READ_MASK_DEFAULT,
    )?;

    Ok(ValidatedExecuteRequest {
        transaction,
        signatures,
        signed_transaction: signed_transaction.try_into()?,
        read_mask,
    })
}

#[tracing::instrument(skip(service, executor))]
async fn execute_transaction(
    service: &RpcService,
    executor: &std::sync::Arc<dyn TransactionExecutor>,
    request: ExecuteTransactionRequest,
) -> Result<ExecuteTransactionResponse, RpcError> {
    let ValidatedExecuteRequest {
        transaction,
        signatures,
        signed_transaction,
        read_mask,
    } = validate_execute_request(request)?;

    let request = sui_types::transaction_driver_types::ExecuteTransactionRequestV3 {
        transaction: signed_transaction,
        include_events: read_mask.contains(ExecutedTransaction::EVENTS_FIELD.name),
        include_input_objects: read_mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD.name)
            || read_mask.contains(ExecutedTransaction::OBJECTS_FIELD.name)
            || read_mask.contains(ExecutedTransaction::EFFECTS_FIELD.name),
        include_output_objects: read_mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD.name)
            || read_mask.contains(ExecutedTransaction::OBJECTS_FIELD.name)
            || read_mask.contains(ExecutedTransaction::EFFECTS_FIELD.name),
        include_auxiliary_data: false,
    };

    let sui_types::transaction_driver_types::ExecuteTransactionResponseV3 {
        effects:
            sui_types::transaction_driver_types::FinalizedEffects {
                effects,
                finality_info: _,
            },
        events,
        input_objects,
        output_objects,
        auxiliary_data: _,
    } = executor.execute_transaction(request, None).await?;

    let executed_transaction = {
        // Build the objects set first so we can use it for event JSON rendering.
        // This allows resolving types from packages that were just published in this transaction.
        let mut objects = sui_types::full_checkpoint_content::ObjectSet::default();
        for o in input_objects
            .into_iter()
            .chain(output_objects.into_iter())
            .flatten()
        {
            objects.insert(o);
        }

        let render_context = RenderContext::new(&service.reader, Some(&objects));
        let events = read_mask
            .subtree(ExecutedTransaction::EVENTS_FIELD)
            .and_then(|mask| {
                events.map(|events| service.render_events_to_proto(&events, &mask, &render_context))
            });

        let balance_changes = if read_mask.contains(ExecutedTransaction::BALANCE_CHANGES_FIELD) {
            derive_balance_changes_2(&effects, &objects)
                .into_iter()
                .map(Into::into)
                .collect()
        } else {
            vec![]
        };

        let object_messages = read_mask
            .subtree(
                ExecutedTransaction::path_builder()
                    .objects()
                    .objects()
                    .finish(),
            )
            .map(|mask| {
                ObjectSet::default().with_objects(
                    objects
                        .iter()
                        .map(|o| service.render_object_to_proto(o, &mask, &render_context))
                        .collect(),
                )
            });
        drop(render_context);

        let effects = read_mask
            .subtree(ExecutedTransaction::EFFECTS_FIELD)
            .map(|mask| {
                // The executor returns only the objects the transaction changed, so read-only
                // consensus inputs are fetched for their unchanged entries' `object_type`, after
                // the response's `objects` are rendered. A version the store no longer holds
                // leaves its entry untyped.
                if mask.contains(TransactionEffects::UNCHANGED_CONSENSUS_OBJECTS_FIELD) {
                    let read_only_keys: Vec<_> = effects
                        .unchanged_consensus_objects()
                        .into_iter()
                        .filter_map(|(object_id, kind)| match kind {
                            UnchangedConsensusKind::ReadOnlyRoot((version, _)) => {
                                Some(ObjectKey(object_id, version))
                            }
                            _ => None,
                        })
                        .collect();
                    for object in service
                        .reader
                        .inner()
                        .multi_get_objects_by_key(&read_only_keys)
                        .into_iter()
                        .flatten()
                    {
                        objects.insert(object);
                    }
                }
                service.render_effects_to_proto(
                    &effects,
                    &[],
                    &objects,
                    &mask,
                    ExecutedAt::LatestState,
                )
            });

        let mut message = ExecutedTransaction::default();
        message.digest = read_mask
            .contains(ExecutedTransaction::DIGEST_FIELD)
            .then(|| transaction.digest().to_string());
        message.transaction = read_mask
            .subtree(ExecutedTransaction::TRANSACTION_FIELD)
            .map(|mask| Transaction::merge_from(transaction, &mask));
        message.signatures = read_mask
            .subtree(ExecutedTransaction::SIGNATURES_FIELD)
            .map(|mask| {
                signatures
                    .into_iter()
                    .map(|s| UserSignature::merge_from(s, &mask))
                    .collect()
            })
            .unwrap_or_default();
        message.effects = effects;
        message.events = events;
        message.balance_changes = balance_changes;
        message.objects = object_messages;
        message
    };

    Ok(ExecuteTransactionResponse::default().with_transaction(executed_transaction))
}

#[cfg(test)]
mod tests {
    use prost_types::FieldMask;
    use sui_rpc::field::FieldMaskUtil;
    use sui_rpc::proto::google::rpc::BadRequest;
    use sui_types::crypto::AccountKeyPair;
    use sui_types::crypto::SuiKeyPair;
    use sui_types::crypto::get_key_pair;

    use super::*;

    /// A transfer signed by its sender.
    fn signed_transfer() -> sui_types::transaction::Transaction {
        let (sender, key): (_, AccountKeyPair) = get_key_pair();
        sui_types::utils::make_transaction(sender, &SuiKeyPair::Ed25519(key))
    }

    /// A request to execute `transaction` with `signatures`.
    fn request(
        transaction: &sui_types::transaction::Transaction,
        signatures: &[sui_sdk_types::UserSignature],
    ) -> ExecuteTransactionRequest {
        let signed = sui_sdk_types::SignedTransaction::try_from(transaction.clone()).unwrap();
        let mut request = ExecuteTransactionRequest::default();
        request.transaction = Some(signed.transaction.into());
        request.signatures = signatures.iter().cloned().map(Into::into).collect();
        request
    }

    fn sdk_signatures(
        transaction: &sui_types::transaction::Transaction,
    ) -> Vec<sui_sdk_types::UserSignature> {
        sui_sdk_types::SignedTransaction::try_from(transaction.clone())
            .unwrap()
            .signatures
    }

    /// Asserts `error` is `InvalidArgument` with exactly one field violation, for `field` with
    /// `reason`.
    fn assert_field_violation(error: RpcError, field: &str, reason: ErrorReason) {
        let status = error.into_status_proto();
        assert_eq!(
            status.code,
            tonic::Code::InvalidArgument as i32,
            "{status:?}"
        );
        let violations: Vec<FieldViolation> = status
            .details
            .iter()
            .filter_map(|detail| detail.to_msg::<BadRequest>().ok())
            .flat_map(|bad_request| bad_request.field_violations)
            .collect();
        let [violation] = violations.as_slice() else {
            panic!("expected exactly one field violation in {status:?}");
        };
        assert_eq!(violation.field, field, "{status:?}");
        assert_eq!(violation.reason, reason.as_str_name(), "{status:?}");
    }

    #[test]
    fn decodes_a_signed_transaction_with_the_default_read_mask() {
        let transaction = signed_transfer();
        let signatures = sdk_signatures(&transaction);

        let validated = validate_execute_request(request(&transaction, &signatures)).unwrap();

        let sdk = sui_sdk_types::SignedTransaction::try_from(transaction.clone()).unwrap();
        assert_eq!(validated.transaction, sdk.transaction);
        assert_eq!(validated.signatures, signatures);
        assert_eq!(validated.signed_transaction, transaction);
        assert!(
            validated
                .read_mask
                .contains(ExecutedTransaction::EFFECTS_FIELD)
        );
        assert!(
            !validated
                .read_mask
                .contains(ExecutedTransaction::EVENTS_FIELD)
        );
    }

    #[test]
    fn keeps_an_explicit_read_mask() {
        let transaction = signed_transfer();
        let mut request = request(&transaction, &sdk_signatures(&transaction));
        request.read_mask = Some(FieldMask::from_paths(["digest", "events"]));

        let validated = validate_execute_request(request).unwrap();

        assert!(
            validated
                .read_mask
                .contains(ExecutedTransaction::DIGEST_FIELD)
        );
        assert!(
            validated
                .read_mask
                .contains(ExecutedTransaction::EVENTS_FIELD)
        );
        assert!(
            !validated
                .read_mask
                .contains(ExecutedTransaction::EFFECTS_FIELD)
        );
    }

    /// A sender and a sponsor signature are accepted. They are decoded but not verified, so a
    /// repeated signature passes.
    #[test]
    fn accepts_two_signatures() {
        let transaction = signed_transfer();
        let [signature] = sdk_signatures(&transaction).try_into().unwrap();
        let signatures = [signature.clone(), signature];

        let validated = validate_execute_request(request(&transaction, &signatures)).unwrap();

        assert_eq!(validated.signatures, signatures);
        assert_eq!(
            validated.signed_transaction.tx_signatures().len(),
            signatures.len()
        );
    }

    #[test]
    fn rejects_each_invalid_field() {
        let transaction = signed_transfer();
        let [signature] = sdk_signatures(&transaction).try_into().unwrap();
        let valid = request(&transaction, std::slice::from_ref(&signature));
        let invalid = |change: fn(&mut ExecuteTransactionRequest)| {
            let mut request = valid.clone();
            change(&mut request);
            request
        };

        let cases = [
            (
                "missing transaction",
                invalid(|request| request.transaction = None),
                "transaction",
                ErrorReason::FieldMissing,
            ),
            (
                "undecodable transaction",
                invalid(|request| request.transaction = Some(Transaction::default())),
                "transaction",
                ErrorReason::FieldInvalid,
            ),
            (
                "three signatures",
                invalid(|request| request.signatures = vec![request.signatures[0].clone(); 3]),
                "signatures",
                ErrorReason::FieldInvalid,
            ),
            (
                "undecodable second signature",
                invalid(|request| request.signatures.push(UserSignature::default())),
                "signatures[1]",
                ErrorReason::FieldInvalid,
            ),
            (
                "unknown read mask path",
                invalid(|request| {
                    request.read_mask = Some(FieldMask::from_paths(["no_such_field"]))
                }),
                "read_mask",
                ErrorReason::FieldInvalid,
            ),
        ];

        for (case, request, field, reason) in cases {
            let error = validate_execute_request(request)
                .map(|validated| panic!("{case}: accepted as {validated:?}"))
                .unwrap_err();
            assert_field_violation(error, field, reason);
        }
    }
}
