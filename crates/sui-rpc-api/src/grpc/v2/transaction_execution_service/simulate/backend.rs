// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The reads and executions that [`super::simulate`] makes, and the fullnode's implementation of
//! them over [`RpcService`].

use itertools::Itertools;
use sui_protocol_config::ProtocolConfig;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SuiAddress;
use sui_types::coin_reservation::CoinReservationResolver;
use sui_types::coin_reservation::CoinReservationResolverTrait;
use sui_types::committee::EpochId;
use sui_types::digests::ChainIdentifier;
use sui_types::error::SuiError;
use sui_types::gas_coin::GAS;
use sui_types::gas_coin::GasCoin;
use sui_types::object::Object;
use sui_types::storage::OwnedObjectFilter;
use sui_types::storage::OwnedObjectOwner;
use sui_types::transaction::AllowedProposers;
use sui_types::transaction::TransactionData;
use sui_types::transaction_executor::SimulateTransactionResult;
use sui_types::transaction_executor::TransactionChecks;
use sui_types::transaction_executor::TransactionExecutor;

use crate::Result;
use crate::RpcError;
use crate::RpcService;

/// What [`super::simulate`] reads and executes through.
///
/// A fullnode serves it from its live store and executor. Another server can serve it from its
/// own storage, at a snapshot it chooses, as long as every method answers from that one snapshot.
///
/// A read returns `Ok(None)` when the data does not exist and `Err` when the backend could not
/// read it. Some reads happen inside [`Self::simulate_transaction`] and through
/// [`Self::coin_reservation_resolver`], where the traits that execution reads through cannot
/// carry the error, and the core treats some answers as hints that it may ignore. A backend that
/// can fail there must record the failure itself, and discard what [`super::simulate`] returns,
/// whether `Ok` or `Err`: a read that answered "absent" in place of an error can turn into an
/// estimation failure, an insufficient-gas error, or a wrong gas payment. Such a backend can stop
/// the work early by returning `Err` from its next read or simulation.
pub trait SimulationBackend {
    /// The chain that resolved coin reservations and validity windows name.
    fn chain_identifier(&self) -> ChainIdentifier;

    /// The reference gas price and the protocol config that the request is simulated under.
    fn parameters(&self) -> Result<SimulationParameters>;

    /// The epoch that a validity window, which covers this epoch and the next one, starts at, and
    /// that a coin reservation for the gas owner's address balance names.
    fn current_epoch(&self) -> Result<EpochId>;

    /// The latest version of the object `object_id`.
    fn get_object(&self, object_id: &ObjectID) -> Result<Option<Object>>;

    /// The SUI in `owner`'s address balance, or `None` if `owner` has no SUI address balance.
    fn sui_address_balance(&self, owner: SuiAddress) -> Result<Option<u64>>;

    /// Resolves the coin reservations among a transaction's gas payment and inputs, to deduct
    /// them from the gas owner's address balance.
    fn coin_reservation_resolver(&self) -> &dyn CoinReservationResolverTrait;

    /// The IDs of the gas coins that `owner` owns, in the order that coin selection takes them.
    /// The coins themselves are read with [`Self::get_object`]. `Err` refuses coin selection, for
    /// example when the backend has no index of owned objects.
    fn owned_gas_coins(
        &self,
        owner: SuiAddress,
    ) -> Result<Box<dyn Iterator<Item = Result<ObjectID>> + '_>>;

    /// Up to `max` validators to restrict a transaction to, as
    /// [`ProposerSelector::preferred_proposers`] names them, or `None` if the backend has no
    /// preference.
    ///
    /// [`ProposerSelector::preferred_proposers`]: sui_types::transaction_executor::ProposerSelector::preferred_proposers
    fn preferred_proposers(&self, max: usize) -> Option<AllowedProposers>;

    /// Execute `transaction` against the backend's state without committing it, as
    /// [`TransactionExecutor::simulate_transaction`] does.
    fn simulate_transaction(
        &self,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> Result<SimulateTransactionResult, SuiError>;
}

/// The rules that a request is simulated under.
#[derive(Clone, Debug)]
pub struct SimulationParameters {
    /// The gas price that resolution fills in when the request names none, and that budget
    /// estimation charges at.
    pub reference_gas_price: u64,
    /// The protocol config of the epoch that the request is simulated in.
    pub protocol_config: ProtocolConfig,
}

/// A fullnode's [`SimulationBackend`]: its latest state, its owner index, its transaction
/// driver's proposer preferences, and its executor.
pub(super) struct RpcServiceBackend<'a> {
    service: &'a RpcService,
    executor: &'a dyn TransactionExecutor,
    coin_reservation_resolver: CoinReservationResolver,
}

impl<'a> RpcServiceBackend<'a> {
    pub(super) fn new(service: &'a RpcService, executor: &'a dyn TransactionExecutor) -> Self {
        Self {
            service,
            executor,
            coin_reservation_resolver: CoinReservationResolver::new(service.reader.inner().clone()),
        }
    }
}

impl SimulationBackend for RpcServiceBackend<'_> {
    fn chain_identifier(&self) -> ChainIdentifier {
        self.service.chain_id
    }

    fn parameters(&self) -> Result<SimulationParameters> {
        // TODO make this more efficient
        let reader = &self.service.reader;
        let system_state = reader.get_system_state_summary()?;
        let protocol_config = ProtocolConfig::get_for_version_if_supported(
            system_state.protocol_version.into(),
            reader.inner().get_chain_identifier()?.chain(),
        )
        .ok_or_else(|| {
            RpcError::new(
                tonic::Code::Internal,
                "unable to get current protocol config",
            )
        })?;

        Ok(SimulationParameters {
            reference_gas_price: system_state.reference_gas_price,
            protocol_config,
        })
    }

    fn current_epoch(&self) -> Result<EpochId> {
        Ok(self.service.reader.inner().get_latest_checkpoint()?.epoch())
    }

    fn get_object(&self, object_id: &ObjectID) -> Result<Option<Object>> {
        Ok(self.service.reader.inner().get_object(object_id))
    }

    fn sui_address_balance(&self, owner: SuiAddress) -> Result<Option<u64>> {
        Ok(self
            .service
            .reader
            .lookup_address_balance(owner, GAS::type_()))
    }

    fn coin_reservation_resolver(&self) -> &dyn CoinReservationResolverTrait {
        &self.coin_reservation_resolver
    }

    fn owned_gas_coins(
        &self,
        owner: SuiAddress,
    ) -> Result<Box<dyn Iterator<Item = Result<ObjectID>> + '_>> {
        let coins = self
            .service
            .reader
            .inner()
            .indexes()
            .ok_or_else(RpcError::not_found)?
            .owned_objects_iter(
                OwnedObjectOwner::Address(owner),
                Some(&OwnedObjectFilter::object_type(GasCoin::type_())),
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
                false,
            )?
            .map_ok(|info| info.object_id)
            .map(|coin| coin.map_err(|e| RpcError::new(tonic::Code::Internal, e.to_string())));
        Ok(Box::new(coins))
    }

    fn preferred_proposers(&self, max: usize) -> Option<AllowedProposers> {
        self.service
            .proposer_selector
            .as_ref()
            .and_then(|selector| selector.preferred_proposers(max))
    }

    fn simulate_transaction(
        &self,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> Result<SimulateTransactionResult, SuiError> {
        self.executor
            .simulate_transaction(transaction, checks, allow_mock_gas_coin)
    }
}
