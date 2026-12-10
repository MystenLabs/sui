// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of simulations against a snapshot of a genesis chain in a mock BigTable.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use move_binary_format::file_format::Visibility;
use move_binary_format::file_format::basic_test_module;
use move_core_types::account_address::AccountAddress;
use prometheus::Registry;
use sui_kvstore::testing::MockBigtableServer;
use sui_protocol_config::ProtocolConfig;
use sui_rpc_api::RpcError;
use sui_swarm_config::network_config_builder::ConfigBuilder;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::KeypairTraits;
use sui_types::digests::ChainIdentifier;
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::error::SuiErrorKind;
use sui_types::error::SuiResult;
use sui_types::error::UserInputError;
use sui_types::object::Object;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::transaction::GenesisTransaction;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionKind;
use sui_types::transaction_executor::SimulateTransactionResult;
use sui_types::transaction_executor::TransactionChecks;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::epoch::tests::with_rules;
use super::simulator::Simulator;
use super::snapshot::ReadLimits;
use super::snapshot_tests::insert_live;
use crate::bigtable_client::BigTableClient;
use crate::bigtable_client::Metrics;
use crate::served_height::ServedHeight;
use crate::transaction_driver::tests::insert_epoch;
use crate::transaction_driver::tests::system_state_running;

/// The epoch of every checkpoint of the fixture, which differs from genesis's.
const EPOCH: u64 = 3;

/// The reference gas price in the `epochs` row of [`EPOCH`], which differs from genesis's.
const REFERENCE_GAS_PRICE: u64 = 1_234;

/// The start timestamp in the `epochs` row of [`EPOCH`], which differs from genesis's.
const START_TIMESTAMP_MS: u64 = 5_678;

/// The checkpoint that published [`Fixture::package`].
const PUBLISHED_AT: u64 = 2;

const GAS_BUDGET: u64 = 50_000_000;

/// A genesis chain of two validators in a mock BigTable, whose checkpoints are all in [`EPOCH`]:
/// every genesis object, live at the end of checkpoint 0, a package published in checkpoint
/// [`PUBLISHED_AT`], and the `epochs` row of [`EPOCH`]. The row's system state carries
/// [`REFERENCE_GAS_PRICE`] and [`START_TIMESTAMP_MS`], while the system state object keeps
/// genesis's values, so that a simulation that sees them saw the epoch context.
struct Fixture {
    server: JoinHandle<()>,
    client: BigTableClient,
    simulator: Arc<Simulator>,
    objects: Vec<Object>,
    sender: SuiAddress,
    package: ObjectID,
}

impl Fixture {
    async fn new() -> Self {
        let network = ConfigBuilder::new_with_temp_dir()
            .committee_size(NonZeroUsize::new(2).unwrap())
            .build();
        let mock = MockBigtableServer::new();
        for object in network.genesis.objects() {
            insert_live(&mock, 0, object).await;
        }
        let package = callable_package(ObjectID::random());
        insert_live(&mock, PUBLISHED_AT, &package).await;
        let genesis_state = network.genesis.sui_system_object();
        let state = with_rules(
            system_state_running(&genesis_state, EPOCH, genesis_state.protocol_version()),
            REFERENCE_GAS_PRICE,
            START_TIMESTAMP_MS,
        );
        insert_epoch(&mock, EPOCH, &state).await;

        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .expect("connect to mock BigTable");
        let client = BigTableClient::new(inner, 8, Metrics::for_testing().0, "Test");
        let chain_identifier = ChainIdentifier::from(*network.genesis.checkpoint().digest());
        Self {
            server,
            client,
            simulator: Arc::new(Simulator::new(chain_identifier, 1 << 26, &Registry::new())),
            objects: network.genesis.objects().to_vec(),
            sender: network.account_keys[0].public().into(),
            package: package.id(),
        }
    }

    /// A gas coin that the sender owns at genesis.
    fn gas_coin(&self) -> &Object {
        self.objects
            .iter()
            .find(|object| object.is_gas_coin() && object.owner == Owner::AddressOwner(self.sender))
            .expect("the sender owns a gas coin")
    }

    /// Simulate `transaction` against a new request's snapshot at checkpoint 0.
    async fn simulate(
        &self,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> Result<SuiResult<SimulateTransactionResult>, RpcError> {
        self.simulate_at(0, transaction, checks, allow_mock_gas_coin)
            .await
    }

    /// Simulate `transaction` against a new request's snapshot at `checkpoint`.
    async fn simulate_at(
        &self,
        checkpoint: u64,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> Result<SuiResult<SimulateTransactionResult>, RpcError> {
        let (snapshot, epoch) = self
            .simulator
            .snapshot(
                self.client.clone(),
                ServedHeight {
                    checkpoint,
                    epoch: EPOCH,
                },
                ReadLimits {
                    read_timeout: Duration::from_secs(10),
                    deadline: Instant::now() + Duration::from_secs(60),
                },
            )
            .await?;
        let simulator = self.simulator.clone();
        snapshot
            .run_blocking(move |snapshot| {
                simulator.simulate_transaction(
                    snapshot,
                    &epoch,
                    transaction,
                    checks,
                    allow_mock_gas_coin,
                )
            })
            .await
    }

    /// A dev-inspect transaction with a mock gas coin that calls `DUMMY::foo` in the fixture's
    /// package.
    fn call_package(&self) -> TransactionData {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .move_call(
                self.package,
                "DUMMY".parse().unwrap(),
                "foo".parse().unwrap(),
                vec![],
                vec![],
            )
            .unwrap();
        TransactionData::new_programmable(
            self.sender,
            vec![],
            builder.finish(),
            GAS_BUDGET,
            REFERENCE_GAS_PRICE,
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A package at `id` whose module `DUMMY` has a public function `foo` that takes and returns
/// nothing.
fn callable_package(id: ObjectID) -> Object {
    let mut module = basic_test_module();
    module.address_identifiers[0] = AccountAddress::from(id);
    module.function_defs[0].visibility = Visibility::Public;
    Object::new_package(
        &[module],
        TransactionDigest::genesis_marker(),
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        [],
    )
    .expect("build the package")
}

/// A transfer of part of a gas coin executes against the snapshot, with the gas coin and the
/// system objects read from BigTable.
#[tokio::test]
async fn simulates_a_transfer() {
    let fixture = Fixture::new().await;
    let gas = fixture.gas_coin().compute_object_reference();
    let recipient = SuiAddress::random_for_testing_only();
    let transaction = TransactionData::new_transfer_sui(
        recipient,
        fixture.sender,
        Some(1_000),
        gas,
        GAS_BUDGET,
        REFERENCE_GAS_PRICE,
    );

    let result = fixture
        .simulate(transaction, TransactionChecks::Enabled, false)
        .await
        .expect("no read failed")
        .expect("the transaction passes its checks");

    let effects = &result.effects;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    assert_eq!(effects.executed_epoch(), EPOCH);
    assert_eq!(effects.gas_object().expect("a gas object").0.0, gas.0);
    let created = effects.created();
    assert_eq!(created.len(), 1, "{created:?}");
    assert_eq!(created[0].1, Owner::AddressOwner(recipient));
    assert_eq!(result.mock_gas_id, None);
}

/// The input checks use the epoch context's reference gas price.
#[tokio::test]
async fn refuses_a_gas_price_below_the_epochs_reference_gas_price() {
    let fixture = Fixture::new().await;
    let transaction = TransactionData::new_transfer_sui(
        SuiAddress::random_for_testing_only(),
        fixture.sender,
        Some(1_000),
        fixture.gas_coin().compute_object_reference(),
        GAS_BUDGET,
        REFERENCE_GAS_PRICE - 1,
    );

    let error = fixture
        .simulate(transaction, TransactionChecks::Enabled, false)
        .await
        .expect("no read failed")
        .expect_err("the gas price is below the reference gas price");
    match error.into_inner() {
        SuiErrorKind::UserInputError {
            error:
                UserInputError::GasPriceUnderRGP {
                    gas_price,
                    reference_gas_price,
                },
        } => {
            assert_eq!(gas_price, REFERENCE_GAS_PRICE - 1);
            assert_eq!(reference_gas_price, REFERENCE_GAS_PRICE);
        }
        error => panic!("unexpected error: {error:?}"),
    }
}

/// A dev-inspect call with a mock gas coin runs in the epoch context: its epoch, its start
/// timestamp, and its reference gas price.
#[tokio::test]
async fn dev_inspect_runs_in_the_epoch_context() {
    let fixture = Fixture::new().await;
    let mut builder = ProgrammableTransactionBuilder::new();
    for function in ["epoch", "epoch_timestamp_ms", "reference_gas_price"] {
        builder
            .move_call(
                SUI_FRAMEWORK_PACKAGE_ID,
                "tx_context".parse().unwrap(),
                function.parse().unwrap(),
                vec![],
                vec![],
            )
            .unwrap();
    }
    let transaction = TransactionData::new_programmable(
        fixture.sender,
        vec![],
        builder.finish(),
        GAS_BUDGET,
        REFERENCE_GAS_PRICE,
    );

    let result = fixture
        .simulate(transaction, TransactionChecks::Disabled, true)
        .await
        .expect("no read failed")
        .expect("dev-inspect runs the transaction");

    assert!(
        result.effects.status().is_ok(),
        "{:?}",
        result.effects.status()
    );
    assert!(result.mock_gas_id.is_some());
    let returned: Vec<u64> = result
        .execution_result
        .expect("the calls succeed")
        .into_iter()
        .map(|(_, return_values)| {
            let [(bytes, _)] = &return_values[..] else {
                panic!("one return value: {return_values:?}");
            };
            bcs::from_bytes(bytes).unwrap()
        })
        .collect();
    assert_eq!(returned, [EPOCH, START_TIMESTAMP_MS, REFERENCE_GAS_PRICE]);
}

/// System transactions are refused before the core runs, with or without checks, as a fullnode
/// refuses them.
#[tokio::test]
async fn refuses_system_transactions() {
    let fixture = Fixture::new().await;
    for checks in [TransactionChecks::Enabled, TransactionChecks::Disabled] {
        let transaction = TransactionData::new(
            TransactionKind::Genesis(GenesisTransaction { objects: vec![] }),
            fixture.sender,
            fixture.gas_coin().compute_object_reference(),
            GAS_BUDGET,
            REFERENCE_GAS_PRICE,
        );

        let error = fixture
            .simulate(transaction, checks, false)
            .await
            .expect("no read failed")
            .expect_err("a system transaction is refused");
        match error.into_inner() {
            SuiErrorKind::UnsupportedFeatureError { error } => {
                assert_eq!(error, "simulate does not support system transactions");
            }
            error => panic!("unexpected error with {checks:?}: {error:?}"),
        }
    }
}

/// A package that the epoch's executor loaded for a request at a later checkpoint stays out of
/// reach of a request at a checkpoint before the package was published.
#[tokio::test]
async fn a_package_loaded_at_a_later_checkpoint_is_not_found_before_it() {
    let fixture = Fixture::new().await;

    let result = fixture
        .simulate_at(
            PUBLISHED_AT,
            fixture.call_package(),
            TransactionChecks::Disabled,
            true,
        )
        .await
        .expect("no read failed")
        .expect("dev-inspect runs the transaction");
    assert!(
        result.effects.status().is_ok(),
        "{:?}",
        result.effects.status()
    );

    let error = fixture
        .simulate_at(
            PUBLISHED_AT - 1,
            fixture.call_package(),
            TransactionChecks::Disabled,
            true,
        )
        .await
        .expect("no read failed")
        .expect_err("the package did not exist yet");
    match error.into_inner() {
        SuiErrorKind::UserInputError {
            error: UserInputError::DependentPackageNotFound { package_id },
        } => assert_eq!(package_id, fixture.package),
        error => panic!("unexpected error: {error:?}"),
    }
}
