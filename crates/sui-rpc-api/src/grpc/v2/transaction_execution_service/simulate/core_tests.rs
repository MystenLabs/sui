// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of [`simulate`] through a fake [`SimulationBackend`], for the parts of the contract that
//! another backend relies on: which reads the core makes, and how their answers and errors reach
//! the caller.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use nonempty::nonempty;
use sui_protocol_config::ProtocolConfig;
use sui_protocol_config::ProtocolVersion;
use sui_rpc::proto::sui::rpc::v2::Argument;
use sui_rpc::proto::sui::rpc::v2::Bcs;
use sui_rpc::proto::sui::rpc::v2::Command;
use sui_rpc::proto::sui::rpc::v2::Input;
use sui_rpc::proto::sui::rpc::v2::MakeMoveVector;
use sui_rpc::proto::sui::rpc::v2::MergeCoins;
use sui_rpc::proto::sui::rpc::v2::ProgrammableTransaction;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::SplitCoins;
use sui_rpc::proto::sui::rpc::v2::Transaction;
use sui_rpc::proto::sui::rpc::v2::TransactionKind;
use sui_rpc::proto::sui::rpc::v2::command;
use sui_types::base_types::FullObjectRef;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::base_types::SuiAddress;
use sui_types::coin_reservation::CoinReservationResolverTrait;
use sui_types::coin_reservation::ParsedObjectRefWithdrawal;
use sui_types::committee::EpochId;
use sui_types::digests::ChainIdentifier;
use sui_types::digests::CheckpointDigest;
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffects;
use sui_types::error::SuiError;
use sui_types::error::UserInputResult;
use sui_types::execution_status::ExecutionErrorKind;
use sui_types::execution_status::ExecutionFailure;
use sui_types::execution_status::ExecutionStatus;
use sui_types::full_checkpoint_content::ObjectSet;
use sui_types::gas::GasCostSummary;
use sui_types::object::MoveObject;
use sui_types::object::Object;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::AllowedProposers;
use sui_types::transaction::FundsWithdrawalArg;
use sui_types::transaction::GasData;
use sui_types::transaction::TransactionData;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction::TransactionExpiration;
use sui_types::transaction_executor::SimulateTransactionResult;
use sui_types::transaction_executor::TransactionChecks;

use super::SimulatedTransaction;
use super::SimulationBackend;
use super::SimulationError;
use super::SimulationParameters;
use super::simulate;
use crate::ErrorReason;
use crate::NotServedHereCause;
use crate::Result;
use crate::RpcError;
use crate::not_served_here;

const EPOCH: EpochId = 7;
const REFERENCE_GAS_PRICE: u64 = 1_000;

/// The budget that estimation derives from [`gas_cost`]: the net gas used plus the safe overhead
/// of 1,000 times the reference gas price.
const ESTIMATED_BUDGET: u64 = 4_000_000 + 1_000 * REFERENCE_GAS_PRICE;

fn gas_cost() -> GasCostSummary {
    GasCostSummary::new(
        2_000_000, /* computation */
        3_000_000, /* storage */
        1_000_000, /* rebate */
        0,
    )
}

fn chain() -> ChainIdentifier {
    ChainIdentifier::from(CheckpointDigest::new([1; 32]))
}

fn sender() -> SuiAddress {
    ObjectID::from_single_byte(0xa).into()
}

/// Every gas feature that changes which path the core takes is set here, rather than inherited
/// from the newest protocol version.
fn protocol_config() -> ProtocolConfig {
    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_enable_gasless_for_testing(false);
    config.set_enable_address_balance_gas_payments_for_testing(true);
    config.set_enable_coin_reservation_obj_refs_for_testing(false);
    config.set_allowed_proposers_for_testing(true);
    config
}

/// A backend that answers from fields, and records how [`simulate`] calls it.
struct FakeBackend {
    protocol_config: ProtocolConfig,
    objects: BTreeMap<ObjectID, Object>,
    /// Objects whose reads fail with `Unavailable`.
    unreadable: BTreeSet<ObjectID>,
    address_balance: Option<u64>,
    /// Whether reads of the address balance fail with `Unavailable`.
    address_balance_unreadable: bool,
    /// The coins that coin selection lists, or `None` to refuse coin selection.
    owned_gas_coins: Option<Vec<ObjectID>>,
    proposers: Option<AllowedProposers>,
    /// The status of every simulation.
    status: ExecutionStatus,
    /// Whether every simulation reports that it used a mock gas coin.
    mock_gas_coin: bool,
    /// The transaction and `allow_mock_gas_coin` of each simulation, in order.
    simulations: RefCell<Vec<(TransactionData, bool)>>,
    /// The `max` of each call to `preferred_proposers`.
    proposer_requests: RefCell<Vec<usize>>,
}

impl FakeBackend {
    fn new() -> Self {
        Self {
            protocol_config: protocol_config(),
            objects: BTreeMap::new(),
            unreadable: BTreeSet::new(),
            address_balance: None,
            address_balance_unreadable: false,
            // Coin selection is refused unless a test lists coins, so that a test of a path that
            // must not select coins fails if the path asks for them.
            owned_gas_coins: None,
            proposers: None,
            status: ExecutionStatus::Success,
            mock_gas_coin: false,
            simulations: RefCell::new(vec![]),
            proposer_requests: RefCell::new(vec![]),
        }
    }

    fn with_object(mut self, object: Object) -> Self {
        self.objects.insert(object.id(), object);
        self
    }

    /// The `allow_mock_gas_coin` of each simulation, in order.
    fn mock_gas_coins_allowed(&self) -> Vec<bool> {
        self.simulations
            .borrow()
            .iter()
            .map(|(_, allow_mock_gas_coin)| *allow_mock_gas_coin)
            .collect()
    }
}

impl SimulationBackend for FakeBackend {
    fn chain_identifier(&self) -> ChainIdentifier {
        chain()
    }

    fn parameters(&self) -> Result<SimulationParameters> {
        Ok(SimulationParameters {
            reference_gas_price: REFERENCE_GAS_PRICE,
            protocol_config: self.protocol_config.clone(),
        })
    }

    fn current_epoch(&self) -> Result<EpochId> {
        Ok(EPOCH)
    }

    fn get_object(&self, object_id: &ObjectID) -> Result<Option<Object>> {
        if self.unreadable.contains(object_id) {
            return Err(RpcError::new(
                tonic::Code::Unavailable,
                format!("cannot read {object_id}"),
            ));
        }
        Ok(self.objects.get(object_id).cloned())
    }

    fn sui_address_balance(&self, owner: SuiAddress) -> Result<Option<u64>> {
        assert_eq!(owner, sender(), "only the sender pays for gas");
        if self.address_balance_unreadable {
            return Err(RpcError::new(
                tonic::Code::Unavailable,
                "cannot read the address balance",
            ));
        }
        Ok(self.address_balance)
    }

    fn coin_reservation_resolver(&self) -> &dyn CoinReservationResolverTrait {
        self
    }

    fn owned_gas_coins(
        &self,
        owner: SuiAddress,
    ) -> Result<Box<dyn Iterator<Item = Result<ObjectID>> + '_>> {
        assert_eq!(owner, sender(), "only the sender pays for gas");
        match &self.owned_gas_coins {
            Some(coins) => Ok(Box::new(coins.iter().copied().map(Ok))),
            None => Err(not_served_here(
                NotServedHereCause::NoRpcIndexes,
                "no index of owned objects",
            )),
        }
    }

    fn preferred_proposers(&self, max: usize) -> Option<AllowedProposers> {
        self.proposer_requests.borrow_mut().push(max);
        self.proposers.clone()
    }

    fn simulate_transaction(
        &self,
        transaction: TransactionData,
        checks: TransactionChecks,
        allow_mock_gas_coin: bool,
    ) -> Result<SimulateTransactionResult, SuiError> {
        assert!(checks.enabled());
        let effects = TransactionEffects::new_from_execution_v2(
            self.status.clone(),
            EPOCH,
            gas_cost(),
            vec![],
            transaction.digest(),
            SequenceNumber::new(),
            BTreeMap::new(),
            None,
            None,
            vec![],
        );
        self.simulations
            .borrow_mut()
            .push((transaction, allow_mock_gas_coin));
        Ok(SimulateTransactionResult {
            effects,
            events: None,
            objects: ObjectSet::default(),
            execution_result: Ok(vec![]),
            mock_gas_id: self.mock_gas_coin.then_some(ObjectID::MAX),
            unchanged_loaded_runtime_objects: vec![],
            suggested_gas_price: None,
        })
    }
}

impl CoinReservationResolverTrait for FakeBackend {
    fn resolve_funds_withdrawal(
        &self,
        _sender: SuiAddress,
        _coin_reservation: ParsedObjectRefWithdrawal,
        _accumulator_version: Option<SequenceNumber>,
    ) -> UserInputResult<FundsWithdrawalArg> {
        unreachable!("the test transactions hold no coin reservations")
    }
}

fn gas_coin(id: u8, value: u64) -> Object {
    Object::with_id_owner_gas_for_testing(ObjectID::from_single_byte(id), sender(), value)
}

fn consensus_gas_coin(id: u8, value: u64) -> Object {
    let coin = MoveObject::new_gas_coin(
        SequenceNumber::from_u64(1),
        ObjectID::from_single_byte(id),
        value,
    );
    Object::new_move(
        coin,
        Owner::ConsensusAddressOwner {
            start_version: SequenceNumber::from_u64(1),
            owner: sender(),
        },
        TransactionDigest::genesis_marker(),
    )
}

fn pure_u64(value: u64) -> Input {
    let mut input = Input::default();
    input.pure = Some(bcs::to_bytes(&value).unwrap().into());
    input
}

fn object_input(object_id: ObjectID) -> Input {
    let mut input = Input::default();
    input.object_id = Some(object_id.to_canonical_string(true));
    input
}

/// A request to simulate a transaction from [`sender`] with `inputs` and `commands`, with gas
/// selection on and nothing about gas given, so that the core resolves, estimates, and selects
/// all of it.
fn request(inputs: Vec<Input>, commands: Vec<Command>) -> SimulateTransactionRequest {
    let mut ptb = ProgrammableTransaction::default();
    ptb.inputs = inputs;
    ptb.commands = commands;
    let mut transaction = Transaction::default();
    transaction.kind = Some(TransactionKind::from(ptb));
    transaction.sender = Some(sender().to_string());
    SimulateTransactionRequest::new(transaction).with_do_gas_selection(true)
}

/// A transaction that does not use the gas coin and reads no objects.
fn request_without_gas_coin() -> SimulateTransactionRequest {
    let mut make_vector = MakeMoveVector::default();
    make_vector.element_type = Some("u64".to_owned());
    make_vector.elements = vec![Argument::new_input(0)];
    request(
        vec![pure_u64(1)],
        vec![Command::from(command::Command::MakeMoveVector(make_vector))],
    )
}

/// A transaction that splits a coin from the gas coin.
fn request_with_gas_coin() -> SimulateTransactionRequest {
    let mut split = SplitCoins::default();
    split.coin = Some(Argument::gas());
    split.amounts = vec![Argument::new_input(0)];
    request(
        vec![pure_u64(1)],
        vec![Command::from(command::Command::SplitCoins(split))],
    )
}

/// A transaction that merges the coin `coin` into the gas coin.
fn request_merging_into_gas_coin(coin: ObjectID) -> SimulateTransactionRequest {
    let mut merge = MergeCoins::default();
    merge.coin = Some(Argument::gas());
    merge.coins_to_merge = vec![Argument::new_input(0)];
    request(
        vec![object_input(coin)],
        vec![Command::from(command::Command::MergeCoins(merge))],
    )
}

/// A request to simulate, as BCS and without gas selection, a transaction that transfers `object`
/// to the sender and pays for gas from the sender's address balance.
fn bcs_request_transferring(object: &Object) -> SimulateTransactionRequest {
    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .transfer_object(
            sender(),
            FullObjectRef::from_fastpath_ref(object.compute_object_reference()),
        )
        .unwrap();
    let data = TransactionData::new_with_gas_data(
        sui_types::transaction::TransactionKind::ProgrammableTransaction(builder.finish()),
        sender(),
        GasData {
            payment: vec![],
            owner: sender(),
            price: REFERENCE_GAS_PRICE,
            budget: ESTIMATED_BUDGET,
        },
    );
    let mut transaction = Transaction::default();
    transaction.bcs = Some(Bcs::serialize(&data).unwrap());
    SimulateTransactionRequest::new(transaction)
}

fn simulated(backend: &FakeBackend, request: &SimulateTransactionRequest) -> SimulatedTransaction {
    simulate(backend, request, None).unwrap()
}

fn rpc_error(result: Result<SimulatedTransaction, SimulationError>) -> RpcError {
    match result {
        Err(SimulationError::Rpc(error)) => error,
        other => panic!("expected an RPC error, got {other:?}"),
    }
}

/// The `ErrorInfo` reason of `error`.
fn reason(error: RpcError) -> String {
    let status = error.into_status_proto();
    status
        .details
        .iter()
        .find_map(|detail| {
            detail
                .to_msg::<sui_rpc::proto::google::rpc::ErrorInfo>()
                .ok()
        })
        .expect("the error carries an ErrorInfo")
        .reason
}

#[test]
fn pays_gas_from_the_address_balance_within_a_validity_window() {
    let mut backend = FakeBackend::new();
    backend.address_balance = Some(ESTIMATED_BUDGET);

    let SimulatedTransaction { transaction, .. } = simulated(&backend, &request_without_gas_coin());

    assert!(transaction.gas_data().payment.is_empty());
    assert_eq!(transaction.gas_data().budget, ESTIMATED_BUDGET);
    assert_eq!(transaction.gas_data().price, REFERENCE_GAS_PRICE);
    let TransactionExpiration::ValidDuring {
        min_epoch,
        max_epoch,
        chain: window_chain,
        ..
    } = transaction.expiration()
    else {
        panic!(
            "expected a validity window, got {:?}",
            transaction.expiration()
        );
    };
    assert_eq!(*min_epoch, Some(EPOCH));
    assert_eq!(*max_epoch, Some(EPOCH + 1));
    assert_eq!(*window_chain, chain());
    // The estimation run may use a mock gas coin, and the final run may not.
    assert_eq!(backend.mock_gas_coins_allowed(), [true, false]);
}

#[test]
fn selects_owned_gas_coins_other_than_inputs_and_consensus_coins() {
    let input = gas_coin(1, 10_000_000);
    let selected = [gas_coin(3, 10_000_000), gas_coin(5, 10_000_000)];
    let mut backend = FakeBackend::new()
        .with_object(input.clone())
        .with_object(consensus_gas_coin(2, 10_000_000))
        .with_object(selected[0].clone())
        .with_object(selected[1].clone());
    // Coin 4 is listed but no longer exists.
    backend.owned_gas_coins = Some((1..=5).map(ObjectID::from_single_byte).collect());

    let SimulatedTransaction { transaction, .. } =
        simulated(&backend, &request_merging_into_gas_coin(input.id()));

    assert_eq!(
        transaction.gas_data().payment,
        selected
            .iter()
            .map(|coin| coin.compute_object_reference())
            .collect::<Vec<_>>(),
    );
    // The estimate covers one gas coin, so the second costs the read of a 40-byte coin, rounded
    // up to the gas rounding step, at the reference gas price.
    let config = protocol_config();
    let read_units = 40 * config.obj_access_cost_read_per_byte();
    let rounded_units = match config.gas_rounding_step_as_option() {
        Some(step) => read_units.div_ceil(step) * step,
        None => read_units,
    };
    assert_eq!(
        transaction.gas_data().budget,
        ESTIMATED_BUDGET + rounded_units * REFERENCE_GAS_PRICE
    );
    assert_eq!(*transaction.expiration(), TransactionExpiration::None);
}

#[test]
fn selects_at_most_the_protocol_limit_of_gas_coins() {
    let coins = [gas_coin(1, 10_000_000), gas_coin(2, 10_000_000)];
    let mut backend = FakeBackend::new()
        .with_object(coins[0].clone())
        .with_object(coins[1].clone());
    backend.owned_gas_coins = Some(coins.iter().map(|coin| coin.id()).collect());
    backend
        .protocol_config
        .set_max_gas_payment_objects_for_testing(1);

    let SimulatedTransaction { transaction, .. } = simulated(&backend, &request_with_gas_coin());

    assert_eq!(
        transaction.gas_data().payment,
        [coins[0].compute_object_reference()]
    );
}

#[test]
fn refuses_coin_selection_as_the_backend_refuses_it() {
    let backend = FakeBackend::new();

    let error = rpc_error(simulate(&backend, &request_with_gas_coin(), None));

    assert_eq!(error.code(), tonic::Code::Unimplemented);
    assert_eq!(reason(error), ErrorReason::NotServedHere.as_str_name());
}

#[test]
fn fails_with_the_backend_error_when_an_input_cannot_be_read() {
    let input = gas_coin(1, 10_000_000);
    let mut backend = FakeBackend::new().with_object(input.clone());
    backend.unreadable.insert(input.id());

    let error = rpc_error(simulate(
        &backend,
        &request_merging_into_gas_coin(input.id()),
        None,
    ));

    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert!(backend.simulations.borrow().is_empty());
}

/// A coin that coin selection cannot read fails the request, rather than being skipped, which
/// would quote the gas owner's funds as insufficient.
#[test]
fn fails_with_the_backend_error_when_a_listed_coin_cannot_be_read() {
    let coin = gas_coin(1, 10_000_000);
    let mut backend = FakeBackend::new().with_object(coin.clone());
    backend.owned_gas_coins = Some(vec![coin.id()]);
    backend.unreadable.insert(coin.id());

    let error = rpc_error(simulate(&backend, &request_with_gas_coin(), None));

    assert_eq!(error.code(), tonic::Code::Unavailable);
}

#[test]
fn fails_with_the_backend_error_when_the_address_balance_cannot_be_read() {
    let mut backend = FakeBackend::new();
    backend.address_balance_unreadable = true;

    let error = rpc_error(simulate(&backend, &request_without_gas_coin(), None));

    assert_eq!(error.code(), tonic::Code::Unavailable);
}

/// Without gas selection, deciding whether a transaction pays for gas from its address balance
/// reads its owned inputs, to check that they protect it from replay.
#[test]
fn fails_with_the_backend_error_when_the_replay_check_cannot_read_an_input() {
    let input = gas_coin(1, 10_000_000);
    let mut backend = FakeBackend::new().with_object(input.clone());
    backend.address_balance = Some(ESTIMATED_BUDGET);
    backend.unreadable.insert(input.id());

    let error = rpc_error(simulate(&backend, &bcs_request_transferring(&input), None));

    assert_eq!(error.code(), tonic::Code::Unavailable);
    assert!(backend.simulations.borrow().is_empty());
}

#[test]
fn refuses_a_mock_gas_coin_in_the_final_run_of_gas_selection() {
    let mut backend = FakeBackend::new();
    backend.address_balance = Some(ESTIMATED_BUDGET);
    backend.mock_gas_coin = true;

    let error = rpc_error(simulate(&backend, &request_without_gas_coin(), None));

    assert_eq!(error.code(), tonic::Code::Internal);
}

#[test]
fn reports_the_estimation_failure_when_the_funds_do_not_cover_the_estimate() {
    let failure = ExecutionFailure::new(ExecutionErrorKind::InsufficientCoinBalance, Some(0));
    let mut backend = FakeBackend::new();
    backend.owned_gas_coins = Some(vec![]);
    backend.status = ExecutionStatus::Failure(failure.clone());

    let result = simulate(&backend, &request_with_gas_coin(), None);

    match result {
        Err(SimulationError::EstimationFailed(reported)) => assert_eq!(reported, failure),
        other => panic!("expected the estimation failure, got {other:?}"),
    }
}

#[test]
fn reports_insufficient_funds_when_the_estimation_succeeds() {
    let mut backend = FakeBackend::new();
    backend.owned_gas_coins = Some(vec![]);

    let error = rpc_error(simulate(&backend, &request_with_gas_coin(), None));

    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        reason(error),
        ErrorReason::InsufficientGasBalance.as_str_name()
    );
}

#[test]
fn restricts_the_transaction_to_the_proposers_the_backend_prefers_in_this_epoch() {
    let client = Some(ProtocolVersion::MAX);
    let preferred = AllowedProposers {
        epoch: EPOCH,
        proposers: nonempty![0, 2],
    };
    let mut backend = FakeBackend::new();
    backend.address_balance = Some(ESTIMATED_BUDGET);
    backend.proposers = Some(preferred.clone());

    let SimulatedTransaction { transaction, .. } =
        simulate(&backend, &request_without_gas_coin(), client).unwrap();

    let TransactionExpiration::Validity {
        allowed_proposers, ..
    } = transaction.expiration()
    else {
        panic!(
            "expected a validity window, got {:?}",
            transaction.expiration()
        );
    };
    assert_eq!(*allowed_proposers, Some(preferred));
    assert_eq!(
        *backend.proposer_requests.borrow(),
        [super::MAX_ALLOWED_PROPOSERS]
    );

    // A set for another epoch would be resolved against the wrong committee, so it is not used.
    backend.proposers = Some(AllowedProposers {
        epoch: EPOCH - 1,
        proposers: nonempty![0, 2],
    });
    let SimulatedTransaction { transaction, .. } =
        simulate(&backend, &request_without_gas_coin(), client).unwrap();
    assert!(matches!(
        transaction.expiration(),
        TransactionExpiration::ValidDuring { .. }
    ));
}
