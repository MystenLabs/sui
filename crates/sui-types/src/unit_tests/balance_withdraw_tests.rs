// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use move_core_types::language_storage::TypeTag;
use sui_protocol_config::ProtocolConfig;

use crate::{
    accumulator_root::AccumulatorValue,
    base_types::{
        EpochId, MoveObjectType, ObjectID, SequenceNumber, SuiAddress, random_object_ref,
    },
    coin_regulation::SeizeAuth,
    coin_reservation::{CoinReservationResolverTrait, ParsedObjectRefWithdrawal},
    digests::{ChainIdentifier, CheckpointDigest, TransactionDigest},
    error::UserInputResult,
    gas_coin::GAS,
    id::UID,
    object::{MoveObject, Object, Owner},
    programmable_transaction_builder::ProgrammableTransactionBuilder,
    transaction::{
        CallArg, FundsWithdrawalArg, GasData, InputObjectKind, InputObjects, ObjectArg,
        ObjectReadResult, ProgrammableTransaction, Reservation, SharedObjectMutability,
        TransactionData, TransactionDataAPI, TransactionDataV1, TransactionExpiration,
        TransactionKind, TxValidityCheckContext, WithdrawFrom, WithdrawalTypeArg,
    },
};

fn protocol_config() -> ProtocolConfig {
    let mut cfg = ProtocolConfig::get_for_max_version_UNSAFE();
    cfg.set_enable_accumulators_for_testing(true);
    cfg
}

struct NoImpl;

impl CoinReservationResolverTrait for NoImpl {
    fn resolve_funds_withdrawal(
        &self,
        _: SuiAddress,
        _: ParsedObjectRefWithdrawal,
        _: Option<SequenceNumber>,
    ) -> UserInputResult<FundsWithdrawalArg> {
        unimplemented!("these tests do not use coin reservations")
    }
}

/// A mock resolver that always returns a SUI withdrawal with the parsed amount
struct MockSuiResolver;

impl CoinReservationResolverTrait for MockSuiResolver {
    fn resolve_funds_withdrawal(
        &self,
        _sender: SuiAddress,
        coin_reservation: ParsedObjectRefWithdrawal,
        _accumulator_version: Option<SequenceNumber>,
    ) -> UserInputResult<FundsWithdrawalArg> {
        Ok(FundsWithdrawalArg::balance_from_sender(
            coin_reservation.reservation_amount(),
            GAS::type_tag(),
        ))
    }
}

#[test]
fn test_withdraw_max_amount() {
    let arg = FundsWithdrawalArg::balance_from_sender(100, GAS::type_tag());
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.funds_withdrawal(arg.clone()).unwrap();
    let sender = SuiAddress::random_for_testing_only();
    let tx =
        TransactionData::new_programmable(sender, vec![random_object_ref()], ptb.finish(), 1, 1);
    assert!(tx.has_funds_withdrawals());
    let withdraws = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();
    let account_id = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdraws.len(), 1);
    assert_eq!(withdraws.get(&account_id).unwrap().0, 100);
}

#[test]
fn test_multiple_withdraws_same_account() {
    let arg1 = FundsWithdrawalArg::balance_from_sender(100, GAS::type_tag());
    let arg2 = FundsWithdrawalArg::balance_from_sender(200, GAS::type_tag());
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.funds_withdrawal(arg1.clone()).unwrap();
    ptb.funds_withdrawal(arg2.clone()).unwrap();
    let sender = SuiAddress::random_for_testing_only();
    let tx =
        TransactionData::new_programmable(sender, vec![random_object_ref()], ptb.finish(), 1, 1);
    assert!(tx.has_funds_withdrawals());
    let withdraws = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();
    let account_id = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdraws.len(), 1);
    assert_eq!(withdraws.get(&account_id).unwrap().0, 300);
}

#[test]
fn test_multiple_withdraws_different_accounts() {
    let arg1 = FundsWithdrawalArg::balance_from_sender(100, GAS::type_tag());
    let arg2 = FundsWithdrawalArg::balance_from_sender(200, TypeTag::Bool);
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.funds_withdrawal(arg1.clone()).unwrap();
    ptb.funds_withdrawal(arg2.clone()).unwrap();
    let sender = SuiAddress::random_for_testing_only();
    let tx =
        TransactionData::new_programmable(sender, vec![random_object_ref()], ptb.finish(), 1, 1);
    assert!(tx.has_funds_withdrawals());
    let withdraws = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();
    let account_id1 = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    let account_id2 = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(TypeTag::Bool).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdraws.len(), 2);
    assert_eq!(withdraws.get(&account_id1).unwrap().0, 100);
    assert_eq!(withdraws.get(&account_id2).unwrap().0, 200);
}

#[test]
fn test_withdraw_zero_amount() {
    let arg = FundsWithdrawalArg::balance_from_sender(0, GAS::type_tag());
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.funds_withdrawal(arg.clone()).unwrap();
    let sender = SuiAddress::random_for_testing_only();
    let tx = TransactionData::new_programmable(
        sender,
        vec![random_object_ref()],
        ptb.finish(),
        1_000_000,
        1000,
    );
    assert!(
        tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(
            &protocol_config()
        ))
        .is_err()
    );
}

#[test]
fn test_withdraw_too_many_withdraws() {
    let mut ptb = ProgrammableTransactionBuilder::new();
    for _ in 0..11 {
        ptb.funds_withdrawal(FundsWithdrawalArg::balance_from_sender(
            100,
            GAS::type_tag(),
        ))
        .unwrap();
    }
    let sender = SuiAddress::random_for_testing_only();
    let tx = TransactionData::new_programmable(
        sender,
        vec![random_object_ref()],
        ptb.finish(),
        1_000_000,
        1000,
    );
    assert!(
        tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(
            &protocol_config()
        ))
        .is_err()
    );
}

#[test]
fn test_withdraw_overflow() {
    let arg1 = FundsWithdrawalArg::balance_from_sender(u64::MAX, GAS::type_tag());
    let arg2 = FundsWithdrawalArg::balance_from_sender(u64::MAX, GAS::type_tag());
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.funds_withdrawal(arg1).unwrap();
    ptb.funds_withdrawal(arg2).unwrap();
    let sender = SuiAddress::random_for_testing_only();
    let tx =
        TransactionData::new_programmable(sender, vec![random_object_ref()], ptb.finish(), 1, 1);
    let result = tx.process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl);
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("overflow"),
        "Expected overflow error, got: {}",
        err
    );
}

#[test]
fn test_mixed_withdrawal_and_gas_payment_aggregation() {
    let mut cfg = protocol_config();
    cfg.enable_address_balance_gas_payments_for_testing();

    let sender = SuiAddress::random_for_testing_only();
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.funds_withdrawal(FundsWithdrawalArg::balance_from_sender(
        5000,
        GAS::type_tag(),
    ))
    .unwrap();

    let tx = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(ptb.finish()),
        sender,
        gas_data: GasData {
            payment: vec![],
            owner: sender,
            price: 1000,
            budget: 10_000_000,
        },
        expiration: TransactionExpiration::ValidDuring {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: ChainIdentifier::from(CheckpointDigest::default()),
            nonce: 42,
        },
    });

    let withdraws = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();
    let account_id = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdraws.len(), 1);
    assert_eq!(withdraws.get(&account_id).unwrap().0, 5000 + 10_000_000);
}

#[test]
fn test_process_withdrawals_includes_implicit_gas() {
    let sender = SuiAddress::random_for_testing_only();
    let ptb = ProgrammableTransactionBuilder::new();

    let tx = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(ptb.finish()),
        sender,
        gas_data: GasData {
            payment: vec![],
            owner: sender,
            price: 1000,
            budget: 10_000_000,
        },
        expiration: TransactionExpiration::None,
    });

    let withdrawals = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();

    let sui_account_id = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdrawals.len(), 1);
    assert_eq!(withdrawals.get(&sui_account_id).unwrap().0, 10_000_000);
}

/// Test that process_funds_withdrawals_for_signing() includes coin reservations in gas payment.
#[test]
fn test_process_withdrawals_includes_coin_reservations_in_gas() {
    let sender = SuiAddress::random_for_testing_only();
    let ptb = ProgrammableTransactionBuilder::new();
    let chain_id = ChainIdentifier::from(CheckpointDigest::default());

    let coin_reservation = ParsedObjectRefWithdrawal::new(ObjectID::random(), 0, 5000);
    let coin_reservation_ref = coin_reservation.encode(SequenceNumber::new(), chain_id);

    let tx = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(ptb.finish()),
        sender,
        gas_data: GasData {
            payment: vec![coin_reservation_ref],
            owner: sender,
            price: 1000,
            budget: 10_000_000,
        },
        expiration: TransactionExpiration::None,
    });

    let withdrawals = tx
        .process_funds_withdrawals_for_signing(chain_id, &MockSuiResolver)
        .unwrap();

    let sui_account_id = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdrawals.len(), 1);
    assert_eq!(withdrawals.get(&sui_account_id).unwrap().0, 5000);
}

/// Test that process_funds_withdrawals_for_signing() includes coin reservations in PTB inputs.
#[test]
fn test_process_withdrawals_includes_coin_reservations_in_ptb_inputs() {
    let sender = SuiAddress::random_for_testing_only();
    let chain_id = ChainIdentifier::from(CheckpointDigest::default());

    let coin_reservation = ParsedObjectRefWithdrawal::new(ObjectID::random(), 0, 7500);
    let coin_reservation_ref = coin_reservation.encode(SequenceNumber::new(), chain_id);

    // Create a PTB with a coin reservation as an input object
    let pt = ProgrammableTransaction {
        inputs: vec![CallArg::Object(ObjectArg::ImmOrOwnedObject(
            coin_reservation_ref,
        ))],
        commands: vec![],
    };

    let tx = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(pt),
        sender,
        gas_data: GasData {
            payment: vec![random_object_ref()],
            owner: sender,
            price: 1000,
            budget: 10_000_000,
        },
        expiration: TransactionExpiration::None,
    });

    let withdrawals = tx
        .process_funds_withdrawals_for_signing(chain_id, &MockSuiResolver)
        .unwrap();

    let sui_account_id = AccumulatorValue::get_field_id(
        sender,
        &WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag(),
    )
    .unwrap();
    assert_eq!(withdrawals.len(), 1);
    assert_eq!(withdrawals.get(&sui_account_id).unwrap().0, 7500);
}

/// Test that validity_check() counts implicit gas budget in num_reservations.
/// max_withdraws is 10. If we have 10 explicit withdrawals + implicit gas,
/// the total should be 11, which should fail validation.
#[test]
fn test_validity_check_counts_implicit_gas_in_num_reservations() {
    let mut cfg = protocol_config();
    cfg.enable_address_balance_gas_payments_for_testing();

    let sender = SuiAddress::random_for_testing_only();
    let mut ptb = ProgrammableTransactionBuilder::new();

    // Add exactly max_withdraws (10) explicit withdrawals
    for _ in 0..10 {
        ptb.funds_withdrawal(FundsWithdrawalArg::balance_from_sender(
            100,
            GAS::type_tag(),
        ))
        .unwrap();
    }

    // Transaction also has implicit gas budget (via gas_data.payment = [])
    let tx = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(ptb.finish()),
        sender,
        gas_data: GasData {
            payment: vec![],
            owner: sender,
            price: 1000,
            budget: 10_000_000,
        },
        expiration: TransactionExpiration::ValidDuring {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: ChainIdentifier::from(CheckpointDigest::default()),
            nonce: 42,
        },
    });

    // Total reservations = 10 explicit + 1 implicit gas = 11
    // max_withdraws = 10, so this should FAIL
    let result = tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(&cfg));
    assert!(
        result.is_err(),
        "Expected validation to fail because total reservations (10 explicit + 1 implicit gas = 11) \
         exceeds max_withdraws (10). Got: {:?}",
        result
    );
}

/// Test that validity_check() counts coin reservations in num_reservations.
/// max_withdraws is 10. If we have 11 coin reservations, validation should fail.
#[test]
fn test_validity_check_counts_coin_reservations_in_num_reservations() {
    let cfg = protocol_config();
    let sender = SuiAddress::random_for_testing_only();
    let ptb = ProgrammableTransactionBuilder::new();
    let chain_id = ChainIdentifier::from(CheckpointDigest::default());

    // Create 11 coin reservations (exceeds max_withdraws of 10)
    let coin_reservations: Vec<_> = (0..11)
        .map(|_| {
            let reservation = ParsedObjectRefWithdrawal::new(ObjectID::random(), 0, 1000);
            reservation.encode(SequenceNumber::new(), chain_id)
        })
        .collect();

    let tx = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(ptb.finish()),
        sender,
        gas_data: GasData {
            payment: coin_reservations,
            owner: sender,
            price: 1000,
            budget: 10_000_000,
        },
        expiration: TransactionExpiration::ValidDuring {
            min_epoch: Some(0),
            max_epoch: Some(0),
            min_timestamp: None,
            max_timestamp: None,
            chain: chain_id,
            nonce: 42,
        },
    });

    // Total reservations = 11 coin reservations
    // max_withdraws = 10, so this should FAIL
    let result = tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(&cfg));
    assert!(
        result.is_err(),
        "Expected validation to fail because 11 coin reservations exceeds max_withdraws (10). Got: {:?}",
        result
    );
}

fn balance_gas_type_tag() -> TypeTag {
    WithdrawalTypeArg::Balance(GAS::type_tag()).to_type_tag()
}

/// A tx from `sender` withdrawing 100 GAS under `allowance`, declaring `funder`.
/// The allowance is included as a declared shared-object input.
fn allowance_tx(sender: SuiAddress, funder: SuiAddress, allowance: ObjectID) -> TransactionData {
    allowance_tx_with_amounts(sender, funder, allowance, &[100])
}

/// Like `allowance_tx`, with one withdrawal per amount.
fn allowance_tx_with_amounts(
    sender: SuiAddress,
    funder: SuiAddress,
    allowance: ObjectID,
    amounts: &[u64],
) -> TransactionData {
    let mut ptb = ProgrammableTransactionBuilder::new();
    ptb.input(CallArg::Object(ObjectArg::SharedObject {
        id: allowance,
        initial_shared_version: SequenceNumber::new(),
        mutability: SharedObjectMutability::Mutable,
    }))
    .unwrap();
    for amount in amounts {
        ptb.funds_withdrawal(FundsWithdrawalArg::balance_from_allowance(
            *amount,
            GAS::type_tag(),
            funder,
            allowance,
        ))
        .unwrap();
    }
    TransactionData::new_programmable(
        sender,
        vec![random_object_ref()],
        ptb.finish(),
        1_000_000,
        1000,
    )
}

#[test]
fn test_allowance_withdraw_reserves_against_funder() {
    let sender = SuiAddress::random_for_testing_only();
    let funder = SuiAddress::random_for_testing_only();
    let tx = allowance_tx(sender, funder, ObjectID::random());

    // The reservation is keyed by the declared funder's account, not the sender's.
    let withdraws = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();
    let funder_account = AccumulatorValue::get_field_id(funder, &balance_gas_type_tag()).unwrap();
    assert_eq!(withdraws.len(), 1);
    assert_eq!(withdraws.get(&funder_account).unwrap().0, 100);
}

#[test]
fn test_check_allowance_inputs() {
    // Cases needing a well-formed `Allowance` are covered against real Move-created
    // allowances by the allowances transactional tests.
    let sender = SuiAddress::random_for_testing_only();
    let funder = SuiAddress::random_for_testing_only();
    let allowance = ObjectID::random();
    let tx = allowance_tx(sender, funder, allowance);

    // The allowance is missing from the loaded inputs (e.g. revoked).
    let err = tx
        .check_allowance_inputs(&InputObjects::new(vec![]))
        .unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");

    // The input with the declared id is not an `Allowance`.
    let coin = Object::with_id_owner_for_testing(allowance, sender);
    let coin_ref = coin.compute_object_reference();
    let not_an_allowance = InputObjects::new(vec![ObjectReadResult::new(
        InputObjectKind::ImmOrOwnedMoveObject(coin_ref),
        coin.into(),
    )]);
    let err = tx.check_allowance_inputs(&not_an_allowance).unwrap_err();
    assert!(err.to_string().contains("not a sui::allowance"), "{err}");
}

#[test]
fn test_allowance_requires_feature_flag() {
    // Accumulators on, allowances off (mainnet's config): the variant must be
    // rejected at validity.
    let mut cfg = protocol_config();
    cfg.set_enable_allowances_for_testing(false);
    let sender = SuiAddress::random_for_testing_only();
    let funder = SuiAddress::random_for_testing_only();
    let tx = allowance_tx(sender, funder, ObjectID::random());

    let err = tx
        .validity_check(&TxValidityCheckContext::from_cfg_for_testing(&cfg))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Allowance withdrawals are not enabled"),
        "{err}"
    );
}

fn frozen_address_withdrawal() -> FundsWithdrawalArg {
    FundsWithdrawalArg {
        reservation: Reservation::MaxAmountU64(100),
        type_arg: WithdrawalTypeArg::Balance(GAS::type_tag()),
        withdraw_from: WithdrawFrom::FrozenAddress {
            seized_from: SuiAddress::random_for_testing_only(),
            seize_auth: ObjectID::random(),
        },
    }
}

/// A tx from `sender` seizing 100 GAS from each `(seized_from, seize_auth)`, with every distinct
/// SeizeAuth as an owned input.
fn seize_tx(sender: SuiAddress, seizes: &[(SuiAddress, &Object)]) -> TransactionData {
    let mut ptb = ProgrammableTransactionBuilder::new();
    let mut seen = BTreeSet::new();
    for (seized_from, auth) in seizes {
        if seen.insert(auth.id()) {
            ptb.obj(ObjectArg::ImmOrOwnedObject(auth.compute_object_reference()))
                .unwrap();
        }
        ptb.funds_withdrawal(FundsWithdrawalArg::balance_from_frozen_address(
            100,
            GAS::type_tag(),
            *seized_from,
            auth.id(),
        ))
        .unwrap();
    }
    TransactionData::new_programmable(
        sender,
        vec![random_object_ref()],
        ptb.finish(),
        1_000_000,
        1000,
    )
}

/// An epoch after the freeze recorded by `seize_auth_object`.
const SEIZE_EPOCH: EpochId = 1;

fn seize_auth_object(coin_type: TypeTag, frozen: SuiAddress, owner: SuiAddress) -> Object {
    seize_auth_object_at(coin_type, frozen, owner, 0)
}

fn seize_auth_object_at(
    coin_type: TypeTag,
    frozen: SuiAddress,
    owner: SuiAddress,
    frozen_epoch: EpochId,
) -> Object {
    let id = ObjectID::random();
    let contents = bcs::to_bytes(&SeizeAuth {
        id: UID::new(id),
        frozen_address: frozen,
        frozen_epoch,
    })
    .unwrap();
    let object = unsafe {
        MoveObject::new_from_execution_with_limit(
            MoveObjectType::from(SeizeAuth::type_(coin_type)),
            false,
            SequenceNumber::from_u64(1),
            contents,
            256,
        )
    }
    .unwrap();
    Object::new_move(
        object,
        Owner::AddressOwner(owner),
        TransactionDigest::genesis_marker(),
    )
}

fn owned_inputs(objects: &[&Object]) -> InputObjects {
    InputObjects::new(
        objects
            .iter()
            .map(|object| {
                ObjectReadResult::new(
                    InputObjectKind::ImmOrOwnedMoveObject(object.compute_object_reference()),
                    (*object).clone().into(),
                )
            })
            .collect(),
    )
}

#[test]
fn test_frozen_address_withdrawal_requires_feature_flag() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object(GAS::type_tag(), frozen, sender);
    let tx = seize_tx(sender, &[(frozen, &auth)]);

    let mut cfg = protocol_config();
    cfg.set_enable_coin_regulation_for_testing(false);
    let err = tx
        .validity_check(&TxValidityCheckContext::from_cfg_for_testing(&cfg))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Frozen address withdrawals are not enabled"),
        "{err}"
    );

    cfg.set_enable_coin_regulation_for_testing(true);
    tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(&cfg))
        .unwrap();
}

#[test]
fn test_frozen_address_withdrawal_reserves_against_owner() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object(GAS::type_tag(), frozen, sender);
    let tx = seize_tx(sender, &[(frozen, &auth)]);

    let withdraws = tx
        .process_funds_withdrawals_for_signing(ChainIdentifier::default(), &NoImpl)
        .unwrap();
    let frozen_account = AccumulatorValue::get_field_id(frozen, &balance_gas_type_tag()).unwrap();
    assert_eq!(withdraws.len(), 1);
    assert_eq!(withdraws.get(&frozen_account).unwrap().0, 100);
}

#[test]
fn test_check_seize_auth_inputs() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object(GAS::type_tag(), frozen, sender);
    let tx = seize_tx(sender, &[(frozen, &auth)]);
    tx.check_seize_auth_inputs(&owned_inputs(&[&auth]), SEIZE_EPOCH)
        .unwrap();

    let check_err = |tx: &TransactionData, inputs: &[&Object]| {
        tx.check_seize_auth_inputs(&owned_inputs(inputs), SEIZE_EPOCH)
            .unwrap_err()
            .to_string()
    };

    // Missing from the loaded inputs.
    let err = check_err(&tx, &[]);
    assert!(err.contains("not found among the tx inputs"), "{err}");

    // Owned by someone other than the sender.
    let other = SuiAddress::random_for_testing_only();
    let not_senders = seize_auth_object(GAS::type_tag(), frozen, other);
    let err = check_err(
        &seize_tx(sender, &[(frozen, &not_senders)]),
        &[&not_senders],
    );
    assert!(err.contains("not owned by the transaction sender"), "{err}");

    // Owned by the sender through consensus.
    let mut consensus_owned = auth.clone();
    consensus_owned.owner = Owner::ConsensusAddressOwner {
        start_version: SequenceNumber::from_u64(1),
        owner: sender,
    };
    let err = check_err(&tx, &[&consensus_owned]);
    assert!(err.contains("not owned by the transaction sender"), "{err}");

    // For another coin type.
    let other_type = seize_auth_object(balance_gas_type_tag(), frozen, sender);
    let err = check_err(&seize_tx(sender, &[(frozen, &other_type)]), &[&other_type]);
    assert!(
        err.contains(&format!("is for {}", balance_gas_type_tag())),
        "{err}"
    );

    // For another frozen address.
    let err = check_err(&seize_tx(sender, &[(other, &auth)]), &[&auth]);
    assert!(
        err.contains(&format!("is for {frozen}, not {other}")),
        "{err}"
    );

    // Not a SeizeAuth.
    let coin = Object::with_id_owner_for_testing(ObjectID::random(), sender);
    let err = check_err(&seize_tx(sender, &[(frozen, &coin)]), &[&coin]);
    assert!(
        err.contains("is not a sui::coin_regulation::SeizeAuth"),
        "{err}"
    );

    // One withdrawal per frozen address.
    let err = check_err(
        &seize_tx(sender, &[(frozen, &auth), (frozen, &auth)]),
        &[&auth],
    );
    assert!(
        err.contains(&format!("but has more than one from {frozen}")),
        "{err}"
    );
}

#[test]
fn test_check_seize_auth_inputs_allows_one_seize_auth_per_address() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object(GAS::type_tag(), frozen, sender);
    let other_type = seize_auth_object(balance_gas_type_tag(), frozen, sender);
    let other_address = seize_auth_object(
        GAS::type_tag(),
        SuiAddress::random_for_testing_only(),
        sender,
    );
    let tx = seize_tx(sender, &[(frozen, &auth)]);
    tx.check_seize_auth_inputs(&owned_inputs(&[&auth, &other_address]), SEIZE_EPOCH)
        .unwrap();

    // Also without a seize withdrawal.
    let no_seizes = allowance_tx(
        sender,
        SuiAddress::random_for_testing_only(),
        ObjectID::random(),
    );
    for tx in [&tx, &no_seizes] {
        let err = tx
            .check_seize_auth_inputs(&owned_inputs(&[&auth, &other_type]), SEIZE_EPOCH)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&format!("but has more than one for {frozen}")),
            "{err}"
        );
    }
}

#[test]
fn test_check_seize_auth_inputs_ignores_other_withdrawals() {
    let sender = SuiAddress::random_for_testing_only();
    let tx = allowance_tx(
        sender,
        SuiAddress::random_for_testing_only(),
        ObjectID::random(),
    );
    tx.check_seize_auth_inputs(&InputObjects::new(vec![]), SEIZE_EPOCH)
        .unwrap();
}

#[test]
fn test_check_seize_auth_inputs_rejects_other_withdrawals() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object(GAS::type_tag(), frozen, sender);
    let inputs = owned_inputs(&[&auth]);
    let others = [
        FundsWithdrawalArg::balance_from_sender(1, GAS::type_tag()),
        FundsWithdrawalArg::balance_from_allowance(
            1,
            GAS::type_tag(),
            SuiAddress::random_for_testing_only(),
            ObjectID::random(),
        ),
    ];
    for other in others {
        let mut tx = seize_tx(sender, &[(frozen, &auth)]);
        let TransactionKind::ProgrammableTransaction(pt) = tx.kind_mut() else {
            unreachable!()
        };
        pt.inputs.push(CallArg::FundsWithdrawal(other));
        let err = tx
            .check_seize_auth_inputs(&inputs, SEIZE_EPOCH)
            .unwrap_err()
            .to_string();
        assert!(err.contains("may not declare other withdrawals"), "{err}");
    }
}

#[test]
fn test_check_seize_auth_inputs_allows_gas_withdrawals() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object(GAS::type_tag(), frozen, sender);
    let inputs = owned_inputs(&[&auth]);
    let chain_id = ChainIdentifier::from(CheckpointDigest::default());
    let gas_coin_reservation = ParsedObjectRefWithdrawal::new(ObjectID::random(), 0, 5000)
        .encode(SequenceNumber::new(), chain_id);
    // Gas from the sender's address balance, then from a coin reservation.
    for payment in [vec![], vec![gas_coin_reservation]] {
        let mut tx = seize_tx(sender, &[(frozen, &auth)]);
        tx.gas_data_mut().payment = payment;
        tx.check_seize_auth_inputs(&inputs, SEIZE_EPOCH).unwrap();
    }
}

#[test]
fn test_check_seize_auth_inputs_requires_later_epoch() {
    let sender = SuiAddress::random_for_testing_only();
    let frozen = SuiAddress::random_for_testing_only();
    let auth = seize_auth_object_at(GAS::type_tag(), frozen, sender, 5);
    let tx = seize_tx(sender, &[(frozen, &auth)]);
    let inputs = owned_inputs(&[&auth]);

    for epoch in [4, 5] {
        let err = tx
            .check_seize_auth_inputs(&inputs, epoch)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("is for a freeze in epoch 5, so it cannot be used before a later epoch"),
            "{err}"
        );
    }
    tx.check_seize_auth_inputs(&inputs, 6).unwrap();
}

#[test]
fn test_frozen_address_withdrawal_round_trip() {
    let withdrawal = frozen_address_withdrawal();
    let WithdrawFrom::FrozenAddress {
        seized_from,
        seize_auth,
    } = withdrawal.withdraw_from
    else {
        unreachable!()
    };
    assert_eq!(withdrawal.owner_for_withdrawal(&dummy_tx()), seized_from);

    let arg = CallArg::FundsWithdrawal(withdrawal);
    let bytes = bcs::to_bytes(&arg).unwrap();
    assert_eq!(bcs::from_bytes::<CallArg>(&bytes).unwrap(), arg);

    let sdk = sui_sdk_types::Input::from(arg.clone());
    let sui_sdk_types::Input::FundsWithdrawal(sdk_withdrawal) = &sdk else {
        panic!("expected a funds withdrawal input");
    };
    assert_eq!(
        sdk_withdrawal.source(),
        sui_sdk_types::WithdrawFrom::FrozenAddress {
            seized_from: seized_from.into(),
            seize_auth: seize_auth.into(),
        }
    );
    assert_eq!(bcs::to_bytes(&sdk).unwrap(), bytes);
    assert_eq!(CallArg::from(sdk), arg);

    let CallArg::FundsWithdrawal(withdrawal) = arg.clone() else {
        unreachable!()
    };
    let proto = sui_rpc::proto::sui::rpc::v2::FundsWithdrawal::from(withdrawal);
    assert_eq!(
        proto.source(),
        sui_rpc::proto::sui::rpc::v2::funds_withdrawal::Source::FrozenAddress
    );
    assert_eq!(
        proto.seized_from_opt(),
        Some(seized_from.to_string().as_str())
    );
    assert_eq!(
        proto.seize_auth_opt(),
        Some(seize_auth.to_string().as_str())
    );
    assert!(proto.funder_opt().is_none());
    let from_proto = sui_sdk_types::FundsWithdrawal::try_from(&proto).unwrap();
    assert_eq!(
        CallArg::from(sui_sdk_types::Input::FundsWithdrawal(from_proto)),
        arg
    );
}

fn dummy_tx() -> TransactionData {
    TransactionData::new_programmable(
        SuiAddress::random_for_testing_only(),
        vec![random_object_ref()],
        ProgrammableTransactionBuilder::new().finish(),
        1_000_000,
        1000,
    )
}
