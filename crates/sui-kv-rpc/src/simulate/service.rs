// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `SimulateTransaction`: one request's run of the simulate core against a snapshot at its served
//! checkpoint C, in the context of C's epoch, and the response rendered as a fullnode renders it.
//!
//! A request runs within its timeout, measured from when it starts to wait for a permit. A permit
//! bounds the requests that run at once. A request that gets no permit within its timeout never
//! ran, and answers `Unavailable` so that its client can retry it on another replica. One that
//! runs past its timeout answers `DeadlineExceeded`. The request's blocking closure holds its
//! permit until it returns, even after the request times out, so the permits also bound the
//! threads of tokio's blocking pool that simulations hold.
//!
//! With its permit, a request reads what it names into its snapshot concurrently, unless the
//! prefetch is off (see [`super::prefetch`]), and then runs the core on a blocking thread, which
//! blocks on each read that the prefetch did not make. The prefetch runs under the permit, so
//! that requests waiting for one add no BigTable reads, and ends within one read timeout, so that
//! a slow read of an object that the request may not need delays it by at most that much.
//!
//! kv-rpc refuses coin selection, because it has no index of the coins that an address owns. A
//! request that asks for gas selection without a budget is refused only after the run that
//! estimates its budget, when the core turns to the sender's coins.
//!
//! The response differs from a fullnode's in three ways:
//!
//! - It does not suggest a gas price, because kv-rpc has no view of the validators' congestion.
//! - Objects have no `display`, which kv-rpc does not render.
//! - Clever errors resolve as of C, the way kv-rpc resolves them for an indexed transaction, where
//!   a fullnode resolves them against its latest state.

use std::sync::Arc;
use std::time::Duration;

use prometheus::Registry;
use sui_package_resolver::PackageStore;
use sui_package_resolver::Resolver;
use sui_protocol_config::ProtocolVersion;
use sui_rpc::field::FieldMaskTree;
use sui_rpc::proto::google::rpc::bad_request::FieldViolation;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionResponse;
use sui_rpc::proto::sui::rpc::v2::TransactionEffects;
use sui_rpc_api::ErrorReason;
use sui_rpc_api::RpcError;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::SimulatedTransaction;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::SimulationError;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::simulate;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::simulation_failure_error;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::validate_simulate_read_mask;
use sui_types::IMPLICITLY_READ_SYSTEM_OBJECTS;
use sui_types::digests::ChainIdentifier;
use sui_types::execution_status::ExecutionFailure;
use sui_types::execution_status::ExecutionStatus;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tonic::Code;

use super::backend::KvSimulationBackend;
use super::metrics::SimulationMetrics;
use super::prefetch::prefetch;
use super::simulator::Simulator;
use super::snapshot::ReadLimits;
use super::snapshot::RequestCounts;
use crate::SimulateTransactionConfig;
use crate::bigtable_client::BigTableClient;
use crate::clever_error::CleverErrorResolver;
use crate::clever_error::ExecutedAt;
use crate::package_store::overlay_resolver;
use crate::render::command_results_to_response;
use crate::render::simulated_transaction_to_response;
use crate::served_height::ServedHeight;

/// Serves `SimulateTransaction`. Every listener of a server shares one, so they share its permits
/// and its caches.
pub(crate) struct SimulationService {
    simulator: Arc<Simulator>,
    permits: Arc<Semaphore>,
    timeout: Duration,
    read_timeout: Duration,
    prefetch: bool,
    metrics: Arc<SimulationMetrics>,
}

impl SimulationService {
    /// A service of the chain `chain_identifier` names, under `config`, whose metrics are
    /// registered in `registry`. Fails if `config` allows no request to run, or more than a
    /// tokio semaphore can count.
    pub(crate) fn new(
        chain_identifier: ChainIdentifier,
        config: SimulateTransactionConfig,
        registry: &Registry,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (1..=Semaphore::MAX_PERMITS).contains(&config.max_concurrency),
            "max_concurrency must be between 1 and {}, not {}",
            Semaphore::MAX_PERMITS,
            config.max_concurrency,
        );
        anyhow::ensure!(
            !config.timeout.is_zero(),
            "timeout must be greater than zero"
        );
        anyhow::ensure!(
            !config.read_timeout.is_zero(),
            "read_timeout must be greater than zero"
        );
        Ok(Self {
            simulator: Arc::new(Simulator::new(
                chain_identifier,
                config.package_cache_bytes,
                registry,
            )),
            permits: Arc::new(Semaphore::new(config.max_concurrency)),
            timeout: config.timeout,
            read_timeout: config.read_timeout,
            prefetch: config.prefetch,
            metrics: Arc::new(SimulationMetrics::new(registry)),
        })
    }

    /// Simulate the transaction of `request` at `served`, reading through `client`, the request's
    /// BigTable client, and render the response under its read mask. Packages that render the
    /// response resolve from the simulation's objects first, and then from `package_store`.
    /// `client_protocol_version` is the protocol version that the client reports.
    ///
    /// An invalid read mask, or a missing transaction, is refused before `served`, which a replica
    /// without a served height does not have, is needed, and before the request waits for a
    /// permit.
    pub(crate) async fn simulate(
        &self,
        served: Result<ServedHeight, RpcError>,
        client: BigTableClient,
        package_store: Arc<dyn PackageStore>,
        client_protocol_version: Option<ProtocolVersion>,
        request: SimulateTransactionRequest,
    ) -> Result<SimulateTransactionResponse, RpcError> {
        let read_mask = validate_simulate_read_mask(request.read_mask.as_ref())?;
        if request.transaction.is_none() {
            return Err(FieldViolation::new("transaction")
                .with_reason(ErrorReason::FieldMissing)
                .into());
        }
        let served = served?;
        let deadline = Instant::now() + self.timeout;
        let simulation = async {
            let outcome = self
                .run(
                    deadline,
                    served,
                    client.clone(),
                    client_protocol_version,
                    request,
                )
                .await?;
            render_response(outcome, &read_mask, served, client, package_store).await
        };
        tokio::time::timeout_at(deadline, simulation)
            .await
            .unwrap_or_else(|_| {
                Err(RpcError::new(
                    Code::DeadlineExceeded,
                    format!("the simulation did not finish within {:?}", self.timeout),
                ))
            })
    }

    /// The permits that bound the requests that run at once.
    #[cfg(test)]
    pub(super) fn permits(&self) -> &Semaphore {
        &self.permits
    }

    /// Run the simulate core on `request` against a snapshot at `served`, read through `client`,
    /// with every read bounded by `deadline`, once a permit is free. `Unavailable` if no permit
    /// frees up before `deadline`.
    async fn run(
        &self,
        deadline: Instant,
        served: ServedHeight,
        client: BigTableClient,
        client_protocol_version: Option<ProtocolVersion>,
        request: SimulateTransactionRequest,
    ) -> Result<Result<SimulatedTransaction, SimulationError>, RpcError> {
        // The caller's timeout has the same deadline, and polls this future before its own timer,
        // so a request that is still waiting at the deadline answers this error.
        let waiting = self.metrics.wait_for_permit();
        let permit = tokio::time::timeout_at(deadline, self.permits.clone().acquire_owned())
            .await
            .map_err(|_| {
                RpcError::new(
                    Code::Unavailable,
                    format!(
                        "no simulation could start within {:?}, because the replica was running \
                         as many as it allows; retry, preferably on another replica",
                        self.timeout
                    ),
                )
            })?
            .map_err(|_| RpcError::new(Code::Internal, "the simulation permits were closed"))?;
        drop(waiting);
        let permit = self.metrics.hold(permit);
        let limits = ReadLimits {
            read_timeout: self.read_timeout,
            deadline,
        };
        let (store, epoch) = self.simulator.snapshot(client, served, limits).await?;
        let observe = ObserveRequest {
            metrics: self.metrics.clone(),
            counts: store.counts(),
        };
        if self.prefetch {
            let started = Instant::now();
            let until = (started + self.read_timeout).min(deadline);
            prefetch(
                &store,
                &request,
                self.simulator.chain_identifier(),
                epoch.protocol_config(),
                until,
            )
            .await;
            self.metrics.observe_prefetch(started.elapsed());
        }
        let simulator = self.simulator.clone();
        store
            .run_blocking(move |snapshot| {
                let _permit = permit;
                // Declared after the permit, so that it is dropped first, and a request that no
                // longer counts as running has been recorded.
                let _observe = observe;
                // The core drops an implicitly read system object that it cannot read, and the
                // adapter then reports an invariant violation, which also counts in a metric.
                // Reading them first stops the request at such a failure before the core runs,
                // and the core then finds them in the snapshot's caches.
                for id in IMPLICITLY_READ_SYSTEM_OBJECTS {
                    snapshot.latest(*id).map_err(RpcError::from)?;
                }
                let backend = KvSimulationBackend::new(&simulator, snapshot, &epoch);
                simulate(&backend, &request, client_protocol_version)
            })
            .await
    }
}

/// Records what a request did through its snapshot when dropped. The request's simulation owns it,
/// so a request counts when its simulation returns, which is after the request ends if the request
/// runs past its timeout or its client goes away. The counts then include the reads and the
/// failure that end the simulation. A request that ends before its simulation starts counts when it
/// ends.
struct ObserveRequest {
    metrics: Arc<SimulationMetrics>,
    counts: Arc<RequestCounts>,
}

impl Drop for ObserveRequest {
    fn drop(&mut self) {
        self.metrics.observe_request(&self.counts);
    }
}

/// The response to a request served at `served`, whose simulation ended in `outcome`, rendered
/// under `read_mask`. Packages resolve from the simulation's objects first, and then from
/// `package_store`. Clever errors read their packages through `client`.
async fn render_response(
    outcome: Result<SimulatedTransaction, SimulationError>,
    read_mask: &FieldMaskTree,
    served: ServedHeight,
    client: BigTableClient,
    package_store: Arc<dyn PackageStore>,
) -> Result<SimulateTransactionResponse, RpcError> {
    // C is a checkpoint of the served epoch, so it locates the system package versions that the
    // epoch runs. The simulation itself read the system packages at C, which differ from those
    // at the epoch's last checkpoint (see `super::epoch`).
    let executed_at = ExecutedAt {
        checkpoint: Some(served.checkpoint),
        epoch: served.epoch,
    };
    let SimulatedTransaction {
        transaction,
        result,
    } = match outcome {
        Ok(simulated) => simulated,
        Err(SimulationError::Rpc(error)) => return Err(error),
        // The core reports an estimation failure only after coin selection finds too little, and
        // kv-rpc refuses coin selection first, so this arm does not run today. It renders the
        // failure as a fullnode does in case the core reaches it another way.
        Err(SimulationError::EstimationFailed(failure)) => {
            let clever_errors =
                CleverErrorResolver::new(client, Arc::new(Resolver::new(package_store)));
            return Err(estimation_failure_error(failure, &clever_errors, executed_at).await);
        }
    };

    let resolver = overlay_resolver(&result.objects, package_store);
    let clever_errors = CleverErrorResolver::new(client, resolver.clone());
    let mut response = SimulateTransactionResponse::default();
    if let Some(mask) = read_mask.subtree(SimulateTransactionResponse::TRANSACTION_FIELD.name) {
        response.transaction = Some(
            simulated_transaction_to_response(
                &transaction,
                &result,
                &mask,
                &resolver,
                &clever_errors,
                executed_at,
            )
            .await,
        );
    }
    if read_mask.contains(SimulateTransactionResponse::COMMAND_OUTPUTS_FIELD.name) {
        response.command_outputs =
            command_results_to_response(result.execution_result, &resolver).await;
    }
    Ok(response)
}

/// [`simulation_failure_error`] for `failure`, with its clever error rendered as the effects of a
/// simulation render it.
pub(super) async fn estimation_failure_error(
    failure: ExecutionFailure,
    clever_errors: &CleverErrorResolver,
    executed_at: ExecutedAt,
) -> RpcError {
    let mut effects = TransactionEffects::default();
    effects.status = Some(ExecutionStatus::Failure(failure.clone()).into());
    clever_errors
        .render(&mut effects, &FieldMaskTree::new_wildcard(), executed_at)
        .await;
    match effects.status.and_then(|status| status.error) {
        Some(execution_error) => simulation_failure_error(&failure, execution_error),
        None => RpcError::new(
            Code::Internal,
            format!("the failed execution status of {failure:?} rendered without an error"),
        ),
    }
}
