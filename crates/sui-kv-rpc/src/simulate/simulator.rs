// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The parts of simulation that every request shares, and the call into the simulate core.
//!
//! A fullnode reads part of its simulation configuration from its node config: the transactions
//! and features its operator denies, the certificates it refuses to execute, and the limits of
//! the bytecode verifier. kv-rpc has no node config, so it uses the defaults of one, which deny
//! nothing. Validators apply their own configuration when a transaction is submitted.

use std::collections::HashSet;
use std::sync::Arc;

use prometheus::Registry;
use sui_config::transaction_deny_config::TransactionDenyConfig;
use sui_config::verifier_signing_config::VerifierSigningConfig;
use sui_rpc_api::RpcError;
use sui_types::coin_reservation::BorrowedCoinReservationResolver;
use sui_types::digests::ChainIdentifier;
use sui_types::digests::TransactionDigest;
use sui_types::error::SuiErrorKind;
use sui_types::error::SuiResult;
use sui_types::metrics::BytecodeVerifierMetrics;
use sui_types::metrics::ExecutionMetrics;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction_executor::SimulateTransactionResult;
use sui_types::transaction_executor::TransactionChecks;

use super::epoch::EpochContext;
use super::epoch::EpochContexts;
use super::package_cache::PackageCache;
use super::snapshot::BlockingSnapshot;
use super::snapshot::ReadLimits;
use super::snapshot::SnapshotStore;
use crate::bigtable_client::BigTableClient;
use crate::served_height::ServedHeight;

/// Simulates transactions against snapshots of one chain's BigTable.
pub(crate) struct Simulator {
    chain_identifier: ChainIdentifier,
    epochs: EpochContexts,
    packages: Arc<PackageCache>,
    transaction_deny_config: TransactionDenyConfig,
    certificate_deny_set: HashSet<TransactionDigest>,
    verifier_signing_config: VerifierSigningConfig,
    bytecode_verifier_metrics: Arc<BytecodeVerifierMetrics>,
    execution_metrics: Arc<ExecutionMetrics>,
}

impl Simulator {
    /// A simulator of the chain `chain_identifier` names, whose package cache holds packages
    /// whose modules total about `package_cache_bytes`, and whose execution metrics are
    /// registered in `registry`. The Move VM of each epoch's executor keeps its own cache of the
    /// packages it loads, which `package_cache_bytes` does not bound.
    pub(crate) fn new(
        chain_identifier: ChainIdentifier,
        package_cache_bytes: u64,
        registry: &Registry,
    ) -> Self {
        Self {
            chain_identifier,
            epochs: EpochContexts::new(chain_identifier),
            packages: Arc::new(PackageCache::new(package_cache_bytes)),
            transaction_deny_config: TransactionDenyConfig::default(),
            certificate_deny_set: HashSet::new(),
            verifier_signing_config: VerifierSigningConfig::default(),
            bytecode_verifier_metrics: Arc::new(BytecodeVerifierMetrics::new(registry)),
            execution_metrics: Arc::new(ExecutionMetrics::new(registry)),
        }
    }

    pub(crate) fn chain_identifier(&self) -> ChainIdentifier {
        self.chain_identifier
    }

    /// A new request's snapshot at the checkpoint of `height`, which reads through `client`, the
    /// request's BigTable client, within `limits`, with the context of the epoch of `height`. The
    /// request's transactions run in that context. See [`EpochContexts::get`] for its errors.
    pub(crate) async fn snapshot(
        &self,
        client: BigTableClient,
        height: ServedHeight,
        limits: ReadLimits,
    ) -> Result<(SnapshotStore, Arc<EpochContext>), RpcError> {
        let epoch = self.epochs.get(&client, height.epoch).await?;
        let store = SnapshotStore::new(client, height.checkpoint, self.packages.clone(), limits);
        Ok((store, epoch))
    }

    /// Simulate `transaction` against `snapshot` in `epoch`, which [`Self::snapshot`] returned
    /// with the snapshot, as a fullnode's `simulate_transaction` does. `snapshot` answers every
    /// read of the core and of the VM. No gas price is suggested.
    pub(crate) fn simulate_transaction(
        &self,
        snapshot: &BlockingSnapshot<'_>,
        epoch: &EpochContext,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> SuiResult<SimulateTransactionResult> {
        // The core leaves this refusal to its caller, as the fullnode refuses before it calls the
        // core. A system transaction skips the gas checks, and the adapter panics on a genesis
        // transaction outside epoch 0.
        if transaction.kind().is_system_tx() {
            return Err(SuiErrorKind::UnsupportedFeatureError {
                error: "simulate does not support system transactions".to_string(),
            }
            .into());
        }

        sui_core::transaction_simulation::simulate_transaction(
            transaction,
            checks,
            allow_mock_gas_coin,
            None,
            epoch.validity_check_context(),
            epoch.epoch(),
            epoch.start_timestamp_ms(),
            self.chain_identifier,
            &self.transaction_deny_config,
            &self.certificate_deny_set,
            snapshot,
            snapshot,
            snapshot,
            epoch.executor(),
            &BorrowedCoinReservationResolver::new(snapshot),
            snapshot,
            &self.verifier_signing_config,
            &self.bytecode_verifier_metrics,
            &self.execution_metrics,
        )
    }
}
