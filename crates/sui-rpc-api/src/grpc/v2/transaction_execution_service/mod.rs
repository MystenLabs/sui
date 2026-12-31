// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::ErrorReason;
use crate::RpcError;
use crate::RpcService;
use crate::grpc::v2::render::{ExecutedAt, RenderContext};
use prost_types::FieldMask;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::field::FieldMaskUtil;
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
use sui_types::signature::GenericSignature;
use sui_types::storage::ObjectKey;
use sui_types::transaction_executor::TransactionExecutor;
use tap::Pipe;

mod simulate;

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

        let service = self.with_live_reader_active();
        execute_transaction(&service, executor, request.into_inner())
            .await
            .map(tonic::Response::new)
            .map_err(Into::into)
    }

    async fn simulate_transaction(
        &self,
        request: tonic::Request<SimulateTransactionRequest>,
    ) -> Result<tonic::Response<SimulateTransactionResponse>, tonic::Status> {
        let service = self.for_request(&request).into_owned();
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

#[tracing::instrument(skip(service, executor))]
pub async fn execute_transaction(
    service: &RpcService,
    executor: &std::sync::Arc<dyn TransactionExecutor>,
    request: ExecuteTransactionRequest,
) -> Result<ExecuteTransactionResponse, RpcError> {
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

    let (signatures, generic_signatures) = request
        .signatures
        .iter()
        .enumerate()
        .map(|(i, signature)| {
            let invalid = |e: String| {
                FieldViolation::new_at("signatures", i)
                    .with_description(format!("invalid signature: {e}"))
                    .with_reason(ErrorReason::FieldInvalid)
            };
            let signature = sui_sdk_types::UserSignature::try_from(signature)
                .map_err(|e| invalid(e.to_string()))?;
            // sui-sdk-types decodes some signatures that sui-types refuses, such as a legacy
            // multisig with a secp384r1 member signature. This conversion reports them as an
            // invalid argument.
            let generic_signature = GenericSignature::try_from(signature.clone())
                .map_err(|e| invalid(e.to_string()))?;
            Ok::<_, FieldViolation>((signature, generic_signature))
        })
        .collect::<Result<(Vec<_>, Vec<_>), _>>()?;

    let read_mask = {
        let read_mask = request
            .read_mask
            .unwrap_or_else(|| FieldMask::from_str(EXECUTE_TRANSACTION_READ_MASK_DEFAULT));
        read_mask
            .validate::<ExecutedTransaction>()
            .map_err(|path| {
                FieldViolation::new("read_mask")
                    .with_description(format!("invalid read_mask path: {path}"))
                    .with_reason(ErrorReason::FieldInvalid)
            })?;
        FieldMaskTree::from(read_mask)
    };

    let request = sui_types::transaction_driver_types::ExecuteTransactionRequestV3 {
        transaction: sui_types::transaction::Transaction::from_generic_sig_data(
            transaction.clone().try_into()?,
            generic_signatures,
        ),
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
