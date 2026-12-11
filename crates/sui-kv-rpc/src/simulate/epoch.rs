// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The rules that simulations in an epoch run under, and the executor that runs them.
//!
//! A request is simulated in the epoch of its checkpoint C. The rules come from the system state
//! in that epoch's `epochs` row, as a fullnode's come from its epoch store: the protocol config of
//! the epoch's protocol version, the reference gas price, the epoch's start timestamp, and the
//! size of the committee.
//!
//! Each epoch has its own executor, as each of a fullnode's epoch stores has its own simulation
//! executor. The executor's Move VM caches every package it loads, keyed by storage ID, until the
//! executor is dropped, and it looks in that cache before it asks the request's snapshot. The
//! cache has no bound, as on a fullnode, so it holds every package that the epoch's requests load.
//!
//! Requests at different checkpoints of an epoch share the executor. A user package never changes
//! at its storage ID, and a request at C never reaches a package that a request at a later
//! checkpoint loaded and that did not exist at C. A request reaches a package in one of these
//! ways:
//!
//! - The transaction names it as a call target, a type argument, or a publish or upgrade
//!   dependency. The input loader reads each of these from the snapshot and refuses the
//!   transaction if one did not exist at C.
//! - The linkage table of such a package names it, so it was published before that package.
//! - The type of an object that existed at C names it.
//! - The type of a `FundsWithdrawal` input names it. The loader does not read these types, but a
//!   withdrawal's amount must be above zero, and the amount check refuses it unless a balance of
//!   its type existed at C.
//!
//! A system package keeps its storage ID when an epoch change upgrades it, so an executor serves
//! one epoch only. The epoch-change transaction writes the next epoch's system packages in the
//! epoch's last checkpoint, so around that checkpoint the executor can mix versions:
//!
//! - A request at the last checkpoint can run a system package that the executor loaded earlier
//!   in the epoch, while its snapshot answers the package's next version. A fullnode that
//!   simulates between executing that checkpoint and reconfiguring does the same.
//! - A request at an earlier checkpoint can run the next version of a system package that a
//!   request at the last checkpoint loaded first. A fullnode's reads never move back, so it does
//!   not do this.

use std::sync::Arc;
use std::sync::Mutex;

use sui_execution::Executor;
use sui_protocol_config::ProtocolConfig;
use sui_rpc_api::RpcError;
use sui_types::committee::EpochId;
use sui_types::digests::ChainIdentifier;
use sui_types::messages_checkpoint::CheckpointTimestamp;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;
use sui_types::transaction::TxValidityCheckContext;

use crate::bigtable_client::BigTableClient;
use crate::epoch_start::epoch_start_state;

/// The rules of one epoch, and the executor that simulates transactions in it.
pub(crate) struct EpochContext {
    chain_identifier: ChainIdentifier,
    epoch: EpochId,
    protocol_config: ProtocolConfig,
    reference_gas_price: u64,
    committee_size: u32,
    start_timestamp_ms: CheckpointTimestamp,
    executor: Arc<dyn Executor + Send + Sync>,
}

/// The epoch contexts of one chain. Only the newest epoch's context is cached.
pub(crate) struct EpochContexts {
    chain_identifier: ChainIdentifier,
    /// The context of the newest epoch a request has been simulated in. A request in an older
    /// epoch builds its own context rather than replace this one.
    latest: Mutex<Option<Arc<EpochContext>>>,
}

impl EpochContext {
    pub(crate) fn epoch(&self) -> EpochId {
        self.epoch
    }

    pub(crate) fn protocol_config(&self) -> &ProtocolConfig {
        &self.protocol_config
    }

    pub(crate) fn reference_gas_price(&self) -> u64 {
        self.reference_gas_price
    }

    pub(crate) fn start_timestamp_ms(&self) -> CheckpointTimestamp {
        self.start_timestamp_ms
    }

    pub(crate) fn executor(&self) -> &(dyn Executor + Send + Sync) {
        self.executor.as_ref()
    }

    /// The context of the validity checks of a transaction simulated in this epoch.
    pub(crate) fn validity_check_context(&self) -> TxValidityCheckContext<'_> {
        TxValidityCheckContext {
            config: &self.protocol_config,
            epoch: self.epoch,
            chain_identifier: self.chain_identifier,
            reference_gas_price: self.reference_gas_price,
            committee_size: self.committee_size,
        }
    }
}

impl EpochContexts {
    pub(crate) fn new(chain_identifier: ChainIdentifier) -> Self {
        Self {
            chain_identifier,
            latest: Mutex::new(None),
        }
    }

    /// The context of `epoch`: the cached one when `epoch` is the newest epoch a request has been
    /// simulated in, and otherwise one built from the system state in `epoch`'s `epochs` row.
    /// `Unavailable` if this binary does not support the epoch's protocol version, and `Internal`
    /// if the row has no system state of `epoch`.
    pub(crate) async fn get(
        &self,
        client: &BigTableClient,
        epoch: EpochId,
    ) -> Result<Arc<EpochContext>, RpcError> {
        if let Some(context) = self.cached(epoch) {
            return Ok(context);
        }

        let start_state = epoch_start_state(client, epoch).await?;
        let version = start_state.protocol_version();
        let protocol_config =
            ProtocolConfig::get_for_version_if_supported(version, self.chain_identifier.chain())
                .ok_or_else(|| {
                    RpcError::new(
                        tonic::Code::Unavailable,
                        format!(
                            "this replica does not support protocol version {}, which epoch \
                             {epoch} runs",
                            version.as_u64()
                        ),
                    )
                })?;
        // The executor of a fullnode's epoch store is silent too: a simulated transaction's Move
        // debug output goes nowhere.
        let silent = true;
        let executor = sui_execution::executor(&protocol_config, silent).map_err(|error| {
            RpcError::new(
                tonic::Code::Internal,
                format!(
                    "failed to build the executor of protocol version {}: {error}",
                    version.as_u64()
                ),
            )
        })?;
        let context = Arc::new(EpochContext {
            chain_identifier: self.chain_identifier,
            epoch,
            protocol_config,
            reference_gas_price: start_state.reference_gas_price(),
            committee_size: start_state.get_sui_committee().num_members() as u32,
            start_timestamp_ms: start_state.epoch_start_timestamp_ms(),
            executor,
        });

        let mut latest = self.latest.lock().expect("epoch contexts lock poisoned");
        match latest.as_ref() {
            // Another request built this epoch's context first: share its executor's caches.
            Some(cached) if cached.epoch == epoch => Ok(cached.clone()),
            Some(cached) if cached.epoch > epoch => Ok(context),
            _ => {
                *latest = Some(context.clone());
                Ok(context)
            }
        }
    }

    fn cached(&self, epoch: EpochId) -> Option<Arc<EpochContext>> {
        self.latest
            .lock()
            .expect("epoch contexts lock poisoned")
            .as_ref()
            .filter(|context| context.epoch == epoch)
            .cloned()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use sui_kvstore::tables::epochs;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_protocol_config::ProtocolVersion;
    use sui_types::sui_system_state::SuiSystemState;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::bigtable_client::Metrics;
    use crate::transaction_driver::tests::genesis_system_state;
    use crate::transaction_driver::tests::insert_epoch;
    use crate::transaction_driver::tests::insert_epochs;
    use crate::transaction_driver::tests::system_state_running;

    const MAX: u64 = ProtocolVersion::MAX.as_u64();

    /// A protocol version this binary does not support, in simtests too, which allow one version
    /// above [`MAX`].
    const UNSUPPORTED: u64 = ProtocolVersion::MAX_ALLOWED.as_u64() + 1;

    async fn client(mock: &MockBigtableServer) -> (BigTableClient, JoinHandle<()>) {
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .expect("connect to mock BigTable");
        let client = BigTableClient::new(inner, 8, Metrics::for_testing().0, "Test");
        (client, server)
    }

    fn contexts() -> EpochContexts {
        EpochContexts::new(ChainIdentifier::default())
    }

    /// `state`, with `reference_gas_price`, in an epoch that started at `start_timestamp_ms`.
    pub(in crate::simulate) fn with_rules(
        mut state: SuiSystemState,
        reference_gas_price: u64,
        start_timestamp_ms: u64,
    ) -> SuiSystemState {
        match &mut state {
            SuiSystemState::V1(inner) => {
                inner.reference_gas_price = reference_gas_price;
                inner.epoch_start_timestamp_ms = start_timestamp_ms;
            }
            SuiSystemState::V2(inner) => {
                inner.reference_gas_price = reference_gas_price;
                inner.epoch_start_timestamp_ms = start_timestamp_ms;
            }
            #[cfg(msim)]
            _ => unreachable!("genesis builds a V1 or V2 system state"),
        }
        state
    }

    async fn epoch_reads(mock: &MockBigtableServer) -> usize {
        mock.read_rows_calls()
            .await
            .iter()
            .filter(|call| call.table == epochs::NAME)
            .count()
    }

    /// A context holds the rules in its epoch's system state.
    #[tokio::test]
    async fn builds_the_context_from_the_epochs_system_state() {
        let mock = MockBigtableServer::new();
        let state = with_rules(
            system_state_running(&genesis_system_state(), 3, MAX),
            1_234,
            5_678,
        );
        insert_epoch(&mock, 3, &state).await;
        let (client, _server) = client(&mock).await;
        let chain_identifier = ChainIdentifier::default();

        let context = EpochContexts::new(chain_identifier)
            .get(&client, 3)
            .await
            .unwrap();
        assert_eq!(context.epoch(), 3);
        assert_eq!(context.protocol_config().version, ProtocolVersion::MAX);
        assert_eq!(context.reference_gas_price(), 1_234);
        assert_eq!(context.start_timestamp_ms(), 5_678);

        let validity = context.validity_check_context();
        assert_eq!(validity.config.version, ProtocolVersion::MAX);
        assert_eq!(validity.epoch, 3);
        assert_eq!(validity.chain_identifier, chain_identifier);
        assert_eq!(validity.reference_gas_price, 1_234);
        assert_eq!(validity.committee_size, 2);
    }

    /// Requests in the newest epoch seen share its context and executor, and a request in an
    /// older epoch builds its own without replacing them.
    #[tokio::test]
    async fn reads_each_epochs_system_state_once_while_it_is_the_newest() {
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, MAX), (2, MAX)]).await;
        let (client, _server) = client(&mock).await;
        let contexts = contexts();

        let first = contexts.get(&client, 1).await.unwrap();
        assert_eq!(epoch_reads(&mock).await, 1);
        let again = contexts.get(&client, 1).await.unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(epoch_reads(&mock).await, 1);

        let newer = contexts.get(&client, 2).await.unwrap();
        assert_eq!(newer.epoch(), 2);
        assert_eq!(epoch_reads(&mock).await, 2);

        let older = contexts.get(&client, 1).await.unwrap();
        assert_eq!(older.epoch(), 1);
        assert!(!Arc::ptr_eq(&first.executor, &older.executor));
        assert_eq!(epoch_reads(&mock).await, 3);

        let newer_again = contexts.get(&client, 2).await.unwrap();
        assert!(Arc::ptr_eq(&newer, &newer_again));
        assert_eq!(epoch_reads(&mock).await, 3);
    }

    /// Requests that start in a new epoch together share the context that is cached first.
    #[tokio::test]
    async fn concurrent_requests_in_a_new_epoch_share_one_executor() {
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, MAX)]).await;
        let (client, _server) = client(&mock).await;
        let contexts = contexts();

        let (a, b) = tokio::join!(contexts.get(&client, 1), contexts.get(&client, 1));
        // Both requests missed the cache, so each read the row.
        assert_eq!(epoch_reads(&mock).await, 2);
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Arc::ptr_eq(&a.executor, &b.executor));
        let cached = contexts.get(&client, 1).await.unwrap();
        assert!(Arc::ptr_eq(&a, &cached));
    }

    /// The context needs the epoch's own system state. A protocol version this binary does not
    /// support is `Unavailable`, because a newer release can serve it.
    #[tokio::test]
    async fn refuses_an_epoch_without_a_system_state_this_binary_supports() {
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(2, UNSUPPORTED)]).await;
        insert_epoch(
            &mock,
            3,
            &system_state_running(&genesis_system_state(), 4, MAX),
        )
        .await;
        let (client, _server) = client(&mock).await;
        let contexts = contexts();

        for (epoch, code, message) in [
            (
                1,
                tonic::Code::Internal,
                "epoch 1 has no system state".to_owned(),
            ),
            (
                2,
                tonic::Code::Unavailable,
                format!(
                    "this replica does not support protocol version {UNSUPPORTED}, which epoch \
                     2 runs"
                ),
            ),
            (
                3,
                tonic::Code::Internal,
                "the epochs row of epoch 3 holds the system state of epoch 4".to_owned(),
            ),
        ] {
            let Err(error) = contexts.get(&client, epoch).await else {
                panic!("built a context for epoch {epoch}");
            };
            let status = tonic::Status::from(error);
            assert_eq!(status.code(), code, "{status:?}");
            assert_eq!(status.message(), message);
        }
    }
}
