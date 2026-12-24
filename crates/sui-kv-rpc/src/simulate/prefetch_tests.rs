// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Tests of the reads that a simulation's request names.

use std::collections::BTreeSet;

use move_binary_format::file_format::basic_test_module;
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::StructTag;
use sui_kvstore::tables::objects_v2;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::proto::sui::rpc::v2::GasPayment;
use sui_rpc::proto::sui::rpc::v2::Input;
use sui_rpc::proto::sui::rpc::v2::ObjectReference;
use sui_rpc::proto::sui::rpc::v2::SimulateTransactionRequest;
use sui_rpc::proto::sui::rpc::v2::funds_withdrawal;
use sui_rpc::proto::sui::rpc::v2::transaction_kind;
use sui_types::IMPLICITLY_READ_SYSTEM_OBJECTS;
use sui_types::MOVE_STDLIB_PACKAGE_ID;
use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
use sui_types::SUI_SYSTEM_PACKAGE_ID;
use sui_types::SUI_SYSTEM_STATE_OBJECT_ID;
use sui_types::TypeTag;
use sui_types::accumulator_root::AccumulatorValue;
use sui_types::balance::Balance;
use sui_types::base_types::ObjectID;
use sui_types::base_types::ObjectRef;
use sui_types::base_types::SequenceNumber;
use sui_types::base_types::SuiAddress;
use sui_types::base_types::random_object_ref;
use sui_types::coin_reservation::ParsedObjectRefWithdrawal;
use sui_types::digests::ChainIdentifier;
use sui_types::digests::CheckpointDigest;
use sui_types::digests::TransactionDigest;
use sui_types::gas_coin::GAS;
use sui_types::id::UID;
use sui_types::object::MoveObject;
use sui_types::object::Object;
use sui_types::object::Owner;
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::storage::BackingPackageStore;
use sui_types::sui_system_state::SuiSystemStateWrapper;
use sui_types::sui_system_state::sui_system_state_inner_id;
use sui_types::transaction::Argument;
use sui_types::transaction::Command;
use sui_types::transaction::FundsWithdrawalArg;
use sui_types::transaction::ObjectArg;
use sui_types::transaction::ProgrammableTransaction;
use sui_types::transaction::SharedObjectMutability;
use sui_types::transaction::TransactionData;

use super::prefetch::MAX_ROUND_READS;
use super::prefetch::named_reads;
use super::prefetch::next_reads;
use super::prefetch::prefetch;
use super::service_tests::request;
use super::service_tests::unresolved_request;
use super::snapshot_tests::Fixture;
use super::snapshot_tests::insert_live;
use super::snapshot_tests::later;

fn chain() -> ChainIdentifier {
    ChainIdentifier::from(CheckpointDigest::new([7; 32]))
}

/// What every request names: the implicitly read system objects, the Move standard library, and
/// the Sui framework.
fn always_read() -> BTreeSet<ObjectID> {
    IMPLICITLY_READ_SYSTEM_OBJECTS
        .iter()
        .copied()
        .chain([MOVE_STDLIB_PACKAGE_ID, SUI_FRAMEWORK_PACKAGE_ID])
        .collect()
}

fn protocol_config() -> ProtocolConfig {
    ProtocolConfig::get_for_max_version_UNSAFE()
}

/// What `request` names besides [`always_read`].
fn named_beyond_always(request: &SimulateTransactionRequest) -> BTreeSet<ObjectID> {
    named_beyond_always_under(request, &protocol_config())
}

/// What `request` names besides [`always_read`], under `protocol_config`.
fn named_beyond_always_under(
    request: &SimulateTransactionRequest,
    protocol_config: &ProtocolConfig,
) -> BTreeSet<ObjectID> {
    let named = named_reads(request, chain(), protocol_config);
    assert!(named.is_superset(&always_read()), "{named:?}");
    named.difference(&always_read()).copied().collect()
}

fn transaction(
    sender: SuiAddress,
    payment: Vec<ObjectRef>,
    kind: ProgrammableTransaction,
) -> TransactionData {
    TransactionData::new_programmable(sender, payment, kind, 1_000_000, 1_000)
}

/// `transaction`, with its gas paid by `gas_owner`.
fn sponsored(transaction: TransactionData, gas_owner: SuiAddress) -> TransactionData {
    let TransactionData::V1(mut v1) = transaction;
    v1.gas_data.owner = gas_owner;
    TransactionData::V1(v1)
}

/// `request`, with its gas paid with the coins `objects` by `owner`, or by the sender if `owner`
/// is not set.
fn paid_by(
    request: &mut SimulateTransactionRequest,
    objects: &[ObjectID],
    owner: Option<SuiAddress>,
) {
    let mut payment = GasPayment::default();
    payment.objects = objects
        .iter()
        .map(|id| {
            let mut reference = ObjectReference::default();
            reference.object_id = Some(id.to_canonical_string(true));
            reference
        })
        .collect();
    payment.owner = owner.map(|owner| owner.to_string());
    request.transaction.as_mut().unwrap().gas_payment = Some(payment);
}

/// The type `address::module::Name<type_params>`.
fn struct_tag(address: ObjectID, type_params: Vec<TypeTag>) -> StructTag {
    StructTag {
        address: address.into(),
        module: Identifier::new("module").unwrap(),
        name: Identifier::new("Name").unwrap(),
        type_params,
    }
}

fn sui_balance_field(owner: SuiAddress) -> ObjectID {
    balance_field(owner, GAS::type_tag())
}

fn balance_field(owner: SuiAddress, coin_type: TypeTag) -> ObjectID {
    *AccumulatorValue::get_field_id(owner, &Balance::type_tag(coin_type))
        .expect("derive the balance field")
        .inner()
}

/// A call to `function` in `module` of `package` with `type_arguments` and `arguments`.
fn move_call(
    builder: &mut ProgrammableTransactionBuilder,
    package: ObjectID,
    type_arguments: Vec<TypeTag>,
    arguments: Vec<Argument>,
) {
    builder.programmable_move_call(
        package,
        Identifier::new("module").unwrap(),
        Identifier::new("function").unwrap(),
        type_arguments,
        arguments,
    );
}

/// A user package at `id`, depending on `dependencies`.
fn user_package(id: ObjectID, dependencies: &[&Object]) -> Object {
    let mut module = basic_test_module();
    module.address_identifiers[0] = AccountAddress::from(id);
    Object::new_package(
        &[module],
        TransactionDigest::genesis_marker(),
        &protocol_config(),
        dependencies
            .iter()
            .map(|dependency| dependency.data.try_as_package().expect("a package")),
    )
    .expect("build the package")
}

#[test]
fn a_transaction_names_its_objects_and_the_packages_of_its_commands() {
    let sender = SuiAddress::random_for_testing_only();
    let (owned, receiving, gas) = (
        random_object_ref(),
        random_object_ref(),
        random_object_ref(),
    );
    let shared = ObjectID::random();
    let [
        called,
        type_package,
        nested_type_package,
        vector_package,
        dependency,
    ] = [(); 5].map(|()| ObjectID::random());

    let mut builder = ProgrammableTransactionBuilder::new();
    let owned_argument = builder.obj(ObjectArg::ImmOrOwnedObject(owned)).unwrap();
    let shared_argument = builder
        .obj(ObjectArg::SharedObject {
            id: shared,
            initial_shared_version: SequenceNumber::from_u64(1),
            mutability: SharedObjectMutability::Mutable,
        })
        .unwrap();
    let receiving_argument = builder.obj(ObjectArg::Receiving(receiving)).unwrap();
    let nested = TypeTag::Vector(Box::new(TypeTag::Struct(Box::new(struct_tag(
        type_package,
        vec![TypeTag::Struct(Box::new(struct_tag(
            nested_type_package,
            vec![],
        )))],
    )))));
    move_call(
        &mut builder,
        called,
        vec![nested],
        vec![owned_argument, shared_argument, receiving_argument],
    );
    builder.command(Command::MakeMoveVec(
        Some(TypeTag::Struct(Box::new(struct_tag(vector_package, vec![]))).into()),
        vec![],
    ));
    builder.command(Command::Publish(vec![], vec![dependency]));
    let transaction = transaction(sender, vec![gas], builder.finish());

    let expected = BTreeSet::from([
        owned.0,
        shared,
        receiving.0,
        gas.0,
        called,
        type_package,
        nested_type_package,
        vector_package,
        dependency,
    ]);
    assert_eq!(named_beyond_always(&request(transaction.clone())), expected);
    // A request without the transaction's BCS names the same reads.
    let mut without_bcs = request(transaction.clone());
    without_bcs.transaction.as_mut().unwrap().bcs = None;
    assert_eq!(named_beyond_always(&without_bcs), expected);
}

#[test]
fn gas_not_paid_with_coins_names_the_gas_owners_sui_balance() {
    let sender = SuiAddress::random_for_testing_only();
    let sponsor = SuiAddress::random_for_testing_only();
    let kind = ProgrammableTransactionBuilder::new().finish();

    let paid_by_sender = transaction(sender, vec![], kind.clone());
    assert_eq!(
        named_beyond_always(&request(paid_by_sender)),
        BTreeSet::from([sui_balance_field(sender)])
    );
    let paid_by_sponsor = sponsored(transaction(sender, vec![], kind), sponsor);
    assert_eq!(
        named_beyond_always(&request(paid_by_sponsor)),
        BTreeSet::from([sui_balance_field(sponsor)])
    );
}

/// Each withdrawal names the balance it draws on, whether the request gives the transaction whole
/// or leaves it to the core to resolve.
#[test]
fn withdrawals_name_the_balances_they_draw_on() {
    let [sender, sponsor, funder, frozen] = [(); 4].map(|()| SuiAddress::random_for_testing_only());
    let gas = random_object_ref();
    let coin_type = TypeTag::Struct(Box::new(struct_tag(ObjectID::random(), vec![])));
    let mut builder = ProgrammableTransactionBuilder::new();
    for withdrawal in [
        FundsWithdrawalArg::balance_from_sender(1, coin_type.clone()),
        FundsWithdrawalArg::balance_from_sponsor(1, GAS::type_tag()),
        FundsWithdrawalArg::balance_from_allowance(
            1,
            coin_type.clone(),
            funder,
            ObjectID::random(),
        ),
        FundsWithdrawalArg::balance_from_frozen_address(
            1,
            coin_type.clone(),
            frozen,
            ObjectID::random(),
        ),
    ] {
        builder.funds_withdrawal(withdrawal).unwrap();
    }
    let transaction = sponsored(transaction(sender, vec![gas], builder.finish()), sponsor);
    let mut unresolved = unresolved_request(transaction.clone());
    paid_by(&mut unresolved, &[gas.0], Some(sponsor));

    let expected = BTreeSet::from([
        gas.0,
        balance_field(sender, coin_type.clone()),
        sui_balance_field(sponsor),
        balance_field(funder, coin_type.clone()),
        balance_field(frozen, coin_type),
    ]);
    assert_eq!(named_beyond_always(&request(transaction)), expected);
    assert_eq!(named_beyond_always(&unresolved), expected);

    // The core withdraws from the sender when a withdrawal does not say where from.
    let Some(transaction_kind::Data::ProgrammableTransaction(programmable)) = unresolved
        .transaction
        .as_mut()
        .and_then(|transaction| transaction.kind.as_mut())
        .and_then(|kind| kind.data.as_mut())
    else {
        panic!("expected a programmable transaction");
    };
    for input in &mut programmable.inputs {
        if let Some(withdrawal) = &mut input.funds_withdrawal
            && withdrawal.source() == funds_withdrawal::Source::Sender
        {
            withdrawal.source = None;
        }
    }
    assert_eq!(named_beyond_always(&unresolved), expected);
}

#[test]
fn a_coin_reservation_names_its_balance_rather_than_its_masked_id() {
    let sender = SuiAddress::random_for_testing_only();
    let reservation = |amount| {
        ParsedObjectRefWithdrawal::new(sui_balance_field(sender), 0, amount)
            .encode(SequenceNumber::new(), chain())
    };
    let (gas, input) = (reservation(1), reservation(2));
    let mut builder = ProgrammableTransactionBuilder::new();
    builder.obj(ObjectArg::ImmOrOwnedObject(input)).unwrap();
    let transaction = transaction(sender, vec![gas], builder.finish());

    let named = named_beyond_always(&request(transaction.clone()));

    assert_eq!(named, BTreeSet::from([sui_balance_field(sender)]));
    assert!(!named.contains(&gas.0) && !named.contains(&input.0));
}

#[test]
fn an_unresolved_transaction_names_the_ids_it_gives() {
    let sender = SuiAddress::random_for_testing_only();
    let owned = random_object_ref();
    let [called, type_package, upgraded, dependency] = [(); 4].map(|()| ObjectID::random());
    let mut builder = ProgrammableTransactionBuilder::new();
    let owned_argument = builder.obj(ObjectArg::ImmOrOwnedObject(owned)).unwrap();
    move_call(
        &mut builder,
        called,
        vec![TypeTag::Struct(Box::new(struct_tag(type_package, vec![])))],
        vec![owned_argument],
    );
    let ticket = builder.pure(0u8).unwrap();
    builder.command(Command::Upgrade(vec![], vec![dependency], upgraded, ticket));
    let transaction = transaction(sender, vec![], builder.finish());
    let mut request = unresolved_request(transaction.clone());

    // Without a gas payment, the core pays for gas from the sender's address balance.
    let ids = [owned.0, called, type_package, upgraded, dependency];
    let mut expected = BTreeSet::from(ids);
    expected.insert(sui_balance_field(sender));
    assert_eq!(named_beyond_always(&request), expected);

    // With one, it pays with the coins the payment names.
    let gas = ObjectID::random();
    paid_by(&mut request, &[gas], None);
    let mut expected = BTreeSet::from(ids);
    expected.insert(gas);
    assert_eq!(named_beyond_always(&request), expected);

    // Without coins, a gas owner other than the sender pays from its own address balance.
    let sponsor = SuiAddress::random_for_testing_only();
    paid_by(&mut request, &[], Some(sponsor));
    let mut expected = BTreeSet::from(ids);
    expected.insert(sui_balance_field(sponsor));
    assert_eq!(named_beyond_always(&request), expected);
}

#[test]
fn values_that_do_not_parse_name_nothing() {
    let mut with_bad_bcs = request(transaction(
        SuiAddress::random_for_testing_only(),
        vec![random_object_ref()],
        ProgrammableTransactionBuilder::new().finish(),
    ));
    with_bad_bcs
        .transaction
        .as_mut()
        .and_then(|transaction| transaction.bcs.as_mut())
        .expect("the request has BCS")
        .value = Some(vec![1u8, 2, 3].into());
    let mut request = unresolved_request(transaction(
        SuiAddress::random_for_testing_only(),
        vec![],
        ProgrammableTransactionBuilder::new().finish(),
    ));
    let transaction = request.transaction.as_mut().unwrap();
    transaction.sender = Some("not an address".to_string());
    let Some(transaction_kind::Data::ProgrammableTransaction(programmable)) = transaction
        .kind
        .as_mut()
        .and_then(|kind| kind.data.as_mut())
    else {
        panic!("expected a programmable transaction");
    };
    let mut input = Input::default();
    input.object_id = Some("not an ID".to_string());
    programmable.inputs.push(input);

    assert_eq!(named_beyond_always(&request), BTreeSet::new());
    // The core refuses a request whose BCS does not parse, whatever its other fields name.
    assert_eq!(named_beyond_always(&with_bad_bcs), BTreeSet::new());
    assert_eq!(
        named_reads(
            &SimulateTransactionRequest::default(),
            chain(),
            &protocol_config()
        ),
        always_read()
    );
}

/// A request beyond its protocol's limits on inputs or commands names only what every request
/// names, because the core refuses it before it reads any of its objects. The core counts every
/// input of a request that it resolves. Of a transaction given whole, it counts the object inputs
/// and the packages that the commands name, and not the pure inputs.
#[test]
fn a_request_beyond_the_protocols_limits_names_only_what_every_request_names() {
    let mut protocol_config = protocol_config();
    protocol_config.set_max_input_objects_for_testing(2);
    protocol_config.set_max_programmable_tx_commands_for_testing(2);
    let sender = SuiAddress::random_for_testing_only();
    // A transaction with `objects` object inputs, `pures` pure inputs, and `commands` commands, the
    // first of which names a package if `package` is set, and what it names.
    let with = |objects: usize, pures: u64, package: bool, commands: usize| {
        let objects: Vec<ObjectRef> = (0..objects).map(|_| random_object_ref()).collect();
        let mut named: BTreeSet<ObjectID> = objects.iter().map(|object| object.0).collect();
        named.insert(sui_balance_field(sender));
        let mut builder = ProgrammableTransactionBuilder::new();
        for object in &objects {
            builder.obj(ObjectArg::ImmOrOwnedObject(*object)).unwrap();
        }
        // Distinct values, because the builder shares one input between equal pure values.
        for value in 0..pures {
            builder.pure(value).unwrap();
        }
        for command in 0..commands {
            let element_type = if package && command == 0 {
                let package = ObjectID::random();
                named.insert(package);
                TypeTag::Struct(Box::new(struct_tag(package, vec![])))
            } else {
                TypeTag::U64
            };
            builder.command(Command::MakeMoveVec(Some(element_type.into()), vec![]));
        }
        (transaction(sender, vec![], builder.finish()), named)
    };

    for (case, objects, pures, package, commands, in_whole, in_unresolved) in [
        ("as many inputs as the limit", 2, 0, false, 1, true, true),
        ("an input over the limit", 3, 0, false, 1, false, false),
        ("pure inputs over the limit", 1, 2, false, 1, true, false),
        ("a package over the limit", 2, 0, true, 1, false, true),
        ("a command under the limit", 0, 0, false, 1, true, true),
        ("commands at the limit", 0, 0, false, 2, false, false),
    ] {
        let (transaction, named) = with(objects, pures, package, commands);
        for (form, request, within) in [
            ("whole", request(transaction.clone()), in_whole),
            ("unresolved", unresolved_request(transaction), in_unresolved),
        ] {
            let expected = if within {
                named.clone()
            } else {
                BTreeSet::new()
            };
            assert_eq!(
                named_beyond_always_under(&request, &protocol_config),
                expected,
                "{case}, {form}"
            );
        }
    }
}

/// A request that names more objects than one round of the prefetch reads names only what every
/// request names.
#[test]
fn a_request_that_names_more_than_a_round_reads_names_only_what_every_request_names() {
    let sender = SuiAddress::random_for_testing_only();
    let gas = random_object_ref();
    let called = ObjectID::random();
    let calling = |type_packages: usize| {
        let type_packages: Vec<ObjectID> = (0..type_packages).map(|_| ObjectID::random()).collect();
        let mut builder = ProgrammableTransactionBuilder::new();
        move_call(
            &mut builder,
            called,
            type_packages
                .iter()
                .map(|package| TypeTag::Struct(Box::new(struct_tag(*package, vec![]))))
                .collect(),
            vec![],
        );
        let mut named = BTreeSet::from_iter(type_packages);
        named.insert(called);
        (transaction(sender, vec![gas], builder.finish()), named)
    };
    // The called package is named besides the type packages, and so is the gas coin, or the
    // sender's SUI balance when the request leaves the gas payment to the core.
    let at_the_cap = MAX_ROUND_READS - always_read().len() - 2;
    // The core counts the packages as inputs of a transaction given whole, so the input limit
    // is raised past them.
    let mut protocol_config = protocol_config();
    protocol_config.set_max_input_objects_for_testing(2 * MAX_ROUND_READS as u64);

    for (case, type_packages, within) in [
        ("at the cap", at_the_cap, true),
        ("over the cap", at_the_cap + 1, false),
    ] {
        let (transaction, named) = calling(type_packages);
        for (form, request, payer) in [
            ("resolved", request(transaction.clone()), gas.0),
            (
                "unresolved",
                unresolved_request(transaction),
                sui_balance_field(sender),
            ),
        ] {
            let mut expected = BTreeSet::new();
            if within {
                expected.clone_from(&named);
                expected.insert(payer);
            }
            assert_eq!(
                named_beyond_always_under(&request, &protocol_config),
                expected,
                "{case}, {form}"
            );
        }
    }
}

#[test]
fn an_object_names_the_packages_of_its_type() {
    let [coin_package, nested_package] = [(); 2].map(|()| ObjectID::random());
    let coin_type = TypeTag::Struct(Box::new(struct_tag(
        coin_package,
        vec![TypeTag::Vector(Box::new(TypeTag::Struct(Box::new(
            struct_tag(nested_package, vec![]),
        ))))],
    )));
    let balance = AccumulatorValue::create_for_testing(
        SuiAddress::random_for_testing_only(),
        Balance::type_tag(coin_type),
        1,
    );

    assert_eq!(
        next_reads(&balance),
        BTreeSet::from([SUI_FRAMEWORK_PACKAGE_ID, coin_package, nested_package])
    );
}

#[test]
fn a_package_names_the_packages_it_links_to() {
    let dependency = user_package(ObjectID::random(), &[]);
    let package = user_package(ObjectID::random(), &[&dependency]);

    assert_eq!(next_reads(&dependency), BTreeSet::new());
    assert_eq!(next_reads(&package), BTreeSet::from([dependency.id()]));
}

#[test]
fn the_system_state_names_its_inner_object() {
    let wrapper = SuiSystemStateWrapper {
        id: UID::new(SUI_SYSTEM_STATE_OBJECT_ID),
        version: 2,
    };
    // SAFETY: `SuiSystemState` has `key` and not `store`, so it has no public transfer.
    let move_object = unsafe {
        MoveObject::new_from_execution_with_limit(
            SuiSystemStateWrapper::type_().into(),
            false,
            SequenceNumber::from_u64(1),
            bcs::to_bytes(&wrapper).unwrap(),
            u64::MAX,
        )
    }
    .expect("build the system state wrapper");
    let system_state = Object::new_move(
        move_object,
        Owner::Shared {
            initial_shared_version: SequenceNumber::from_u64(1),
        },
        TransactionDigest::genesis_marker(),
    );

    assert_eq!(
        next_reads(&system_state),
        BTreeSet::from([SUI_SYSTEM_PACKAGE_ID, sui_system_state_inner_id(2)])
    );
}

/// The prefetch's second round reads the packages that the first round's packages link to and
/// the packages of the first round's objects' types, and the simulation then loads them without
/// blocking.
#[tokio::test]
async fn the_second_round_reads_linked_packages_and_the_packages_of_types() {
    let fixture = Fixture::new().await;
    let dependency = user_package(ObjectID::random(), &[]);
    let called = user_package(ObjectID::random(), &[&dependency]);
    let type_package = user_package(ObjectID::random(), &[]);
    let owner = SuiAddress::random_for_testing_only();
    let coin_type = TypeTag::Struct(Box::new(struct_tag(type_package.id(), vec![])));
    let balance = AccumulatorValue::create_for_testing(owner, Balance::type_tag(coin_type), 1);
    for object in [&dependency, &called, &type_package, &balance] {
        insert_live(&fixture.mock, 1, object).await;
    }
    let mut builder = ProgrammableTransactionBuilder::new();
    let input = builder
        .obj(ObjectArg::ImmOrOwnedObject(
            balance.compute_object_reference(),
        ))
        .unwrap();
    move_call(&mut builder, called.id(), vec![], vec![input]);
    let request = request(transaction(
        owner,
        vec![random_object_ref()],
        builder.finish(),
    ));
    let store = fixture.store();
    let reads = store.counts();

    prefetch(&store, &request, chain(), &protocol_config(), later()).await;

    let packages = [called.id(), dependency.id(), type_package.id()];
    let loaded = store
        .run_blocking(move |snapshot| {
            packages.map(|id| {
                snapshot
                    .get_package_object(&id)
                    .is_ok_and(|package| package.is_some())
            })
        })
        .await
        .unwrap();
    assert_eq!(loaded, [true; 3]);
    assert_eq!((reads.prefetch_failures(), reads.blocking()), (0, 0));
    let first_round = named_reads(&request, chain(), &protocol_config());
    let scans = first_round.len() + 2; // The linked dependency and the balance type's package.
    assert_eq!(reads.prefetch(), scans as u64);
    assert_eq!(fixture.tables_read().await, vec![objects_v2::NAME; scans]);
}
