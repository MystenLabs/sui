// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The `TransactionDriver` that submits transactions to validators.
//!
//! kv-rpc has no local chain state to reconfigure from, so it learns each epoch's validators from
//! the epoch-start system state in BigTable's `epochs` table. [`start`] builds the driver for the
//! latest epoch row, and [`KvRpcReconfigObserver`] then moves it to the committee of each later
//! epoch whose row this replica's `epoch_start` pipeline has written. `ExecuteTransaction` submits
//! through [`SubmitTransaction`], which [`DriverSubmitter`] implements with the driver.
//!
//! `AuthorityAggregator` requires a `CommitteeStore`, but the driver never reads it: submitting a
//! transaction and waiting for its effects check no signature against a stored committee. The
//! store is a RocksDB database in a temporary directory that holds only the genesis committee,
//! which `CommitteeStore::new` requires.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use mysten_metrics::spawn_monitored_task;
use prometheus::Registry;
use sui_core::authority_aggregator::AuthorityAggregator;
use sui_core::authority_aggregator::ClientIdentitySource;
use sui_core::authority_client::NetworkAuthorityClient;
use sui_core::epoch::committee_store::CommitteeStore;
use sui_core::safe_client::SafeClientMetricsBase;
use sui_core::transaction_driver::AuthorityAggregatorUpdatable;
use sui_core::transaction_driver::QuorumTransactionResponse;
use sui_core::transaction_driver::ReconfigObserver;
use sui_core::transaction_driver::SubmitTransactionOptions;
use sui_core::transaction_driver::TransactionDriver;
use sui_core::transaction_driver::TransactionDriverError;
use sui_core::transaction_driver::TransactionDriverMetrics;
use sui_core::validator_client_monitor::ValidatorClientMetrics;
use sui_kvstore::BigTableClient;
use sui_kvstore::EpochData;
use sui_kvstore::tables::epochs;
use sui_protocol_config::Chain;
use sui_types::committee::Committee;
use sui_types::committee::EpochId;
use sui_types::error::ErrorCategory;
use sui_types::messages_grpc::SubmitTxRequest;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;
use sui_types::transaction::Transaction;
use sui_types::transaction_driver_types::TransactionSubmissionError;
use tempfile::TempDir;
use tokio::sync::watch;
use tracing::info;
use tracing::warn;

use crate::served_watermarks::Pipeline;
use crate::served_watermarks::ServedWatermarks;

/// How long [`KvRpcReconfigObserver`] waits to read an epoch's row again after a failed read.
const EPOCH_READ_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Start a driver for the validators of the latest epoch in `client`'s `epochs` table, which
/// follows each later epoch that `served` publishes. Its metrics are registered in `registry`.
/// It connects to validators with the TLS options of each epoch's protocol config on `chain`, as
/// a fullnode does.
///
/// The driver pings every validator in the background, and its background tasks own it, so it
/// keeps running after the returned handle is dropped.
pub(crate) async fn start(
    mut client: BigTableClient,
    served: watch::Receiver<Option<ServedWatermarks>>,
    chain: Chain,
    registry: &Registry,
) -> anyhow::Result<Arc<TransactionDriver<NetworkAuthorityClient>>> {
    let genesis = epoch_start_state(&mut client, 0).await?;
    let latest = latest_epoch_start_state(&mut client).await?;

    let (committee_store, committee_dir) = temp_committee_store(&genesis.get_sui_committee())?;
    let aggregator = AuthorityAggregator::new_from_epoch_start_state(
        &latest,
        &committee_store,
        SafeClientMetricsBase::new(registry),
        ClientIdentitySource::default(),
        Some(chain),
    );
    let observer = KvRpcReconfigObserver {
        client,
        served,
        retry_delay: EPOCH_READ_RETRY_DELAY,
        _committee_dir: committee_dir,
    };

    info!(
        epoch = latest.epoch(),
        "started the transaction driver with the latest epoch's committee"
    );
    Ok(TransactionDriver::new(
        Arc::new(aggregator),
        Arc::new(observer),
        Arc::new(TransactionDriverMetrics::new(registry)),
        None,
        Arc::new(ValidatorClientMetrics::new(registry)),
    ))
}

/// Submits a signed transaction to validators and waits for its certified effects.
#[async_trait::async_trait]
pub(crate) trait SubmitTransaction: Send + Sync {
    /// The certified effects of `transaction`, with its events and the objects it read and wrote,
    /// or the reason it did not reach finality.
    async fn submit(
        &self,
        transaction: Transaction,
    ) -> Result<QuorumTransactionResponse, TransactionSubmissionError>;
}

/// Submits with a [`TransactionDriver`], giving each transaction `finality_timeout` to reach
/// finality.
pub(crate) struct DriverSubmitter {
    pub(crate) driver: Arc<TransactionDriver<NetworkAuthorityClient>>,
    pub(crate) finality_timeout: Duration,
}

#[async_trait::async_trait]
impl SubmitTransaction for DriverSubmitter {
    async fn submit(
        &self,
        transaction: Transaction,
    ) -> Result<QuorumTransactionResponse, TransactionSubmissionError> {
        let driver = self.driver.clone();
        let finality_timeout = self.finality_timeout;
        // No client address is forwarded and no validator is excluded, as on a fullnode whose
        // gRPC handler executes a transaction.
        run_detached(async move {
            driver
                .drive_transaction(
                    SubmitTxRequest::new_transaction(transaction),
                    SubmitTransactionOptions::default(),
                    Some(finality_timeout),
                )
                .await
        })
        .await
    }
}

/// Run `drive` to completion on its own task, as a fullnode's orchestrator does, so that a caller
/// that stops waiting for it, as a handler does when its client disconnects or its deadline
/// passes, does not cancel the submission partway. A task that panics fails the submission as an
/// internal error, as on a fullnode.
async fn run_detached<T: Send + 'static>(
    drive: impl Future<Output = Result<T, TransactionDriverError>> + Send + 'static,
) -> Result<T, TransactionSubmissionError> {
    spawn_monitored_task!(drive)
        .await
        .map_err(|error| TransactionSubmissionError::TransactionFailed {
            category: ErrorCategory::Internal,
            details: error.to_string(),
        })?
        .map_err(TransactionSubmissionError::from)
}

/// A `CommitteeStore` that holds `genesis`, in a temporary directory that is removed when the
/// returned [`TempDir`] is dropped.
fn temp_committee_store(
    genesis: &Committee,
) -> anyhow::Result<(Arc<CommitteeStore>, Arc<TempDir>)> {
    let dir = tempfile::Builder::new()
        .prefix("sui-kv-rpc-committees-")
        .tempdir()
        .context("failed to create a temporary directory for the committee store")?;
    let store = CommitteeStore::new(dir.path().to_path_buf(), genesis, None);
    Ok((Arc::new(store), Arc::new(dir)))
}

/// Moves a driver to the committee of each epoch above the driver's that this replica's
/// `epoch_start` pipeline reaches.
///
/// The observer follows that pipeline's watermark, not the lowest served watermark, because the
/// pipeline writes the `epochs` row the committee comes from, and a pipeline that lags for
/// another reason must not hold the driver on the previous committee. A replica learns about a new
/// epoch only once the pipeline indexes the epoch's first checkpoint, and until then the driver
/// submits to the previous committee.
#[derive(Clone)]
pub(crate) struct KvRpcReconfigObserver {
    client: BigTableClient,
    served: watch::Receiver<Option<ServedWatermarks>>,
    retry_delay: Duration,
    /// Keeps the directory of the committee store that the driver's aggregators hold.
    _committee_dir: Arc<TempDir>,
}

#[async_trait::async_trait]
impl ReconfigObserver<NetworkAuthorityClient> for KvRpcReconfigObserver {
    fn clone_boxed(&self) -> Box<dyn ReconfigObserver<NetworkAuthorityClient> + Send + Sync> {
        Box::new(self.clone())
    }

    async fn run(
        &mut self,
        updatable: Arc<dyn AuthorityAggregatorUpdatable<NetworkAuthorityClient>>,
    ) {
        loop {
            let epoch = {
                let Ok(served) = self
                    .served
                    .wait_for(|served| {
                        served_epoch(served).is_some_and(|epoch| epoch > updatable.epoch())
                    })
                    .await
                else {
                    // The server that publishes the served epoch has shut down.
                    return;
                };
                served_epoch(&served).expect("wait_for returned a served epoch")
            };

            if let Err(error) = self.move_to_epoch(updatable.as_ref(), epoch).await {
                warn!(
                    epoch,
                    "failed to move the transaction driver to the epoch's committee, will retry: \
                     {error:#}"
                );
                tokio::time::sleep(self.retry_delay).await;
            }
        }
    }
}

impl KvRpcReconfigObserver {
    async fn move_to_epoch(
        &mut self,
        updatable: &dyn AuthorityAggregatorUpdatable<NetworkAuthorityClient>,
        epoch: EpochId,
    ) -> anyhow::Result<()> {
        let state = epoch_start_state(&mut self.client, epoch).await?;
        let current = updatable.authority_aggregator();
        updatable.update_authority_aggregator(Arc::new(
            current.recreate_with_new_epoch_start_state(&state),
        ));
        info!(
            epoch,
            "moved the transaction driver to the epoch's committee"
        );
        Ok(())
    }
}

/// The epoch of the `epoch_start` pipeline's watermark, `None` before the replica knows it.
fn served_epoch(served: &Option<ServedWatermarks>) -> Option<EpochId> {
    served
        .as_ref()
        .map(|served| served.watermark(&[Pipeline::EpochStart]).epoch)
}

/// The epoch-start system state in `epoch`'s `epochs` row.
async fn epoch_start_state(
    client: &mut BigTableClient,
    epoch: EpochId,
) -> anyhow::Result<EpochStartSystemState> {
    let row = client
        .get_epochs_filtered(&[epoch], Some(&[epochs::col::SYSTEM_STATE]))
        .await
        .with_context(|| format!("failed to read the epochs row of epoch {epoch}"))?
        .pop()
        .with_context(|| format!("the epochs table has no row for epoch {epoch}"))?;
    let state = row_start_state(row)
        .with_context(|| format!("the epochs row of epoch {epoch} has no system state"))?;
    anyhow::ensure!(
        state.epoch() == epoch,
        "the epochs row of epoch {epoch} holds the system state of epoch {}",
        state.epoch()
    );
    Ok(state)
}

/// The epoch-start system state in the `epochs` table's last row.
async fn latest_epoch_start_state(
    client: &mut BigTableClient,
) -> anyhow::Result<EpochStartSystemState> {
    let row = client
        .get_latest_epoch_filtered(Some(&[epochs::col::SYSTEM_STATE]))
        .await
        .context("failed to read the latest epochs row")?
        .context("the epochs table has no rows")?;
    row_start_state(row).context("the latest epochs row has no system state")
}

fn row_start_state(row: EpochData) -> Option<EpochStartSystemState> {
    Some(row.system_state?.into_epoch_start_state())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::num::NonZeroUsize;
    use std::sync::Mutex;

    use sui_kvstore::BitmapSchema;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_swarm_config::network_config_builder::ConfigBuilder;
    use sui_types::sui_system_state::SuiSystemState;
    use tokio::time::timeout;

    use super::*;
    use crate::AlphaFeatures;
    use crate::served_watermarks::ServedPipelines;
    use crate::served_watermarks::testing::served_watermarks;

    const WAIT: Duration = Duration::from_secs(10);

    /// Long enough for the observer, if it reacted to a published epoch, to read its row.
    const QUIET_PERIOD: Duration = Duration::from_millis(300);

    /// The genesis system state of a two-validator network.
    pub(crate) fn genesis_system_state() -> SuiSystemState {
        ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(2).unwrap())
            .build()
            .genesis
            .sui_system_object()
    }

    /// `genesis` as the system state at the start of `epoch`.
    pub(crate) fn system_state_at(genesis: &SuiSystemState, epoch: EpochId) -> SuiSystemState {
        system_state_running(genesis, epoch, genesis.protocol_version())
    }

    /// `genesis` as the system state at the start of `epoch`, which runs `protocol_version`.
    pub(crate) fn system_state_running(
        genesis: &SuiSystemState,
        epoch: EpochId,
        protocol_version: u64,
    ) -> SuiSystemState {
        let mut state = genesis.clone();
        match &mut state {
            SuiSystemState::V1(inner) => {
                inner.epoch = epoch;
                inner.protocol_version = protocol_version;
            }
            SuiSystemState::V2(inner) => {
                inner.epoch = epoch;
                inner.protocol_version = protocol_version;
            }
            #[cfg(msim)]
            _ => unreachable!("genesis builds a V1 or V2 system state"),
        }
        state
    }

    /// Write the `epochs` row of `epoch`, holding `state` and the protocol version and reference
    /// gas price that `state` records.
    pub(crate) async fn insert_epoch(
        mock: &MockBigtableServer,
        epoch: EpochId,
        state: &SuiSystemState,
    ) {
        mock.insert_row(
            epochs::NAME,
            epochs::encode_key(epoch),
            epochs::encode_start(
                epoch,
                state.protocol_version(),
                0,
                0,
                state.reference_gas_price(),
                state,
            )
            .unwrap(),
        )
        .await;
    }

    /// Write the `epochs` row of each `(epoch, protocol_version)` of `rows`, whose system state
    /// has the reference gas price and the two-validator committee of [`genesis_system_state`].
    pub(crate) async fn insert_epochs(mock: &MockBigtableServer, rows: &[(EpochId, u64)]) {
        let genesis = genesis_system_state();
        for (epoch, protocol_version) in rows {
            let state = system_state_running(&genesis, *epoch, *protocol_version);
            insert_epoch(mock, *epoch, &state).await;
        }
    }

    async fn client(mock: &MockBigtableServer) -> (BigTableClient, tokio::task::JoinHandle<()>) {
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let client = BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");
        (client, server)
    }

    /// Every served pipeline at checkpoint `epoch * 10`, which `served_watermarks` puts in
    /// `epoch`.
    fn served_at_epoch(epoch: EpochId) -> Option<ServedWatermarks> {
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        Some(served_watermarks(&served, |_| epoch * 10))
    }

    /// Reads of the `epochs` table the mock has served.
    async fn epoch_reads(mock: &MockBigtableServer) -> usize {
        mock.read_rows_calls()
            .await
            .iter()
            .filter(|call| call.table == epochs::NAME)
            .count()
    }

    /// An updatable aggregator that records the epoch of every aggregator it is moved to.
    struct Recorder {
        aggregator: Mutex<Arc<AuthorityAggregator<NetworkAuthorityClient>>>,
        moves: watch::Sender<Vec<EpochId>>,
    }

    impl AuthorityAggregatorUpdatable<NetworkAuthorityClient> for Recorder {
        fn epoch(&self) -> EpochId {
            self.aggregator.lock().unwrap().committee.epoch
        }

        fn authority_aggregator(&self) -> Arc<AuthorityAggregator<NetworkAuthorityClient>> {
            self.aggregator.lock().unwrap().clone()
        }

        fn update_authority_aggregator(
            &self,
            new_authorities: Arc<AuthorityAggregator<NetworkAuthorityClient>>,
        ) {
            let epoch = new_authorities.committee.epoch;
            *self.aggregator.lock().unwrap() = new_authorities;
            self.moves.send_modify(|moves| moves.push(epoch));
        }
    }

    /// An observer of `served` reading `client`, run against a [`Recorder`] at epoch 1 of the
    /// network `genesis` starts.
    fn run_observer(
        client: BigTableClient,
        served: watch::Receiver<Option<ServedWatermarks>>,
        genesis: &SuiSystemState,
    ) -> Arc<Recorder> {
        let (committee_store, committee_dir) =
            temp_committee_store(&genesis.clone().into_epoch_start_state().get_sui_committee())
                .unwrap();
        let epoch_1 = system_state_at(genesis, 1).into_epoch_start_state();
        let recorder = Arc::new(Recorder {
            aggregator: Mutex::new(Arc::new(AuthorityAggregator::new_from_epoch_start_state(
                &epoch_1,
                &committee_store,
                SafeClientMetricsBase::new(&Registry::new()),
                ClientIdentitySource::default(),
                None,
            ))),
            moves: watch::Sender::new(vec![]),
        });
        let mut observer = KvRpcReconfigObserver {
            client,
            served,
            retry_delay: Duration::from_millis(10),
            _committee_dir: committee_dir,
        };
        let updatable = recorder.clone();
        tokio::spawn(async move { observer.run(updatable).await });
        recorder
    }

    async fn wait_for_moves(recorder: &Recorder, expected: &[EpochId]) {
        timeout(
            WAIT,
            recorder
                .moves
                .subscribe()
                .wait_for(|moves| moves == expected),
        )
        .await
        .unwrap_or_else(|_| {
            panic!(
                "moves never reached {expected:?}, are {:?}",
                *recorder.moves.borrow()
            )
        })
        .unwrap();
    }

    /// The observer moves the driver to each served epoch above the driver's, and ignores a served
    /// epoch at or below the driver's.
    #[tokio::test]
    async fn moves_to_each_later_served_epoch_and_ignores_earlier_ones() {
        let genesis = genesis_system_state();
        let mock = MockBigtableServer::new();
        let (client, _mock_server) = client(&mock).await;
        for epoch in 1..=3 {
            insert_epoch(&mock, epoch, &system_state_at(&genesis, epoch)).await;
        }
        let served = watch::Sender::new(served_at_epoch(1));
        let recorder = run_observer(client, served.subscribe(), &genesis);

        served.send_replace(served_at_epoch(2));
        wait_for_moves(&recorder, &[2]).await;

        // Neither the driver's epoch nor an earlier one reads a row or moves the driver.
        mock.clear_read_rows_calls().await;
        for epoch in [2, 1] {
            served.send_replace(served_at_epoch(epoch));
            tokio::time::sleep(QUIET_PERIOD).await;
        }
        assert_eq!(epoch_reads(&mock).await, 0);
        assert_eq!(*recorder.moves.borrow(), [2]);

        served.send_replace(served_at_epoch(3));
        wait_for_moves(&recorder, &[2, 3]).await;
    }

    /// The observer follows the `epoch_start` pipeline: another pipeline that lags behind the new
    /// epoch does not hold the driver back, and one that leads it does not move the driver to an
    /// epoch whose row the pipeline has not written.
    #[tokio::test]
    async fn follows_the_epoch_start_pipeline() {
        let genesis = genesis_system_state();
        let mock = MockBigtableServer::new();
        let (client, _mock_server) = client(&mock).await;
        for epoch in 1..=3 {
            insert_epoch(&mock, epoch, &system_state_at(&genesis, epoch)).await;
        }
        // `served_watermarks` puts checkpoint `epoch * 10` in `epoch`.
        let served_with = |epoch_start: EpochId, others: EpochId| {
            let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
            Some(served_watermarks(&served, |pipeline| {
                if pipeline == Pipeline::EpochStart {
                    epoch_start * 10
                } else {
                    others * 10
                }
            }))
        };
        let served = watch::Sender::new(served_with(1, 1));
        let recorder = run_observer(client, served.subscribe(), &genesis);

        served.send_replace(served_with(2, 1));
        wait_for_moves(&recorder, &[2]).await;

        served.send_replace(served_with(2, 3));
        tokio::time::sleep(QUIET_PERIOD).await;
        assert_eq!(*recorder.moves.borrow(), [2]);

        served.send_replace(served_with(3, 3));
        wait_for_moves(&recorder, &[2, 3]).await;
    }

    /// A drive keeps running after its caller stops waiting for it, as when a client disconnects.
    #[tokio::test]
    async fn a_drive_outlives_its_caller() {
        let (started, drive_started) = tokio::sync::oneshot::channel::<()>();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let caller = tokio::spawn(run_detached(async move {
            started.send(()).unwrap();
            released.await.unwrap();
            finish.send(()).unwrap();
            Ok::<_, TransactionDriverError>(())
        }));

        timeout(WAIT, drive_started)
            .await
            .expect("the drive never started")
            .unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        // The drive was dropped with its caller if this send finds no receiver.
        let _ = release.send(());
        timeout(WAIT, finished)
            .await
            .expect("the drive never finished")
            .expect("the drive was cancelled with its caller");
    }

    /// A served epoch whose row cannot be read leaves the driver where it is, and the observer
    /// reads the row again until it can move the driver.
    #[tokio::test]
    async fn retries_an_epoch_whose_row_is_missing() {
        let genesis = genesis_system_state();
        let mock = MockBigtableServer::new();
        let (client, _mock_server) = client(&mock).await;
        let served = watch::Sender::new(served_at_epoch(1));
        let recorder = run_observer(client, served.subscribe(), &genesis);

        served.send_replace(served_at_epoch(2));
        timeout(WAIT, async {
            while epoch_reads(&mock).await < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the observer never read the missing row again");
        assert!(recorder.moves.borrow().is_empty());

        insert_epoch(&mock, 2, &system_state_at(&genesis, 2)).await;
        wait_for_moves(&recorder, &[2]).await;
    }

    /// A row whose system state belongs to another epoch is refused rather than used.
    #[tokio::test]
    async fn refuses_a_row_holding_another_epochs_state() {
        let genesis = genesis_system_state();
        let mock = MockBigtableServer::new();
        let (mut client, _mock_server) = client(&mock).await;
        insert_epoch(&mock, 2, &system_state_at(&genesis, 3)).await;

        let error = epoch_start_state(&mut client, 2).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("holds the system state of epoch 3"),
            "{error:#}"
        );
    }

    /// The driver starts with the latest epoch's committee.
    #[tokio::test]
    async fn starts_with_the_latest_epochs_committee() {
        let genesis = genesis_system_state();
        let mock = MockBigtableServer::new();
        let (client, _mock_server) = client(&mock).await;
        for epoch in 0..=4 {
            insert_epoch(&mock, epoch, &system_state_at(&genesis, epoch)).await;
        }
        let served = watch::Sender::new(served_at_epoch(4));

        let driver = start(client, served.subscribe(), Chain::Unknown, &Registry::new())
            .await
            .unwrap();

        assert_eq!(driver.epoch(), 4);
        assert_eq!(driver.authority_aggregator().load().committee.epoch, 4);
    }

    /// Startup fails with an error that names the missing row when the `epochs` table has no
    /// genesis row, and starts at epoch 0 when that is the only row.
    #[tokio::test]
    async fn start_fails_without_epoch_rows() {
        let genesis = genesis_system_state();
        let mock = MockBigtableServer::new();
        let (client, _mock_server) = client(&mock).await;
        let served = watch::Sender::new(None);

        let error = start(
            client.clone(),
            served.subscribe(),
            Chain::Unknown,
            &Registry::new(),
        )
        .await
        .map(|_| ())
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the epochs table has no row for epoch 0"),
            "{error:#}"
        );

        insert_epoch(&mock, 0, &system_state_at(&genesis, 0)).await;
        let driver = start(client, served.subscribe(), Chain::Unknown, &Registry::new())
            .await
            .unwrap();
        assert_eq!(driver.epoch(), 0);
    }
}
