// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::coin_regulation::{
    AddressBalanceSeizes, FreezeListReads, SeizedCoins, check_address_balance_seizes,
    check_touched_types, seized_coins, touched_coin_types,
};
use move_binary_format::errors::VMError;
use move_core_types::vm_status::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use sui_move_natives::object_runtime::BalanceTracking;
use sui_protocol_config::ProtocolConfig;
use sui_types::{
    MoveTypeTagTrait, SUI_FREEZE_LIST_OBJECT_ID, TypeTag,
    accumulator_event::AccumulatorEvent,
    accumulator_root::AccumulatorValue as AccumulatorRootValue,
    balance::Balance,
    base_types::{EpochId, ObjectID, SequenceNumber, SuiAddress},
    coin_regulation::{
        CoinTypeKey, CoinTypeState, FreezeListField, FrozenAddressKey, FrozenAddressState,
        SeizeAuth, SeizeAuths, UnfreezeLock, coin_type_name, sender_seize_auths,
    },
    collection_types::VecSet,
    digests::TransactionDigest,
    effects::{AccumulatorAddress, AccumulatorOperation, AccumulatorValue, AccumulatorWriteV1},
    error::{ExecutionError, VMMemoryLimitExceededSubStatusCode},
    execution_status::ExecutionErrorKind,
    gas_coin::GAS,
    id::UID,
    in_memory_storage::InMemoryStorage,
    metrics::ExecutionMetrics,
    object::{MoveObject, Object, Owner},
    parse_sui_type_tag,
};

const VERSION: SequenceNumber = SequenceNumber::from_u64(7);

fn coin(name: &str) -> TypeTag {
    parse_sui_type_tag(&format!("0x123::{}::{name}", name.to_lowercase())).unwrap()
}

fn field<K, V>(field: FreezeListField<K>, value: V) -> Object
where
    K: Serialize + DeserializeOwned + std::fmt::Debug,
    V: MoveTypeTagTrait + Serialize + DeserializeOwned,
{
    let field = field
        .into_field(value)
        .unwrap()
        .into_move_object_unsafe_for_testing(VERSION)
        .unwrap();
    Object::new_move(
        field,
        Owner::ObjectOwner(SUI_FREEZE_LIST_OBJECT_ID.into()),
        TransactionDigest::genesis_marker(),
    )
}

/// A FreezeList with `T` registered, `paused` as given, and `frozen` addresses frozen.
fn regulate(objects: &mut Vec<Object>, coin_type: &TypeTag, paused: bool, frozen: &[SuiAddress]) {
    objects.push(field(
        CoinTypeKey::field(coin_type),
        CoinTypeState {
            paused,
            num_frozen_addresses: frozen.len() as u64,
        },
    ));
    for addr in frozen {
        objects.push(field(
            FrozenAddressKey::field(coin_type, *addr),
            FrozenAddressState {
                seize_auths: VecSet { contents: vec![] },
                frozen_epoch: 0,
                unfreeze_lock: UnfreezeLock::None,
            },
        ));
    }
}

/// Limits on (type reads, address reads).
type Limits = (u64, u64);

const NO_LIMITS: Limits = (u64::MAX, u64::MAX);

fn config_with_limits((max_type_reads, max_address_reads): Limits) -> ProtocolConfig {
    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_max_freeze_list_type_reads_for_testing(max_type_reads);
    config.set_max_freeze_list_address_reads_for_testing(max_address_reads);
    config
}

fn check_with_limits(
    store: &InMemoryStorage,
    touched: &[&TypeTag],
    addresses: &[SuiAddress],
    limits: Limits,
) -> Result<(), ExecutionError> {
    check_with(store, touched, addresses, &SeizeAuths::new(), limits)
}

fn check_with(
    store: &InMemoryStorage,
    touched: &[&TypeTag],
    addresses: &[SuiAddress],
    seize_auths: &SeizeAuths,
    limits: Limits,
) -> Result<(), ExecutionError> {
    let config = config_with_limits(limits);
    let metrics = ExecutionMetrics::new(&prometheus::Registry::new());
    check_touched_types(
        store,
        VERSION,
        &touched.iter().copied().collect(),
        &addresses.iter().copied().collect(),
        seize_auths,
        &mut FreezeListReads::new(&config, &metrics.limits_metrics),
    )
}

fn check(
    store: &InMemoryStorage,
    touched: &[&TypeTag],
    addresses: &[SuiAddress],
) -> Result<(), ExecutionError> {
    check_with_limits(store, touched, addresses, NO_LIMITS)
}

fn check_seizing(
    store: &InMemoryStorage,
    touched: &[&TypeTag],
    addresses: &[SuiAddress],
    seize_auths: &SeizeAuths,
) -> Result<(), ExecutionError> {
    check_with(store, touched, addresses, seize_auths, NO_LIMITS)
}

const TYPE_LIMIT: VMMemoryLimitExceededSubStatusCode =
    VMMemoryLimitExceededSubStatusCode::FREEZE_LIST_TYPE_READ_LIMIT_EXCEEDED;
const ADDRESS_LIMIT: VMMemoryLimitExceededSubStatusCode =
    VMMemoryLimitExceededSubStatusCode::FREEZE_LIST_ADDRESS_READ_LIMIT_EXCEEDED;

fn assert_read_limit(
    result: Result<(), ExecutionError>,
    limit: VMMemoryLimitExceededSubStatusCode,
) {
    let err = result.unwrap_err();
    let Some(source) = err.source() else {
        panic!("{err:?} has no source");
    };
    let vm_error = source.downcast_ref::<VMError>().unwrap();
    assert_eq!(vm_error.major_status(), StatusCode::MEMORY_LIMIT_EXCEEDED);
    assert_eq!(vm_error.sub_status(), Some(limit as u64));
}

fn split(address: SuiAddress, coin_type: &TypeTag, amount: u64) -> AccumulatorEvent {
    balance_event(address, coin_type, AccumulatorOperation::Split, amount)
}

fn merge(address: SuiAddress, coin_type: &TypeTag, amount: u64) -> AccumulatorEvent {
    balance_event(address, coin_type, AccumulatorOperation::Merge, amount)
}

fn balance_event(
    address: SuiAddress,
    coin_type: &TypeTag,
    operation: AccumulatorOperation,
    amount: u64,
) -> AccumulatorEvent {
    let balance_type = Balance::type_tag(coin_type.clone());
    AccumulatorEvent::new(
        AccumulatorRootValue::get_field_id(address, &balance_type).unwrap(),
        AccumulatorWriteV1 {
            address: AccumulatorAddress::new(address, balance_type),
            operation,
            value: AccumulatorValue::Integer(amount),
        },
    )
}

fn assert_paused(result: Result<(), ExecutionError>, coin_type: &TypeTag) {
    assert_eq!(
        result.unwrap_err().kind(),
        &ExecutionErrorKind::CoinTypeGlobalPause {
            coin_type: coin_type_name(coin_type),
        }
    );
}

fn assert_denied(result: Result<(), ExecutionError>, address: SuiAddress, coin_type: &TypeTag) {
    assert_eq!(
        result.unwrap_err().kind(),
        &ExecutionErrorKind::AddressDeniedForCoin {
            address,
            coin_type: coin_type_name(coin_type),
        }
    );
}

#[test]
fn touched_types_ignore_sui_and_zero_totals() {
    let x = SuiAddress::random_for_testing_only();
    let y = SuiAddress::random_for_testing_only();
    let (a, b, c, d) = (coin("A"), coin("B"), coin("C"), coin("D"));
    let totals = |entries: Vec<(TypeTag, u128)>| {
        entries
            .into_iter()
            .map(|(type_, total)| (Rc::new(type_), total))
            .collect::<BTreeMap<_, _>>()
    };
    let tracking = BalanceTracking {
        before: BTreeMap::from([(
            x,
            totals(vec![(GAS::type_tag(), 10), (a.clone(), 1), (c.clone(), 0)]),
        )]),
        after: BTreeMap::from([
            (y, totals(vec![(b.clone(), 2), (d.clone(), 0)])),
            (x, totals(vec![(a.clone(), 0)])),
        ]),
        addresses: BTreeSet::new(),
    };
    assert_eq!(touched_coin_types(&tracking), BTreeSet::from([&a, &b]));
}

#[test]
fn unregulated_types_pass() {
    let x = SuiAddress::random_for_testing_only();
    let (a, b) = (coin("A"), coin("B"));
    let mut objects = vec![];
    regulate(&mut objects, &b, true, &[x]);
    let store = InMemoryStorage::new(objects);
    check(&store, &[&a], &[x]).unwrap();
}

#[test]
fn paused_type_fails() {
    let x = SuiAddress::random_for_testing_only();
    let a = coin("A");
    let mut objects = vec![];
    regulate(&mut objects, &a, true, &[]);
    let store = InMemoryStorage::new(objects);
    assert_paused(check(&store, &[&a], &[x]), &a);
}

#[test]
fn pause_is_checked_before_freeze() {
    let x = SuiAddress::random_for_testing_only();
    let (a, b) = (coin("A"), coin("B"));
    let mut objects = vec![];
    regulate(&mut objects, &a, false, &[x]);
    regulate(&mut objects, &b, true, &[]);
    let store = InMemoryStorage::new(objects);
    assert_paused(check(&store, &[&a, &b], &[x]), &b);
}

#[test]
fn frozen_involved_address_fails() {
    let x = SuiAddress::random_for_testing_only();
    let y = SuiAddress::random_for_testing_only();
    let z = SuiAddress::random_for_testing_only();
    let (a, b) = (coin("A"), coin("B"));
    let mut objects = vec![];
    regulate(&mut objects, &a, false, &[x]);
    regulate(&mut objects, &b, false, &[y]);
    let store = InMemoryStorage::new(objects);
    assert_denied(check(&store, &[&a], &[x, z]), x, &a);
    // Frozen for another type, or not involved.
    check(&store, &[&a], &[y, z]).unwrap();
    check(&store, &[&b], &[x, z]).unwrap();
}

#[test]
fn no_frozen_addresses_skips_address_reads() {
    let x = SuiAddress::random_for_testing_only();
    let a = coin("A");
    let mut objects = vec![];
    regulate(&mut objects, &a, false, &[x]);
    // A stale count of zero means the address fields are never read.
    *objects.first_mut().unwrap() = field(
        CoinTypeKey::field(&a),
        CoinTypeState {
            paused: false,
            num_frozen_addresses: 0,
        },
    );
    let store = InMemoryStorage::new(objects);
    check(&store, &[&a], &[x]).unwrap();
}

#[test]
fn reads_are_counted_before_any_is_made() {
    let (x, y, z) = (
        SuiAddress::random_for_testing_only(),
        SuiAddress::random_for_testing_only(),
        SuiAddress::random_for_testing_only(),
    );
    let (a, b, c) = (coin("A"), coin("B"), coin("C"));
    let mut objects = vec![];
    regulate(&mut objects, &a, false, &[x]);
    regulate(&mut objects, &b, false, &[y]);
    regulate(&mut objects, &c, false, &[]);
    let store = InMemoryStorage::new(objects);
    // Each of the three types is read once, and the two types with frozen addresses are read for
    // each of the three addresses. Each limit fails before the frozen `x` is found.
    let touched = [&a, &b, &c];
    let addresses = [x, y, z];
    assert_read_limit(
        check_with_limits(&store, &touched, &addresses, (3, u64::MAX)),
        TYPE_LIMIT,
    );
    assert_read_limit(
        check_with_limits(&store, &touched, &addresses, (4, 6)),
        ADDRESS_LIMIT,
    );
    assert_denied(
        check_with_limits(&store, &touched, &addresses, (4, 7)),
        x,
        &a,
    );
}

#[test]
fn type_reads_are_counted_before_any_is_made() {
    let x = SuiAddress::random_for_testing_only();
    let (a, b) = (coin("A"), coin("B"));
    let mut objects = vec![];
    regulate(&mut objects, &a, true, &[]);
    let store = InMemoryStorage::new(objects);
    // The limit fails before the paused `A` is found, even though `B` is unregulated.
    assert_read_limit(
        check_with_limits(&store, &[&a, &b], &[x], (2, u64::MAX)),
        TYPE_LIMIT,
    );
    assert_paused(
        check_with_limits(&store, &[&a, &b], &[x], (3, u64::MAX)),
        &a,
    );
}

#[test]
fn reads_fail_when_each_total_reaches_its_limit() {
    let config = config_with_limits((6, 6));
    let metrics = ExecutionMetrics::new(&prometheus::Registry::new());
    let mut reads = FreezeListReads::new(&config, &metrics.limits_metrics);
    reads.add_type_reads(3).unwrap();
    reads.add_type_reads(2).unwrap();
    reads.add_address_reads(5).unwrap();
    assert_read_limit(reads.add_type_reads(1), TYPE_LIMIT);
    assert_read_limit(reads.add_address_reads(1), ADDRESS_LIMIT);
}

#[test]
fn earlier_type_reads_count_only_toward_the_type_limit() {
    let x = SuiAddress::random_for_testing_only();
    let a = coin("A");
    let mut objects = vec![];
    regulate(&mut objects, &a, false, &[x]);
    let store = InMemoryStorage::new(objects);
    let check = |limits, earlier_type_reads| {
        let config = config_with_limits(limits);
        let metrics = ExecutionMetrics::new(&prometheus::Registry::new());
        let mut reads = FreezeListReads::new(&config, &metrics.limits_metrics);
        reads.add_type_reads(earlier_type_reads).unwrap();
        check_touched_types(
            &store,
            VERSION,
            &BTreeSet::from([&a]),
            &BTreeSet::from([x]),
            &SeizeAuths::new(),
            &mut reads,
        )
    };
    // One type read and one address read follow the earlier reads.
    assert_read_limit(check((3, u64::MAX), 2), TYPE_LIMIT);
    assert_denied(check((4, 2), 2), x, &a);
}

#[test]
fn seize_exempts_only_its_address_and_type() {
    let x = SuiAddress::random_for_testing_only();
    let y = SuiAddress::random_for_testing_only();
    let (a, b) = (coin("A"), coin("B"));
    let mut objects = vec![];
    regulate(&mut objects, &a, false, &[x, y]);
    regulate(&mut objects, &b, false, &[x]);
    let store = InMemoryStorage::new(objects);
    let seize_auths = SeizeAuths::from([(x, a.clone())]);
    check_seizing(&store, &[&a], &[x], &seize_auths).unwrap();
    assert_denied(check_seizing(&store, &[&a], &[x, y], &seize_auths), y, &a);
    assert_denied(check_seizing(&store, &[&b], &[x], &seize_auths), x, &b);
}

#[test]
fn address_balance_seize_splits_are_limited_by_the_reservation() {
    let (x, y) = (
        SuiAddress::random_for_testing_only(),
        SuiAddress::random_for_testing_only(),
    );
    let (a, b) = (coin("A"), coin("B"));
    let seize_auths = SeizeAuths::from([(x, a.clone()), (y, a.clone())]);
    let seizes = AddressBalanceSeizes::from([(x, 10)]);
    let check = |events: Vec<AccumulatorEvent>| {
        check_address_balance_seizes(&seize_auths, &seizes, &events)
    };
    check(vec![]).unwrap();
    check(vec![split(x, &a, 4), split(x, &a, 6)]).unwrap();
    check(vec![split(x, &a, 10), merge(x, &a, 5), split(x, &b, 5)]).unwrap();
    assert_denied(check(vec![split(x, &a, 10), split(x, &a, 1)]), x, &a);
    // A SeizeAuth without an address balance seize allows no Splits of its type.
    check(vec![merge(y, &a, 5), split(y, &b, 5)]).unwrap();
    assert_denied(check(vec![split(y, &a, 1)]), y, &a);
    assert_denied(check(vec![split(y, &a, 0)]), y, &a);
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

struct SeizeFixture {
    sender: SuiAddress,
    owner: SuiAddress,
    coin_type: TypeTag,
    coin: Object,
    inputs: BTreeMap<ObjectID, Object>,
}

impl SeizeFixture {
    /// An address-owned coin, and a sender-owned SeizeAuth for each of `frozen`.
    fn new(frozen: impl Fn(SuiAddress, &Object) -> Vec<SuiAddress>) -> Self {
        Self::owned_as(Owner::AddressOwner, frozen)
    }

    /// A coin with owner `coin_owner(owner)`, and a sender-owned SeizeAuth for each of
    /// `frozen(owner, coin)`.
    fn owned_as(
        coin_owner: impl Fn(SuiAddress) -> Owner,
        frozen: impl Fn(SuiAddress, &Object) -> Vec<SuiAddress>,
    ) -> Self {
        let sender = SuiAddress::random_for_testing_only();
        let owner = SuiAddress::random_for_testing_only();
        let coin_type = coin("A");
        let coin = Object::new_move(
            MoveObject::new_coin(
                coin_type.clone(),
                SequenceNumber::from_u64(1),
                ObjectID::random(),
                10,
            ),
            coin_owner(owner),
            TransactionDigest::genesis_marker(),
        );
        let mut inputs = BTreeMap::from([(coin.id(), coin.clone())]);
        for addr in frozen(owner, &coin) {
            let auth = seize_auth(&coin_type, addr, sender);
            inputs.insert(auth.id(), auth);
        }
        Self {
            sender,
            owner,
            coin_type,
            coin,
            inputs,
        }
    }

    fn by_owner() -> Self {
        Self::new(|owner, _| vec![owner])
    }

    fn seized_coins(&self) -> SeizedCoins {
        self.seized_coins_in(SEIZE_EPOCH)
    }

    fn seized_coins_in(&self, epoch: EpochId) -> SeizedCoins {
        let seize_auths = sender_seize_auths(self.sender, epoch, self.inputs.values());
        seized_coins(&seize_auths, self.sender, self.inputs.values()).unwrap()
    }
}

#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "An object is an input at most once")
)]
fn duplicate_seized_coin_is_an_invariant_violation() {
    let f = SeizeFixture::by_owner();
    let seize_auths = sender_seize_auths(f.sender, SEIZE_EPOCH, f.inputs.values());
    let error = seized_coins(&seize_auths, f.sender, [&f.coin, &f.coin]).unwrap_err();
    assert_eq!(error.kind(), &ExecutionErrorKind::InvariantViolation);
}

#[test]
fn unauthorized_coins_are_not_seized_coins() {
    // No SeizeAuth for the owner, or one owned by someone other than the sender.
    let none = SeizeFixture::new(|_, _| vec![]);
    assert!(none.seized_coins().is_empty());

    let mut foreign = SeizeFixture::by_owner();
    for input in foreign.inputs.values_mut() {
        if input.id() != foreign.coin.id() {
            input.owner = Owner::AddressOwner(foreign.owner);
        }
    }
    assert!(foreign.seized_coins().is_empty());

    let mut sender_owned = SeizeFixture::by_owner();
    sender_owned
        .inputs
        .get_mut(&sender_owned.coin.id())
        .unwrap()
        .owner = Owner::AddressOwner(sender_owned.sender);
    assert!(sender_owned.seized_coins().is_empty());
}

#[test]
fn seize_auths_authorize_coins_only_after_the_freeze_epoch() {
    let f = SeizeFixture::new(|_, _| vec![]);
    let mut inputs = f.inputs.clone();
    let auth = seize_auth_at(&f.coin_type, f.owner, f.sender, 5);
    inputs.insert(auth.id(), auth);
    let f = SeizeFixture { inputs, ..f };
    for epoch in [4, 5] {
        assert!(f.seized_coins_in(epoch).is_empty());
    }
    assert_eq!(f.seized_coins_in(6), SeizedCoins::from([f.coin.id()]));
}

fn consensus_owned(owner: SuiAddress) -> Owner {
    Owner::ConsensusAddressOwner {
        start_version: SequenceNumber::from_u64(1),
        owner,
    }
}

fn shared(_: SuiAddress) -> Owner {
    Owner::Shared {
        initial_shared_version: SequenceNumber::from_u64(1),
    }
}

#[test]
fn seizable_owner_kinds() {
    for coin_owner in [Owner::AddressOwner, consensus_owned] {
        for frozen in [
            |owner, _: &Object| vec![owner],
            |_, coin: &Object| vec![coin.id().into()],
        ] {
            let f = SeizeFixture::owned_as(coin_owner, frozen);
            assert_eq!(f.seized_coins(), SeizedCoins::from([f.coin.id()]));
        }
    }

    let f = SeizeFixture::owned_as(shared, |owner, _| vec![owner]);
    assert!(f.seized_coins().is_empty());
    let f = SeizeFixture::owned_as(shared, |_, coin| vec![coin.id().into()]);
    assert_eq!(f.seized_coins(), SeizedCoins::from([f.coin.id()]));

    for coin_owner in [|_| Owner::Immutable, Owner::ObjectOwner] {
        let f = SeizeFixture::owned_as(coin_owner, |owner, coin| vec![owner, coin.id().into()]);
        assert!(f.seized_coins().is_empty());
    }
}
