// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::base_types::{EpochId, SuiAddress};
use crate::coin::COIN_MODULE_NAME;
use crate::config::{Config, Setting};
use crate::deny_list_v1::{
    DENY_LIST_COIN_TYPE_INDEX, DENY_LIST_MODULE, addresses_by_coin_type_for_denylist_check,
};
use crate::dynamic_field::{DOFWrapper, get_dynamic_field_from_store};
use crate::error::{ExecutionError, SuiResult, UserInputError};
use crate::execution_status::ExecutionErrorKind;
use crate::gas_coin::GAS;
use crate::id::UID;
use crate::storage::{DenyListResult, ObjectStore};
use crate::transaction::{CheckedInputObjects, ReceivingObjects};
use crate::{
    MoveTypeTagTrait, SUI_DENY_LIST_OBJECT_ID, SUI_FRAMEWORK_ADDRESS, SUI_FRAMEWORK_PACKAGE_ID,
};
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub const CONFIG_SETTING_DYNAMIC_FIELD_SIZE_FOR_GAS: usize = 1000;
pub const DENY_CAP_V2_STRUCT_NAME: &IdentStr = ident_str!("DenyCapV2");

/// Rust representation of the Move type 0x2::coin::DenyCapV2.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct DenyCapV2 {
    pub id: UID,
    pub allow_global_pause: bool,
}

impl DenyCapV2 {
    pub fn is_deny_cap_v2(other: &StructTag) -> bool {
        other.address == SUI_FRAMEWORK_ADDRESS
            && other.module.as_ident_str() == COIN_MODULE_NAME
            && other.name.as_ident_str() == DENY_CAP_V2_STRUCT_NAME
    }
}

/// Rust representation of the Move type 0x2::deny_list::ConfigKey.
#[derive(Debug, Serialize, Deserialize, Clone)]
struct ConfigKey {
    per_type_index: u64,
    per_type_key: Vec<u8>,
}

impl ConfigKey {
    pub fn type_() -> StructTag {
        StructTag {
            address: SUI_FRAMEWORK_PACKAGE_ID.into(),
            module: DENY_LIST_MODULE.to_owned(),
            name: ident_str!("ConfigKey").to_owned(),
            type_params: vec![],
        }
    }
}

impl MoveTypeTagTrait for ConfigKey {
    fn get_type_tag() -> TypeTag {
        TypeTag::Struct(Box::new(Self::type_()))
    }
}

/// Rust representation of the Move type 0x2::deny_list::AddressKey.
#[derive(Debug, Serialize, Deserialize, Clone)]
struct AddressKey(SuiAddress);

impl AddressKey {
    pub fn type_() -> StructTag {
        StructTag {
            address: SUI_FRAMEWORK_PACKAGE_ID.into(),
            module: DENY_LIST_MODULE.to_owned(),
            name: ident_str!("AddressKey").to_owned(),
            type_params: vec![],
        }
    }
}

impl MoveTypeTagTrait for AddressKey {
    fn get_type_tag() -> TypeTag {
        TypeTag::Struct(Box::new(Self::type_()))
    }
}

/// Rust representation of the Move type 0x2::deny_list::GlobalPauseKey.
/// There is no u8 in the Move definition, however empty structs in Move
/// are represented as a single byte 0 in the serialized data.
#[derive(Debug, Serialize, Deserialize, Clone)]
struct GlobalPauseKey(bool);

impl GlobalPauseKey {
    pub fn new() -> Self {
        Self(false)
    }
    pub fn type_() -> StructTag {
        StructTag {
            address: SUI_FRAMEWORK_PACKAGE_ID.into(),
            module: DENY_LIST_MODULE.to_owned(),
            name: ident_str!("GlobalPauseKey").to_owned(),
            type_params: vec![],
        }
    }
}

impl MoveTypeTagTrait for GlobalPauseKey {
    fn get_type_tag() -> TypeTag {
        TypeTag::Struct(Box::new(Self::type_()))
    }
}

/// Skips the coin types for which `is_migrated` holds, without reading their deny lists.
///
/// A coin type migrated to `sui::coin_regulation` is regulated by the FreezeList instead of the
/// deny list, so its deny list entries no longer apply. `is_migrated` takes the coin type's
/// `type_name` string.
pub fn check_coin_deny_list_v2_during_signing(
    sender: SuiAddress,
    input_objects: &CheckedInputObjects,
    receiving_objects: &ReceivingObjects,
    funds_withdrawals: BTreeSet<(SuiAddress, String)>,
    object_store: &dyn ObjectStore,
    is_migrated: impl Fn(&str) -> SuiResult<bool>,
) -> SuiResult {
    let addresses_by_coin_type = addresses_by_coin_type_for_denylist_check(
        sender,
        input_objects,
        receiving_objects,
        funds_withdrawals,
    );
    check_coin_deny_list_v2_for_addresses(addresses_by_coin_type, object_store)
}

/// Checks that no coin type is paused, and that no address is in the v2 deny list of the coin
/// type it is listed under. Reads the newest settings, as at signing.
pub fn check_coin_deny_list_v2_for_addresses(
    addresses_by_coin_type: BTreeMap<String, BTreeSet<SuiAddress>>,
    object_store: &dyn ObjectStore,
) -> UserInputResult {
    for (coin_type, addresses) in addresses_by_coin_type {
        if is_migrated(&coin_type)? {
            continue;
        }
        let Some(deny_list) = get_per_type_coin_deny_list_v2(&coin_type, object_store) else {
            continue;
        };
        if check_global_pause(&deny_list, object_store, None) {
            return Err(UserInputError::CoinTypeGlobalPause { coin_type }.into());
        }
        if let Some(address) = addresses.into_iter().find(|address| {
            check_address_denied_by_config(&deny_list, *address, object_store, None)
        }) {
            return Err(UserInputError::AddressDeniedForCoin { address, coin_type }.into());
        }
    }
    Ok(())
}

/// Returns 1) whether the coin deny list check passed,
///         2) the deny lists checked
///         2) the number of regulated coin owners checked.
pub fn check_coin_deny_list_v2_during_execution(
    receiving_funds_type_and_owners: BTreeMap<TypeTag, BTreeSet<SuiAddress>>,
    cur_epoch: EpochId,
    object_store: &dyn ObjectStore,
) -> DenyListResult {
    let non_gas_coin_owners = receiving_funds_type_and_owners
        .into_iter()
        .filter_map(|(ty, owners)| {
            if GAS::is_gas_type(&ty) {
                None
            } else {
                Some((ty.to_canonical_string(false), owners))
            }
        })
        .collect::<BTreeMap<_, _>>();
    let num_non_gas_coin_owners = non_gas_coin_owners.values().map(|v| v.len() as u64).sum();
    let regulated_coin_owners = non_gas_coin_owners
        .into_iter()
        .filter_map(|(coin_type, owners)| {
            let deny_list_config = get_per_type_coin_deny_list_v2(&coin_type, object_store)?;
            Some((coin_type, (deny_list_config, owners)))
        })
        .collect::<BTreeMap<_, _>>();
    let result = check_new_regulated_coin_owners(regulated_coin_owners, cur_epoch, object_store);
    // `num_non_gas_coin_owners` is used to charge for gas. As such we must be extremely careful
    // to not use a number that is not consistent across all validators. For example, relying on
    // the number of coins with a deny list is _not_ consistent since the deny list is created
    // on the first addition to the deny list. But the total number of coins/owners denied would
    // be consistent since we rely on the results from the last epoch (i.e. relying on the Config's
    // internal invariants)
    DenyListResult {
        result,
        num_non_gas_coin_owners,
    }
}

fn check_new_regulated_coin_owners(
    new_regulated_coin_owners: BTreeMap<String, (Config, BTreeSet<SuiAddress>)>,
    cur_epoch: EpochId,
    object_store: &dyn ObjectStore,
) -> Result<(), ExecutionError> {
    for (coin_type, (deny_list, owners)) in new_regulated_coin_owners {
        if check_global_pause(&deny_list, object_store, Some(cur_epoch)) {
            return Err(ExecutionError::new(
                ExecutionErrorKind::CoinTypeGlobalPause { coin_type },
                None,
            ));
        }
        for owner in owners {
            if check_address_denied_by_config(&deny_list, owner, object_store, Some(cur_epoch)) {
                return Err(ExecutionError::new(
                    ExecutionErrorKind::AddressDeniedForCoin {
                        address: owner,
                        coin_type,
                    },
                    None,
                ));
            }
        }
    }
    Ok(())
}

pub fn get_per_type_coin_deny_list_v2(
    coin_type: &String,
    object_store: &dyn ObjectStore,
) -> Option<Config> {
    let config_key = DOFWrapper {
        name: ConfigKey {
            per_type_index: DENY_LIST_COIN_TYPE_INDEX,
            per_type_key: coin_type.as_bytes().to_vec(),
        },
    };
    // TODO: Consider caching the config object UID to avoid repeat deserialization.
    let config: Config =
        get_dynamic_field_from_store(object_store, SUI_DENY_LIST_OBJECT_ID, &config_key).ok()?;
    Some(config)
}

pub fn check_address_denied_by_config(
    deny_config: &Config,
    address: SuiAddress,
    object_store: &dyn ObjectStore,
    cur_epoch: Option<EpochId>,
) -> bool {
    let address_key = AddressKey(address);
    read_config_setting(object_store, deny_config, address_key, cur_epoch).unwrap_or(false)
}

pub fn check_global_pause(
    deny_config: &Config,
    object_store: &dyn ObjectStore,
    cur_epoch: Option<EpochId>,
) -> bool {
    let global_pause_key = GlobalPauseKey::new();
    read_config_setting(object_store, deny_config, global_pause_key, cur_epoch).unwrap_or(false)
}

/// Fetches the setting from a particular config.
/// Reads the value of the setting, giving `newer_value` if the current epoch is greater than
/// `newer_value_epoch`, and `older_value_opt` otherwise.
/// If `cur_epoch` is `None`, the `newer_value` is always returned.
fn read_config_setting<K, V>(
    object_store: &dyn ObjectStore,
    config: &Config,
    setting_name: K,
    cur_epoch: Option<EpochId>,
) -> Option<V>
where
    K: Clone + MoveTypeTagTrait + Serialize + DeserializeOwned + fmt::Debug,
    V: Clone + Serialize + DeserializeOwned + fmt::Debug,
{
    let setting: Setting<V> = {
        match get_dynamic_field_from_store(object_store, *config.id.object_id(), &setting_name) {
            Ok(setting) => setting,
            Err(_) => return None,
        }
    };
    setting.read_value(cur_epoch).cloned()
}

#[cfg(test)]
#[path = "unit_tests/deny_list_v2_tests.rs"]
mod deny_list_v2_tests;
