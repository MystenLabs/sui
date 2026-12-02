// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::execution_mode::Normal;
use crate::static_programmable_transactions::loading::{
    ast::{FundsWithdrawalArg, InputArg, InputType, Inputs, Type, WithdrawalSource},
    invariant_checks::seize_withdrawals,
    translate::withdrawal_source,
};
use move_core_types::{account_address::AccountAddress, u256::U256};
use sui_protocol_config::ProtocolConfig;
use sui_types::{
    base_types::{ObjectID, SuiAddress, TxContext},
    digests::TransactionDigest,
    error::ExecutionErrorTrait,
    execution_status::ExecutionErrorKind,
    transaction::WithdrawFrom,
};

fn tx_context(sender: SuiAddress, sponsor: Option<SuiAddress>) -> TxContext {
    TxContext::new_from_components(
        &sender,
        &TransactionDigest::random(),
        &0,
        0,
        1000,
        1000,
        1_000_000,
        sponsor,
        &ProtocolConfig::get_for_max_version_UNSAFE(),
    )
}

#[test]
fn frozen_address_withdrawal_is_a_seize() {
    let sender = SuiAddress::random_for_testing_only();
    let sponsor = SuiAddress::random_for_testing_only();
    let seized_from = SuiAddress::random_for_testing_only();
    let seize_auth = ObjectID::random();
    let source = withdrawal_source::<Normal>(
        &tx_context(sender, Some(sponsor)),
        WithdrawFrom::FrozenAddress {
            seized_from,
            seize_auth,
        },
    )
    .unwrap();
    assert!(
        matches!(
            source,
            WithdrawalSource::Seize { frozen_address, seize_auth: id }
                if frozen_address == seized_from.into() && id == seize_auth
        ),
        "{source:?}"
    );
}

#[test]
fn withdrawal_sources() {
    let sender = SuiAddress::random_for_testing_only();
    let sponsor = SuiAddress::random_for_testing_only();
    let funder = SuiAddress::random_for_testing_only();
    let allowance = ObjectID::random();
    let ctx = tx_context(sender, Some(sponsor));

    let source = withdrawal_source::<Normal>(&ctx, WithdrawFrom::Sender).unwrap();
    assert!(matches!(source, WithdrawalSource::Direct { owner } if owner == sender.into()));
    let source = withdrawal_source::<Normal>(&ctx, WithdrawFrom::Sponsor).unwrap();
    assert!(matches!(source, WithdrawalSource::Direct { owner } if owner == sponsor.into()));
    let source =
        withdrawal_source::<Normal>(&ctx, WithdrawFrom::SenderAllowance { funder, allowance })
            .unwrap();
    assert!(matches!(
        source,
        WithdrawalSource::Allowance { funder: f, id } if f == funder.into() && id == allowance
    ));
}

fn seize_input(frozen_address: AccountAddress) -> (InputArg, InputType) {
    let withdrawal = InputArg::FundsWithdrawal(FundsWithdrawalArg {
        from_compatibility_object: false,
        ty: Type::U64,
        source: WithdrawalSource::Seize {
            frozen_address,
            seize_auth: ObjectID::random(),
        },
        amount: U256::from(1u8),
    });
    (withdrawal, InputType::Fixed(Type::U64))
}

#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "at most one FrozenAddress withdrawal per frozen address")
)]
fn one_seize_per_frozen_address() {
    let frozen = AccountAddress::random();
    let other = AccountAddress::random();
    let inputs: Inputs = vec![seize_input(frozen), seize_input(other)];
    seize_withdrawals::verify::<Normal>(&inputs).unwrap();

    let inputs: Inputs = vec![seize_input(frozen), seize_input(other), seize_input(frozen)];
    let error = seize_withdrawals::verify::<Normal>(&inputs).unwrap_err();
    assert_eq!(error.kind(), &ExecutionErrorKind::InvariantViolation);
}
