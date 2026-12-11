// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! kv-rpc's [`SimulationBackend`]: one request's snapshot of BigTable at its checkpoint C, and
//! the context of C's epoch.
//!
//! Every read answers as of C. The latest version of an object is its version at C, and an
//! address balance is the balance at C. kv-rpc has no index of the objects an address owns, so
//! gas selection from owned coins is refused, and it has no view of validators' latency, so it
//! does not restrict a transaction's proposers.
//!
//! A read that fails poisons the snapshot, and the snapshot then reports the failure for the whole
//! request (see [`super::snapshot`]). Every later read or simulation through the backend fails at
//! once, including reads the snapshot could answer from its caches, so the core stops early.

use sui_rpc_api::NotServedHereCause;
use sui_rpc_api::Result;
use sui_rpc_api::RpcError;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::SimulationBackend;
use sui_rpc_api::grpc::v2::transaction_execution_service::simulate::SimulationParameters;
use sui_rpc_api::not_served_here;
use sui_types::MoveTypeTagTraitGeneric;
use sui_types::SUI_ACCUMULATOR_ROOT_OBJECT_ID;
use sui_types::accumulator_root::AccumulatorKey;
use sui_types::balance::Balance;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SuiAddress;
use sui_types::coin_reservation::BorrowedCoinReservationResolver;
use sui_types::coin_reservation::CoinReservationResolverTrait;
use sui_types::committee::EpochId;
use sui_types::digests::ChainIdentifier;
use sui_types::dynamic_field::DynamicFieldKey;
use sui_types::error::SuiError;
use sui_types::gas_coin::GAS;
use sui_types::object::Object;
use sui_types::transaction::AllowedProposers;
use sui_types::transaction::TransactionData;
use sui_types::transaction_executor::SimulateTransactionResult;
use sui_types::transaction_executor::TransactionChecks;

use super::epoch::EpochContext;
use super::simulator::Simulator;
use super::snapshot::BlockingSnapshot;

pub(super) struct KvSimulationBackend<'a> {
    simulator: &'a Simulator,
    snapshot: &'a BlockingSnapshot<'a>,
    epoch: &'a EpochContext,
    coin_reservation_resolver: BorrowedCoinReservationResolver<'a>,
}

impl<'a> KvSimulationBackend<'a> {
    /// The backend of a request that reads `snapshot` and runs in `epoch`, which
    /// [`Simulator::snapshot`] returned together.
    pub(super) fn new(
        simulator: &'a Simulator,
        snapshot: &'a BlockingSnapshot<'a>,
        epoch: &'a EpochContext,
    ) -> Self {
        Self {
            simulator,
            snapshot,
            epoch,
            coin_reservation_resolver: BorrowedCoinReservationResolver::new(snapshot),
        }
    }
}

impl SimulationBackend for KvSimulationBackend<'_> {
    fn chain_identifier(&self) -> ChainIdentifier {
        self.simulator.chain_identifier()
    }

    fn parameters(&self) -> Result<SimulationParameters> {
        Ok(SimulationParameters {
            reference_gas_price: self.epoch.reference_gas_price(),
            protocol_config: self.epoch.protocol_config().clone(),
        })
    }

    fn current_epoch(&self) -> Result<EpochId> {
        Ok(self.epoch.epoch())
    }

    fn get_object(&self, object_id: &ObjectID) -> Result<Option<Object>> {
        self.snapshot.ensure_unpoisoned()?;
        Ok(self.snapshot.latest(*object_id)?)
    }

    fn sui_address_balance(&self, owner: SuiAddress) -> Result<Option<u64>> {
        // This is the fullnode's lookup, read through the snapshot. A read through `load_object`
        // answers "absent" when it fails, so the check after it tells the two apart.
        let balance_type = Balance::type_tag(GAS::type_tag());
        let key_type = AccumulatorKey::get_type_tag(&[balance_type]);
        let field = DynamicFieldKey(
            SUI_ACCUMULATOR_ROOT_OBJECT_ID,
            AccumulatorKey { owner },
            key_type,
        )
        .into_unbounded_id()
        .map_err(|error| {
            RpcError::new(
                tonic::Code::Internal,
                format!("failed to derive the SUI balance field of {owner}: {error}"),
            )
        })?;
        let balance = field
            .load_object(self.snapshot)
            .and_then(|object| object.load_value::<u128>().ok())
            .map(|balance| balance as u64);
        self.snapshot.ensure_unpoisoned()?;
        Ok(balance)
    }

    fn coin_reservation_resolver(&self) -> &dyn CoinReservationResolverTrait {
        &self.coin_reservation_resolver
    }

    fn owned_gas_coins(
        &self,
        owner: SuiAddress,
    ) -> Result<Box<dyn Iterator<Item = Result<ObjectID>> + '_>> {
        Err(not_served_here(
            NotServedHereCause::NoRpcIndexes,
            format!(
                "selecting gas coins needs an index of the coins that {owner} owns, which this \
                 service does not have: name the gas payment, or pay gas from the address balance"
            ),
        ))
    }

    fn preferred_proposers(&self, _max: usize) -> Option<AllowedProposers> {
        None
    }

    fn simulate_transaction(
        &self,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> Result<SimulateTransactionResult, SuiError> {
        self.snapshot.ensure_unpoisoned()?;
        self.snapshot.count_execution();
        self.simulator.simulate_transaction(
            self.snapshot,
            self.epoch,
            transaction,
            checks,
            allow_mock_gas_coin,
        )
    }
}
