// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Rust bindings for `sui::coin_regulation`.
//!
//! Per-type and per-address state are dynamic fields directly on the `FreezeList` (0xcf), so each
//! field ID is a pure function of the coin type, or of the coin type and address. Execution reads
//! them bounded by the FreezeList version assigned to the transaction; signing reads the latest.

use crate::balance::Balance;
use crate::base_types::{EpochId, ObjectID, SequenceNumber, SuiAddress};
use crate::collection_types::VecSet;
use crate::dynamic_field::DynamicFieldKey;
use crate::error::SuiResult;
use crate::id::UID;
use crate::object::{Object, Owner};
use crate::storage::{ObjectStore, RuntimeObjectResolver};
use crate::{MoveTypeTagTrait, SUI_FRAMEWORK_ADDRESS, SUI_FREEZE_LIST_OBJECT_ID};
use move_core_types::account_address::AccountAddress;
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use mysten_common::debug_fatal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const COIN_REGULATION_MODULE_NAME: &IdentStr = ident_str!("coin_regulation");
pub const SEIZE_AUTH_STRUCT_NAME: &IdentStr = ident_str!("SeizeAuth");
pub const RESOLVED_SEIZE_AUTH_STRUCT: (&AccountAddress, &IdentStr, &IdentStr) = (
    &SUI_FRAMEWORK_ADDRESS,
    COIN_REGULATION_MODULE_NAME,
    SEIZE_AUTH_STRUCT_NAME,
);
const COIN_TYPE_KEY_STRUCT_NAME: &IdentStr = ident_str!("CoinTypeKey");
const FROZEN_ADDRESS_KEY_STRUCT_NAME: &IdentStr = ident_str!("FrozenAddressKey");

/// Mirror of the Move struct `sui::coin_regulation::CoinTypeKey<T>`, an empty struct, which the
/// compiler gives one `bool` field.
#[derive(Debug, Default, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct CoinTypeKey {
    dummy_field: bool,
}

/// Mirror of the Move struct `sui::coin_regulation::CoinTypeState`.
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct CoinTypeState {
    pub paused: bool,
    pub num_frozen_addresses: u64,
}

/// Mirror of the Move struct `sui::coin_regulation::FrozenAddressKey<T>`.
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct FrozenAddressKey {
    pub frozen_address: SuiAddress,
}

/// Mirror of the Move struct `sui::coin_regulation::FrozenAddressState`.
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct FrozenAddressState {
    pub seize_auths: VecSet<ObjectID>,
    pub frozen_epoch: u64,
    pub unfreeze_lock: UnfreezeLock,
}

/// Mirror of the Move enum `sui::coin_regulation::UnfreezeLock`.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, Eq, PartialEq)]
pub enum UnfreezeLock {
    None,
    UntilEpoch(u64),
    Permanent,
}

/// Mirror of the Move struct `sui::coin_regulation::SeizeAuth<T>`.
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct SeizeAuth {
    pub id: UID,
    pub frozen_address: SuiAddress,
    pub frozen_epoch: u64,
}

fn coin_regulation_struct(name: &IdentStr, type_params: Vec<TypeTag>) -> StructTag {
    StructTag {
        address: SUI_FRAMEWORK_ADDRESS,
        module: COIN_REGULATION_MODULE_NAME.to_owned(),
        name: name.to_owned(),
        type_params,
    }
}

impl MoveTypeTagTrait for CoinTypeState {
    fn get_type_tag() -> TypeTag {
        TypeTag::Struct(Box::new(coin_regulation_struct(
            ident_str!("CoinTypeState"),
            vec![],
        )))
    }
}

impl MoveTypeTagTrait for FrozenAddressState {
    fn get_type_tag() -> TypeTag {
        TypeTag::Struct(Box::new(coin_regulation_struct(
            ident_str!("FrozenAddressState"),
            vec![],
        )))
    }
}

impl SeizeAuth {
    pub fn type_(coin_type: TypeTag) -> StructTag {
        coin_regulation_struct(SEIZE_AUTH_STRUCT_NAME, vec![coin_type])
    }

    pub fn is_seize_auth(s: &StructTag) -> bool {
        s.address == SUI_FRAMEWORK_ADDRESS
            && s.module.as_ident_str() == COIN_REGULATION_MODULE_NAME
            && s.name.as_ident_str() == SEIZE_AUTH_STRUCT_NAME
            && s.type_params.len() == 1
    }
}

#[cfg(any(test, feature = "testing"))]
impl SeizeAuth {
    /// A `SeizeAuth<coin_type>` object owned by `owner`, for a freeze of `frozen_address` in
    /// `frozen_epoch`.
    pub fn object_for_testing(
        coin_type: TypeTag,
        frozen_address: SuiAddress,
        frozen_epoch: EpochId,
        owner: Owner,
    ) -> Object {
        let contents = bcs::to_bytes(&Self {
            id: UID::new(ObjectID::random()),
            frozen_address,
            frozen_epoch,
        })
        .unwrap();
        // A SeizeAuth has no `store` ability, so it has no public transfer.
        let object = unsafe {
            crate::object::MoveObject::new_from_execution_with_limit(
                Self::type_(coin_type).into(),
                false,
                crate::object::OBJECT_START_VERSION,
                contents,
                256,
            )
        }
        .unwrap();
        Object::new_move(
            object,
            owner,
            crate::digests::TransactionDigest::genesis_marker(),
        )
    }
}

/// The `type_name::with_defining_ids` string of `coin_type`, as errors name coin types.
pub fn coin_type_name(coin_type: &TypeTag) -> String {
    coin_type.to_canonical_string(/* with_prefix */ false)
}

pub type FreezeListField<K> = DynamicFieldKey<ObjectID, K>;

/// The FreezeList field keyed by `key`, whose type is `name<coin_type>`. The keys are phantom in
/// the coin type, so it appears only in the key's type tag.
fn freeze_list_field<K>(name: &IdentStr, coin_type: &TypeTag, key: K) -> FreezeListField<K> {
    let key_type = coin_regulation_struct(name, vec![coin_type.clone()]);
    DynamicFieldKey(
        SUI_FREEZE_LIST_OBJECT_ID,
        key,
        TypeTag::Struct(Box::new(key_type)),
    )
}

impl CoinTypeKey {
    pub fn field(coin_type: &TypeTag) -> FreezeListField<Self> {
        freeze_list_field(COIN_TYPE_KEY_STRUCT_NAME, coin_type, Self::default())
    }

    pub fn field_id(coin_type: &TypeTag) -> SuiResult<ObjectID> {
        Self::field(coin_type).object_id()
    }
}

impl FrozenAddressKey {
    pub fn field(coin_type: &TypeTag, frozen_address: SuiAddress) -> FreezeListField<Self> {
        freeze_list_field(
            FROZEN_ADDRESS_KEY_STRUCT_NAME,
            coin_type,
            Self { frozen_address },
        )
    }

    pub fn field_id(coin_type: &TypeTag, frozen_address: SuiAddress) -> SuiResult<ObjectID> {
        Self::field(coin_type, frozen_address).object_id()
    }
}

/// Reads `field` as of FreezeList version `freeze_list_version`.
fn load_bounded<K, V>(
    resolver: &dyn RuntimeObjectResolver,
    freeze_list_version: SequenceNumber,
    field: FreezeListField<K>,
) -> SuiResult<Option<V>>
where
    K: Serialize + DeserializeOwned + std::fmt::Debug,
    V: Serialize + DeserializeOwned,
{
    field
        .into_id_with_bound(freeze_list_version)?
        .load_object(resolver)?
        .map(|field| field.load_value::<V>())
        .transpose()
}

/// `None` means `coin_type` is not regulated by the FreezeList.
pub fn get_coin_type_state(
    resolver: &dyn RuntimeObjectResolver,
    freeze_list_version: SequenceNumber,
    coin_type: &TypeTag,
) -> SuiResult<Option<CoinTypeState>> {
    load_bounded(resolver, freeze_list_version, CoinTypeKey::field(coin_type))
}

/// Whether `coin_type` has a `CoinTypeKey` as of FreezeList version `freeze_list_version`.
///
/// A coin type gets one when it migrates from its `DenyCapV2` or its `ComplianceCap` first freezes
/// or pauses it. From then on the FreezeList alone regulates it, and its legacy deny list is ignored.
pub fn has_coin_type_state(
    resolver: &dyn RuntimeObjectResolver,
    freeze_list_version: SequenceNumber,
    coin_type: &TypeTag,
) -> SuiResult<bool> {
    CoinTypeKey::field(coin_type)
        .into_id_with_bound(freeze_list_version)?
        .exists(resolver)
}

/// Whether `addr` is frozen for `coin_type` as of FreezeList version `freeze_list_version`.
pub fn is_address_frozen(
    resolver: &dyn RuntimeObjectResolver,
    freeze_list_version: SequenceNumber,
    coin_type: &TypeTag,
    addr: SuiAddress,
) -> SuiResult<bool> {
    FrozenAddressKey::field(coin_type, addr)
        .into_id_with_bound(freeze_list_version)?
        .exists(resolver)
}

/// The latest `CoinTypeState` of `coin_type`, or `None` if the FreezeList does not regulate it.
pub fn get_latest_coin_type_state(
    store: &dyn ObjectStore,
    coin_type: &TypeTag,
) -> SuiResult<Option<CoinTypeState>> {
    CoinTypeKey::field(coin_type)
        .into_unbounded_id()?
        .load_object(store)
        .map(|field| field.load_value())
        .transpose()
}

pub fn has_latest_coin_type_state(store: &dyn ObjectStore, coin_type: &TypeTag) -> SuiResult<bool> {
    Ok(CoinTypeKey::field(coin_type)
        .into_unbounded_id()?
        .exists(store))
}

/// Whether `addr` is frozen for `coin_type` in the latest FreezeList.
pub fn is_latest_address_frozen(
    store: &dyn ObjectStore,
    coin_type: &TypeTag,
    addr: SuiAddress,
) -> SuiResult<bool> {
    Ok(FrozenAddressKey::field(coin_type, addr)
        .into_unbounded_id()?
        .exists(store))
}

/// Whether `object` is a `SeizeAuth<T>` for `frozen_address`, where `balance_type` is `Balance<T>`.
pub fn is_seize_auth_for(
    object: &Object,
    frozen_address: SuiAddress,
    balance_type: &TypeTag,
) -> bool {
    let Some(coin_type) = Balance::maybe_get_balance_type_param(balance_type) else {
        return false;
    };
    let Some((auth_coin_type, frozen, _)) = parse_seize_auth(object) else {
        return false;
    };
    frozen == frozen_address && *auth_coin_type == coin_type
}

/// The `T` of each usable `SeizeAuth<T>`, by its frozen address. A SeizeAuth lifts its frozen
/// address's freeze for `T`. Signing allows one SeizeAuth per frozen address in a transaction.
pub type SeizeAuths = BTreeMap<SuiAddress, TypeTag>;

/// The SeizeAuths in `inputs` that `sender` owns and can use in `epoch`. Only an address-owned
/// SeizeAuth counts: a consensus one can be unavailable at execution, and the certificate checks
/// treat a missing SeizeAuth as fatal.
pub fn sender_seize_auths<'a>(
    sender: SuiAddress,
    epoch: EpochId,
    inputs: impl IntoIterator<Item = &'a Object>,
) -> SeizeAuths {
    let mut seize_auths = SeizeAuths::new();
    for input in inputs {
        if input.owner != Owner::AddressOwner(sender) {
            continue;
        }
        let Some((coin_type, frozen_address, frozen_epoch)) = parse_seize_auth(input) else {
            continue;
        };
        // See `check_seize_auth_inputs` for why a SeizeAuth waits an epoch.
        if frozen_epoch < epoch {
            let prev = seize_auths.insert(frozen_address, coin_type.clone());
            debug_assert!(
                prev.is_none(),
                "Signing allows one SeizeAuth per frozen address"
            );
        }
    }
    seize_auths
}

/// The SeizeAuth address that lets `sender` seize `object`, a `Coin<T>` that `sender` does not
/// own: its owner or its ID, whichever has a `SeizeAuth<T>`.
pub fn seized_coin_address(
    seize_auths: &SeizeAuths,
    sender: SuiAddress,
    object: &Object,
) -> Option<SuiAddress> {
    let owner = match &object.owner {
        Owner::AddressOwner(owner) | Owner::ConsensusAddressOwner { owner, .. } => {
            if *owner == sender {
                return None;
            }
            Some(*owner)
        }
        // Any sender can use a shared coin, so only its ID can be seized.
        Owner::Shared { .. } => None,
        Owner::ObjectOwner(_) | Owner::Immutable | Owner::Party { .. } => return None,
    };
    let coin_type = object.coin_type_maybe()?;
    let has_seize_auth =
        |address: &SuiAddress| seize_auths.get(address).is_some_and(|t| *t == coin_type);
    if let Some(owner) = owner
        && has_seize_auth(&owner)
    {
        return Some(owner);
    }
    let id = SuiAddress::from(object.id());
    if has_seize_auth(&id) {
        return Some(id);
    }
    None
}

/// Returns the `T`, frozen address, and `frozen_epoch` of a `SeizeAuth<T>` object, or `None` for any
/// other object. Does not check the object's owner.
pub fn parse_seize_auth(object: &Object) -> Option<(&TypeTag, SuiAddress, EpochId)> {
    let move_obj = object.data.try_as_move()?;
    let tag = move_obj.type_().other()?;
    if !SeizeAuth::is_seize_auth(tag) {
        return None;
    }
    let [coin_type] = tag.type_params.as_slice() else {
        return None;
    };
    let Ok(auth) = bcs::from_bytes::<SeizeAuth>(move_obj.contents()) else {
        debug_fatal!(
            "seize auth {} did not match the `SeizeAuth` rust type",
            object.id()
        );
        return None;
    };
    Some((coin_type, auth.frozen_address, auth.frozen_epoch))
}

#[cfg(test)]
#[path = "unit_tests/coin_regulation_tests.rs"]
mod coin_regulation_tests;
