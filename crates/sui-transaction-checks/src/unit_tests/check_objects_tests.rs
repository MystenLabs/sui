// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::check_objects;
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use sui_types::TypeTag;
use sui_types::base_types::{EpochId, ObjectID, SequenceNumber, SuiAddress};
use sui_types::coin_regulation::SeizeAuth;
use sui_types::digests::TransactionDigest;
use sui_types::error::UserInputError;
use sui_types::id::UID;
use sui_types::object::{MoveObject, Object, Owner};
use sui_types::parse_sui_type_tag;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::{
    InputObjectKind, InputObjects, ObjectArg, ObjectReadResult, ObjectReadResultKind,
    SharedObjectMutability, TransactionData,
};

fn regulated_coin() -> TypeTag {
    parse_sui_type_tag("0x123::rc::RC").unwrap()
}

fn protocol_config(enable_coin_regulation: bool) -> ProtocolConfig {
    let mut config = ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    config.set_enable_coin_regulation_for_testing(enable_coin_regulation);
    config
}

/// An epoch after the freeze recorded by `seize_auth`.
const SEIZE_EPOCH: EpochId = 1;

fn seize_auth(coin_type: &TypeTag, frozen: SuiAddress, owner: SuiAddress) -> Object {
    seize_auth_at(coin_type, frozen, owner, 0)
}

fn seize_auth_at(
    coin_type: &TypeTag,
    frozen: SuiAddress,
    owner: SuiAddress,
    frozen_epoch: EpochId,
) -> Object {
    let auth = SeizeAuth {
        id: UID::new(ObjectID::random()),
        frozen_address: frozen,
        frozen_epoch,
    };
    let object = unsafe {
        MoveObject::new_from_execution_with_limit(
            SeizeAuth::type_(coin_type.clone()).into(),
            false,
            SequenceNumber::from_u64(1),
            bcs::to_bytes(&auth).unwrap(),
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

fn coin(coin_type: &TypeTag, owner: SuiAddress) -> Object {
    coin_owned_as(coin_type, Owner::AddressOwner(owner))
}

fn coin_owned_as(coin_type: &TypeTag, owner: Owner) -> Object {
    Object::new_move(
        MoveObject::new_coin(
            coin_type.clone(),
            SequenceNumber::from_u64(1),
            ObjectID::random(),
            10,
        ),
        owner,
        TransactionDigest::genesis_marker(),
    )
}

/// The input kind and argument for `object`, taken mutably if it is a consensus object.
fn input(object: &Object) -> (InputObjectKind, ObjectArg) {
    match object.owner.start_version() {
        Some(initial_shared_version) => (
            InputObjectKind::SharedMoveObject {
                id: object.id(),
                initial_shared_version,
                mutability: SharedObjectMutability::Mutable,
            },
            ObjectArg::SharedObject {
                id: object.id(),
                initial_shared_version,
                mutability: SharedObjectMutability::Mutable,
            },
        ),
        None => (
            InputObjectKind::ImmOrOwnedMoveObject(object.compute_object_reference()),
            ObjectArg::ImmOrOwnedObject(object.compute_object_reference()),
        ),
    }
}

fn check(
    config: &ProtocolConfig,
    sender: SuiAddress,
    gas_owner: SuiAddress,
    objects: &[&Object],
) -> Result<(), UserInputError> {
    check_in_epoch(config, sender, gas_owner, objects, SEIZE_EPOCH)
}

/// Runs `check_objects` in `epoch` on a transaction from `sender`, paying with a gas coin of
/// `gas_owner`, with `objects` as inputs.
fn check_in_epoch(
    config: &ProtocolConfig,
    sender: SuiAddress,
    gas_owner: SuiAddress,
    objects: &[&Object],
    epoch: EpochId,
) -> Result<(), UserInputError> {
    let gas = Object::with_owner_for_testing(gas_owner);
    check_with_gas(config, sender, gas_owner, &gas, objects, epoch)
}

fn check_with_gas(
    config: &ProtocolConfig,
    sender: SuiAddress,
    gas_owner: SuiAddress,
    gas: &Object,
    objects: &[&Object],
    epoch: EpochId,
) -> Result<(), UserInputError> {
    let mut ptb = ProgrammableTransactionBuilder::new();
    for object in objects {
        ptb.obj(input(object).1).unwrap();
    }
    let data = TransactionData::new_programmable_allow_sponsor(
        sender,
        vec![gas.compute_object_reference()],
        ptb.finish(),
        1_000_000,
        1_000,
        gas_owner,
    );
    let inputs = objects
        .iter()
        .copied()
        .chain([gas])
        .map(|object| {
            ObjectReadResult::new(
                input(object).0,
                ObjectReadResultKind::Object(object.clone()),
            )
        })
        .collect();
    check_objects(&data, &InputObjects::new(inputs), config, epoch)
}

fn assert_incorrect_signer(result: Result<(), UserInputError>) {
    assert!(
        matches!(result, Err(UserInputError::IncorrectUserSignature { .. })),
        "{result:?}"
    );
}

#[test]
fn seize_auth_authorizes_coin_of_frozen_owner_or_id() {
    let config = protocol_config(true);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let user_coin = coin(&rc, user);

    let for_user = seize_auth(&rc, user, issuer);
    check(&config, issuer, issuer, &[&user_coin, &for_user]).unwrap();

    let for_coin = seize_auth(&rc, user_coin.id().into(), issuer);
    check(&config, issuer, issuer, &[&user_coin, &for_coin]).unwrap();

    assert_incorrect_signer(check(&config, issuer, issuer, &[&user_coin]));
}

#[test]
fn seize_auth_must_match_and_be_owned_by_sender() {
    let config = protocol_config(true);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let other = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let user_coin = coin(&rc, user);

    let wrong_address = seize_auth(&rc, other, issuer);
    assert_incorrect_signer(check(
        &config,
        issuer,
        issuer,
        &[&user_coin, &wrong_address],
    ));

    let other_type = parse_sui_type_tag("0x123::other::OTHER").unwrap();
    let wrong_type = seize_auth(&other_type, user, issuer);
    assert_incorrect_signer(check(&config, issuer, issuer, &[&user_coin, &wrong_type]));

    // Owned by the sponsor, so it is not an authorized input and authorizes nothing.
    let sponsors = seize_auth(&rc, user, other);
    assert_incorrect_signer(check(&config, issuer, other, &[&user_coin, &sponsors]));
}

#[test]
fn seize_auth_authorizes_only_coins() {
    let config = protocol_config(true);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let users_auth = seize_auth(&rc, user, user);
    let for_user = seize_auth(&rc, user, issuer);
    assert_incorrect_signer(check(&config, issuer, issuer, &[&users_auth, &for_user]));
}

#[test]
fn seize_auth_coin_inputs_require_coin_regulation() {
    let config = protocol_config(false);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let user_coin = coin(&rc, user);
    let for_user = seize_auth(&rc, user, issuer);
    assert_incorrect_signer(check(&config, issuer, issuer, &[&user_coin, &for_user]));
}

#[test]
fn seize_auth_authorizes_only_after_the_freeze_epoch() {
    let config = protocol_config(true);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let user_coin = coin(&rc, user);
    let for_user = seize_auth_at(&rc, user, issuer, 5);
    for epoch in [4, 5] {
        assert_incorrect_signer(check_in_epoch(
            &config,
            issuer,
            issuer,
            &[&user_coin, &for_user],
            epoch,
        ));
    }
    check_in_epoch(&config, issuer, issuer, &[&user_coin, &for_user], 6).unwrap();
}

#[test]
fn seize_auth_authorizes_consensus_owned_coin() {
    let config = protocol_config(true);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let user_coin = coin_owned_as(
        &rc,
        Owner::ConsensusAddressOwner {
            start_version: SequenceNumber::from_u64(1),
            owner: user,
        },
    );
    let for_user = seize_auth(&rc, user, issuer);
    check(&config, issuer, issuer, &[&user_coin, &for_user]).unwrap();
    let for_coin = seize_auth(&rc, user_coin.id().into(), issuer);
    check(&config, issuer, issuer, &[&user_coin, &for_coin]).unwrap();
    assert_incorrect_signer(check(&config, issuer, issuer, &[&user_coin]));
}

#[test]
fn seize_auth_does_not_relax_gas_ownership() {
    let config = protocol_config(true);
    let issuer = SuiAddress::random_for_testing_only();
    let user = SuiAddress::random_for_testing_only();
    let rc = regulated_coin();
    let user_coin = coin(&rc, user);
    let for_user = seize_auth(&rc, user, issuer);
    assert_incorrect_signer(check_with_gas(
        &config,
        issuer,
        issuer,
        &user_coin,
        &[&for_user],
        SEIZE_EPOCH,
    ));
}
