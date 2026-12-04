// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Enforces `sui::coin_regulation` pauses, address freezes, and seizes on an executed PTB.
//!
//! State is read at the FreezeList version assigned to the transaction, so a transaction never sees
//! its own FreezeList writes. The reads are not charged for gas, so `FreezeListReads` caps them.

use crate::{error::convert_vm_error_impl, execution_value::ExecutionState};
use move_binary_format::{errors::Location, partial_vm_error};
use std::collections::{BTreeMap, BTreeSet};
use sui_move_natives::object_runtime::BalanceTracking;
use sui_protocol_config::{LimitThresholdCrossed, ProtocolConfig, check_limit_by_meter};
use sui_types::{
    TypeTag,
    accumulator_event::AccumulatorEvent,
    balance::Balance,
    base_types::{ObjectID, SequenceNumber, SuiAddress},
    coin_regulation::{
        SeizeAuths, coin_type_name, get_coin_type_state, has_coin_type_state, is_address_frozen,
        seized_coin_address,
    },
    effects::{AccumulatorOperation, AccumulatorValue},
    error::{ExecutionError, SuiError, VMMemoryLimitExceededSubStatusCode},
    execution_status::ExecutionErrorKind,
    gas_coin::GAS,
    metrics::LimitsMetrics,
    object::Object,
    storage::RuntimeObjectResolver,
};

/// The reservation of each address balance seize, by frozen address. Signing allows one per frozen
/// address.
pub(crate) type AddressBalanceSeizes = BTreeMap<SuiAddress, u128>;

/// The coin inputs that the sender seizes. The sender may use a seized coin as if it owned it.
pub(crate) type SeizedCoins = BTreeSet<ObjectID>;

/// Fails if the transaction touches a paused coin type, or a coin type for which an involved
/// address is frozen and no SeizeAuth lifts the freeze. The coin types of declared withdrawals are
/// touched whether or not they are redeemed.
pub(crate) fn check(
    state_view: &dyn ExecutionState,
    tracking: &BalanceTracking,
    withdrawal_coin_types: &BTreeSet<TypeTag>,
    seize_auths: &SeizeAuths,
    reads: &mut FreezeListReads<'_>,
) -> Result<(), ExecutionError> {
    let mut touched = touched_coin_types(tracking);
    touched.extend(
        withdrawal_coin_types
            .iter()
            .filter(|coin_type| !GAS::is_gas_type(coin_type)),
    );
    if touched.is_empty() {
        return Ok(());
    }
    // Replay from effects assigns no version when the original execution never loaded it.
    let Some(freeze_list_version) = state_view.freeze_list_version() else {
        return Ok(());
    };
    check_touched_types(
        state_view,
        freeze_list_version,
        &touched,
        &tracking.addresses,
        seize_auths,
        reads,
    )
}

/// Counts a transaction's FreezeList reads against `max_freeze_list_type_reads` and
/// `max_freeze_list_address_reads`.
pub(crate) struct FreezeListReads<'a> {
    protocol_config: &'a ProtocolConfig,
    metrics: &'a LimitsMetrics,
    type_reads: u64,
    address_reads: u64,
}

impl<'a> FreezeListReads<'a> {
    pub(crate) fn new(protocol_config: &'a ProtocolConfig, metrics: &'a LimitsMetrics) -> Self {
        Self {
            protocol_config,
            metrics,
            type_reads: 0,
            address_reads: 0,
        }
    }

    /// Adds per-type `reads` before they are made. Fails with `MEMORY_LIMIT_EXCEEDED` if the total
    /// reaches `max_freeze_list_type_reads`.
    pub(crate) fn add_type_reads(&mut self, reads: u64) -> Result<(), ExecutionError> {
        self.type_reads = self.type_reads.saturating_add(reads);
        let limit = self.protocol_config.max_freeze_list_type_reads();
        // Only user transactions are checked, so there is no separate system transaction limit.
        if let LimitThresholdCrossed::Hard(_, lim) = check_limit_by_meter!(
            true,
            self.type_reads,
            limit,
            limit,
            self.metrics.excessive_freeze_list_type_reads
        ) {
            return Err(read_limit_error(
                lim,
                "coin type",
                VMMemoryLimitExceededSubStatusCode::FREEZE_LIST_TYPE_READ_LIMIT_EXCEEDED,
            ));
        }
        Ok(())
    }

    /// Adds per-address `reads` before they are made. Fails with `MEMORY_LIMIT_EXCEEDED` if the
    /// total reaches `max_freeze_list_address_reads`.
    pub(crate) fn add_address_reads(&mut self, reads: u64) -> Result<(), ExecutionError> {
        self.address_reads = self.address_reads.saturating_add(reads);
        let limit = self.protocol_config.max_freeze_list_address_reads();
        if let LimitThresholdCrossed::Hard(_, lim) = check_limit_by_meter!(
            true,
            self.address_reads,
            limit,
            limit,
            self.metrics.excessive_freeze_list_address_reads
        ) {
            return Err(read_limit_error(
                lim,
                "address",
                VMMemoryLimitExceededSubStatusCode::FREEZE_LIST_ADDRESS_READ_LIMIT_EXCEEDED,
            ));
        }
        Ok(())
    }
}

fn read_limit_error(
    limit: u128,
    kind: &str,
    sub_status: VMMemoryLimitExceededSubStatusCode,
) -> ExecutionError {
    let error = partial_vm_error!(
        MEMORY_LIMIT_EXCEEDED,
        "Making {} or more FreezeList {} reads is not allowed",
        limit,
        kind
    )
    .with_sub_status(sub_status as u64)
    .finish(Location::Undefined);
    // An error without a module location needs no module or function resolution.
    convert_vm_error_impl(error, &|id| id.clone(), &|_, _| None)
}

/// The non-SUI coin types with a nonzero total before or after execution.
pub(crate) fn touched_coin_types(tracking: &BalanceTracking) -> BTreeSet<&TypeTag> {
    tracking
        .before
        .values()
        .chain(tracking.after.values())
        .flatten()
        .filter(|(type_, total)| **total != 0 && !GAS::is_gas_type(type_))
        .map(|(type_, _)| &**type_)
        .collect()
}

/// Checks every touched type for a pause before checking any for a frozen address.
pub(crate) fn check_touched_types(
    resolver: &dyn RuntimeObjectResolver,
    freeze_list_version: SequenceNumber,
    touched: &BTreeSet<&TypeTag>,
    addresses: &BTreeSet<SuiAddress>,
    seize_auths: &SeizeAuths,
    reads: &mut FreezeListReads<'_>,
) -> Result<(), ExecutionError> {
    reads.add_type_reads(touched.len() as u64)?;
    let mut with_frozen_addresses = vec![];
    for coin_type in touched {
        let Some(state) =
            get_coin_type_state(resolver, freeze_list_version, coin_type).map_err(read_error)?
        else {
            continue;
        };
        if state.paused {
            return Err(ExecutionError::from_kind(
                ExecutionErrorKind::CoinTypeGlobalPause {
                    coin_type: coin_type_name(coin_type),
                },
            ));
        }
        if state.num_frozen_addresses > 0 {
            with_frozen_addresses.push(*coin_type);
        }
    }
    if with_frozen_addresses.is_empty() {
        return Ok(());
    }
    reads.add_address_reads(
        (with_frozen_addresses.len() as u64).saturating_mul(addresses.len() as u64),
    )?;
    for coin_type in with_frozen_addresses {
        for address in addresses {
            if seize_auths.get(address).is_some_and(|t| t == coin_type) {
                continue;
            }
            if is_address_frozen(resolver, freeze_list_version, coin_type, *address)
                .map_err(read_error)?
            {
                return Err(ExecutionError::from_kind(
                    ExecutionErrorKind::AddressDeniedForCoin {
                        address: *address,
                        coin_type: coin_type_name(coin_type),
                    },
                ));
            }
        }
    }
    Ok(())
}

/// Fails if a SeizeAuth's frozen address has more `Balance<T>` Splits than its address balance
/// seize reserves, or any Split without one.
pub(crate) fn check_address_balance_seizes(
    seize_auths: &SeizeAuths,
    address_balance_seizes: &AddressBalanceSeizes,
    events: &[AccumulatorEvent],
) -> Result<(), ExecutionError> {
    let seize_balance_types: BTreeMap<SuiAddress, (&TypeTag, TypeTag)> = seize_auths
        .iter()
        .map(|(address, coin_type)| (*address, (coin_type, Balance::type_tag(coin_type.clone()))))
        .collect();
    let mut splits: BTreeMap<SuiAddress, (&TypeTag, u128)> = BTreeMap::new();
    for event in events {
        let (AccumulatorOperation::Split, AccumulatorValue::Integer(amount)) =
            (&event.write.operation, &event.write.value)
        else {
            continue;
        };
        let address = event.write.address.address;
        let Some((coin_type, balance_type)) = seize_balance_types.get(&address) else {
            continue;
        };
        if *balance_type != event.write.address.ty {
            continue;
        }
        let (_, total) = splits.entry(address).or_insert((*coin_type, 0));
        *total = total.saturating_add(u128::from(*amount));
    }
    for (address, (coin_type, split)) in splits {
        let reserved = address_balance_seizes
            .get(&address)
            .is_some_and(|reserved| split <= *reserved);
        if !reserved {
            return Err(ExecutionError::from_kind(
                ExecutionErrorKind::AddressDeniedForCoin {
                    address,
                    coin_type: coin_type_name(coin_type),
                },
            ));
        }
    }
    Ok(())
}

/// The coin inputs that `sender` seizes with `seize_auths`.
pub(crate) fn seized_coins<'a>(
    seize_auths: &SeizeAuths,
    sender: SuiAddress,
    inputs: impl IntoIterator<Item = &'a Object>,
) -> Result<SeizedCoins, ExecutionError> {
    let mut seized_coins = SeizedCoins::new();
    for object in inputs {
        if seized_coin_address(seize_auths, sender, object).is_some() {
            let is_new = seized_coins.insert(object.id());
            assert_invariant!(
                is_new,
                "An object is an input at most once, as checked at signing"
            );
        }
    }
    Ok(seized_coins)
}

/// Drops from `coin_owners` the coin types migrated from the legacy deny list as of the assigned
/// FreezeList version. A migrated type is regulated only by the FreezeList, so its deny list
/// entries no longer apply.
///
/// The FreezeList is loaded, and so recorded in effects, whenever a non-SUI type is present.
pub(crate) fn remove_migrated_coin_types(
    state_view: &dyn ExecutionState,
    coin_owners: BTreeMap<TypeTag, BTreeSet<SuiAddress>>,
    reads: &mut FreezeListReads<'_>,
) -> Result<BTreeMap<TypeTag, BTreeSet<SuiAddress>>, ExecutionError> {
    let non_gas_types = coin_owners.keys().filter(|t| !GAS::is_gas_type(t)).count() as u64;
    if non_gas_types == 0 {
        return Ok(coin_owners);
    }
    let Some(version) = state_view.freeze_list_version() else {
        return Ok(coin_owners);
    };
    reads.add_type_reads(non_gas_types)?;
    coin_owners
        .into_iter()
        .map(|(coin_type, owners)| {
            let migrated = !GAS::is_gas_type(&coin_type)
                && has_coin_type_state(state_view, version, &coin_type).map_err(read_error)?;
            Ok(if migrated {
                None
            } else {
                Some((coin_type, owners))
            })
        })
        .filter_map(Result::transpose)
        .collect()
}

fn read_error(error: SuiError) -> ExecutionError {
    ExecutionError::invariant_violation(format!("failed to read the FreezeList: {error}"))
}
