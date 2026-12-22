// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use self::sui_system_state_inner_v1::{SuiSystemStateInnerV1, ValidatorV1};
use self::sui_system_state_summary::{SuiSystemStateSummary, SuiValidatorSummary};
use self::validator_pq_pubkey::{
    CommitteePqPublicKeys, ValidatorPqPubkeyRole, ValidatorPqPublicKey,
    get_validator_next_epoch_pq_public_key, get_validator_pq_public_key,
    get_validator_pq_public_keys,
};
use crate::base_types::{AuthorityName, ObjectID};
use crate::collection_types::Bag;
use crate::committee::CommitteeWithNetworkMetadata;
use crate::dynamic_field::{
    Field, get_dynamic_field_from_store, get_dynamic_field_object_from_store,
};
use crate::error::{SuiError, SuiErrorKind};
use crate::gas::GasCostSummary;
use crate::object::{MoveObject, Object};
use crate::storage::ObjectStore;
use crate::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;
use crate::sui_system_state::sui_system_state_inner_v2::SuiSystemStateInnerV2;
use crate::versioned::Versioned;
use crate::{MoveTypeTagTrait, SUI_SYSTEM_ADDRESS, SUI_SYSTEM_STATE_OBJECT_ID, id::UID};
use anyhow::Result;
use enum_dispatch::enum_dispatch;
use move_core_types::{ident_str, identifier::IdentStr, language_storage::StructTag};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use sui_protocol_config::{ProtocolConfig, ProtocolVersion};

pub mod epoch_start_sui_system_state;
pub mod mock;
pub mod sui_system_state_inner_v1;
pub mod sui_system_state_inner_v2;
pub mod sui_system_state_summary;
pub mod validator_pq_pubkey;

#[cfg(msim)]
mod simtest_sui_system_state_inner;
#[cfg(msim)]
use self::simtest_sui_system_state_inner::{
    SimTestSuiSystemStateInnerDeepV2, SimTestSuiSystemStateInnerShallowV2,
    SimTestSuiSystemStateInnerV1, SimTestValidatorDeepV2, SimTestValidatorV1,
};

const SUI_SYSTEM_STATE_WRAPPER_STRUCT_NAME: &IdentStr = ident_str!("SuiSystemState");

pub const SUI_SYSTEM_MODULE_NAME: &IdentStr = ident_str!("sui_system");
pub const SUI_SYSTEM_STATE_INNER_MODULE_NAME: &IdentStr = ident_str!("sui_system_state_inner");
pub const SUI_SYSTEM_STATE_INNER_V1_STRUCT_NAME: &IdentStr = ident_str!("SuiSystemStateInner");
pub const SUI_SYSTEM_STATE_INNER_V2_STRUCT_NAME: &IdentStr = ident_str!("SuiSystemStateInnerV2");
pub const VALIDATOR_MODULE_NAME: &IdentStr = ident_str!("validator");
pub const VALIDATOR_STRUCT_NAME: &IdentStr = ident_str!("Validator");
pub const ADVANCE_EPOCH_FUNCTION_NAME: &IdentStr = ident_str!("advance_epoch");
pub const ADVANCE_EPOCH_SAFE_MODE_FUNCTION_NAME: &IdentStr = ident_str!("advance_epoch_safe_mode");

#[cfg(msim)]
pub const SUI_SYSTEM_STATE_SIM_TEST_V1: u64 = 18446744073709551605; // u64::MAX - 10
#[cfg(msim)]
pub const SUI_SYSTEM_STATE_SIM_TEST_SHALLOW_V2: u64 = 18446744073709551606; // u64::MAX - 9
#[cfg(msim)]
pub const SUI_SYSTEM_STATE_SIM_TEST_DEEP_V2: u64 = 18446744073709551607; // u64::MAX - 8

/// Rust version of the Move sui::sui_system::SuiSystemState type
/// This represents the object with 0x5 ID.
/// In Rust, this type should be rarely used since it's just a thin
/// wrapper used to access the inner object.
/// Within this module, we use it to determine the current version of the system state inner object type,
/// so that we could deserialize the inner object correctly.
/// Outside of this module, we only use it in genesis snapshot and testing.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SuiSystemStateWrapper {
    pub id: UID,
    pub version: u64,
}

impl SuiSystemStateWrapper {
    pub fn type_() -> StructTag {
        StructTag {
            address: SUI_SYSTEM_ADDRESS,
            name: SUI_SYSTEM_STATE_WRAPPER_STRUCT_NAME.to_owned(),
            module: SUI_SYSTEM_MODULE_NAME.to_owned(),
            type_params: vec![],
        }
    }

    /// Advances epoch in safe mode natively in Rust, without involking Move.
    /// This ensures that there cannot be any failure from Move and is guaranteed to succeed.
    /// Returns the old and new inner system state object.
    pub fn advance_epoch_safe_mode(
        &self,
        params: &AdvanceEpochParams,
        object_store: &dyn ObjectStore,
        protocol_config: &ProtocolConfig,
    ) -> (Object, Object) {
        let id = self.id.id.bytes;
        let old_field_object = get_dynamic_field_object_from_store(object_store, id, &self.version)
            .expect("Dynamic field object of wrapper should always be present in the object store");
        let mut new_field_object = old_field_object.clone();
        let move_object = new_field_object
            .data
            .try_as_move_mut()
            .expect("Dynamic field object must be a Move object");
        match self.version {
            1 => {
                Self::advance_epoch_safe_mode_impl::<SuiSystemStateInnerV1>(
                    move_object,
                    params,
                    protocol_config,
                );
            }
            2 => {
                Self::advance_epoch_safe_mode_impl::<SuiSystemStateInnerV2>(
                    move_object,
                    params,
                    protocol_config,
                );
            }
            #[cfg(msim)]
            SUI_SYSTEM_STATE_SIM_TEST_V1 => {
                Self::advance_epoch_safe_mode_impl::<SimTestSuiSystemStateInnerV1>(
                    move_object,
                    params,
                    protocol_config,
                );
            }
            #[cfg(msim)]
            SUI_SYSTEM_STATE_SIM_TEST_SHALLOW_V2 => {
                Self::advance_epoch_safe_mode_impl::<SimTestSuiSystemStateInnerShallowV2>(
                    move_object,
                    params,
                    protocol_config,
                );
            }
            #[cfg(msim)]
            SUI_SYSTEM_STATE_SIM_TEST_DEEP_V2 => {
                Self::advance_epoch_safe_mode_impl::<SimTestSuiSystemStateInnerDeepV2>(
                    move_object,
                    params,
                    protocol_config,
                );
            }
            _ => unreachable!(),
        }
        (old_field_object, new_field_object)
    }

    fn advance_epoch_safe_mode_impl<T>(
        move_object: &mut MoveObject,
        params: &AdvanceEpochParams,
        protocol_config: &ProtocolConfig,
    ) where
        T: Serialize + DeserializeOwned + SuiSystemStateTrait,
    {
        let mut field: Field<u64, T> =
            bcs::from_bytes(move_object.contents()).expect("bcs deserialization should never fail");
        tracing::info!(
            "Advance epoch safe mode: current epoch: {}, protocol_version: {}, system_state_version: {}",
            field.value.epoch(),
            field.value.protocol_version(),
            field.value.system_state_version()
        );
        field.value.advance_epoch_safe_mode(params);
        tracing::info!(
            "Safe mode activated. New epoch: {}, protocol_version: {}, system_state_version: {}",
            field.value.epoch(),
            field.value.protocol_version(),
            field.value.system_state_version()
        );
        let new_contents = bcs::to_bytes(&field).expect("bcs serialization should never fail");
        move_object
            .update_contents_advance_epoch_safe_mode(new_contents, protocol_config)
            .expect("Update sui system object content cannot fail since it should be small or unbounded");
    }
}

/// This is the standard API that all inner system state object type should implement.
#[enum_dispatch]
pub trait SuiSystemStateTrait {
    fn epoch(&self) -> u64;
    fn reference_gas_price(&self) -> u64;
    fn protocol_version(&self) -> u64;
    fn system_state_version(&self) -> u64;
    fn epoch_start_timestamp_ms(&self) -> u64;
    fn epoch_duration_ms(&self) -> u64;
    fn extra_fields(&self) -> &Bag;
    fn safe_mode(&self) -> bool;
    fn safe_mode_gas_cost_summary(&self) -> GasCostSummary;
    fn advance_epoch_safe_mode(&mut self, params: &AdvanceEpochParams);
    fn get_current_epoch_committee(&self) -> CommitteeWithNetworkMetadata;
    fn get_pending_active_validators<S: ObjectStore + ?Sized>(
        &self,
        object_store: &S,
    ) -> Result<Vec<SuiValidatorSummary>, SuiError>;
    fn into_epoch_start_state(self) -> EpochStartSystemState;
    fn into_sui_system_state_summary(self) -> SuiSystemStateSummary;
}

/// SuiSystemState provides an abstraction over multiple versions of the inner SuiSystemStateInner object.
/// This should be the primary interface to the system state object in Rust.
/// We use enum dispatch to dispatch all methods defined in SuiSystemStateTrait to the actual
/// implementation in the inner types.
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
#[enum_dispatch(SuiSystemStateTrait)]
pub enum SuiSystemState {
    V1(SuiSystemStateInnerV1),
    V2(SuiSystemStateInnerV2),
    #[cfg(msim)]
    SimTestV1(SimTestSuiSystemStateInnerV1),
    #[cfg(msim)]
    SimTestShallowV2(SimTestSuiSystemStateInnerShallowV2),
    #[cfg(msim)]
    SimTestDeepV2(SimTestSuiSystemStateInnerDeepV2),
}

/// This is the fixed type used by genesis.
pub type SuiSystemStateInnerGenesis = SuiSystemStateInnerV1;
pub type SuiValidatorGenesis = ValidatorV1;

impl SuiSystemState {
    /// Always return the version that we will be using for genesis.
    /// Genesis always uses this version regardless of the current version.
    /// Note that since it's possible for the actual genesis of the network to diverge from the
    /// genesis of the latest Rust code, it's important that we only use this for tooling purposes.
    pub fn into_genesis_version_for_tooling(self) -> SuiSystemStateInnerGenesis {
        match self {
            SuiSystemState::V1(inner) => inner,
            _ => unreachable!(),
        }
    }

    pub fn version(&self) -> u64 {
        self.system_state_version()
    }

    /// The post-quantum Network key that takes effect for the validator `authority` in the next
    /// epoch: the one that it staged, or the key on record of a validator that is about to join.
    /// Like the other keys it is a dynamic field, read from the latest objects of `object_store`,
    /// so this can fail or return the key of another epoch while an epoch change executes.
    pub fn next_epoch_pq_network_key(
        &self,
        object_store: &dyn ObjectStore,
        authority: &AuthorityName,
    ) -> Result<Option<ValidatorPqPublicKey>, SuiError> {
        let validators = match self {
            Self::V1(state) => &state.validators,
            Self::V2(state) => &state.validators,
            // The simtest system states come from framework packages without post-quantum
            // public keys.
            #[cfg(msim)]
            _ => return Ok(None),
        };
        let network = ValidatorPqPubkeyRole::Network;
        let is_authority = |validator: &&ValidatorV1| {
            validator.metadata.protocol_pubkey_bytes == authority.as_ref()
        };
        if let Some(validator) = validators.active_validators.iter().find(is_authority) {
            return get_validator_next_epoch_pq_public_key(
                object_store,
                &validator.metadata,
                network,
            );
        }
        let pending = &validators.pending_active_validators.contents;
        let pending: Vec<ValidatorV1> =
            get_validators_from_table_vec(object_store, pending.id, pending.size)?;
        let Some(validator) = pending.iter().find(is_authority) else {
            return Ok(None);
        };
        let staged =
            get_validator_next_epoch_pq_public_key(object_store, &validator.metadata, network)?;
        if staged.is_some() {
            return Ok(staged);
        }
        get_validator_pq_public_key(object_store, &validator.metadata, network)
    }

    /// Converts this state into the epoch start state like `into_epoch_start_state`, and adds
    /// the post-quantum public keys of the committee. The keys are dynamic fields under the Sui
    /// system state object, so this state does not hold them.
    ///
    /// The keys are the latest objects of `object_store`. The current keys of a validator
    /// change only at an epoch change, so they belong to this state if the system state in
    /// `object_store` is of the same epoch. This returns an error if it is not.
    ///
    /// The store must not change during the call: call this only when the node executes no
    /// transaction, at an epoch change or after a snapshot restore, or with the genesis objects.
    /// All other code takes the keys from `EpochStartSystemState`.
    ///
    /// A key that this binary cannot parse is kept as its stored bytes.
    pub fn into_epoch_start_state_with_pq_pubkeys(
        self,
        object_store: &dyn ObjectStore,
    ) -> Result<EpochStartSystemState, SuiError> {
        let validators = match &self {
            Self::V1(state) => state.validators.active_validators.as_slice(),
            Self::V2(state) => state.validators.active_validators.as_slice(),
            // The simtest system states come from framework packages without post-quantum
            // public keys.
            #[cfg(msim)]
            _ => &[],
        };
        let mut validator_pq_pubkeys = BTreeMap::new();
        let mut unparsed_pq_pubkeys = BTreeMap::new();
        for validator in validators {
            let authority = AuthorityName::from(&validator.verified_metadata().protocol_pubkey);
            for (role, pubkey) in get_validator_pq_public_keys(object_store, &validator.metadata)? {
                match pubkey {
                    Ok(pubkey) => {
                        validator_pq_pubkeys.insert((authority, role), pubkey);
                    }
                    Err(bytes) => {
                        unparsed_pq_pubkeys.insert((authority, role as u8), bytes);
                    }
                }
            }
        }
        let store_epoch = get_sui_system_state(object_store)?.epoch();
        if store_epoch != self.epoch() {
            return Err(SuiErrorKind::SuiSystemStateReadError(format!(
                "The post-quantum public keys are read from a store at epoch {store_epoch}, \
                 for a system state of epoch {}",
                self.epoch()
            ))
            .into());
        }
        Ok(self
            .into_epoch_start_state()
            .with_validator_pq_pubkeys(CommitteePqPublicKeys::new(
                validator_pq_pubkeys,
                unparsed_pq_pubkeys,
            )))
    }
}

pub fn get_sui_system_state_wrapper(
    object_store: &dyn ObjectStore,
) -> Result<SuiSystemStateWrapper, SuiError> {
    let wrapper = object_store
        .get_object(&SUI_SYSTEM_STATE_OBJECT_ID)
        // Don't panic here on None because object_store is a generic store.
        .ok_or_else(|| {
            SuiErrorKind::SuiSystemStateReadError(
                "SuiSystemStateWrapper object not found".to_owned(),
            )
        })?;
    let move_object = wrapper.data.try_as_move().ok_or_else(|| {
        SuiErrorKind::SuiSystemStateReadError(
            "SuiSystemStateWrapper object must be a Move object".to_owned(),
        )
    })?;
    let result = bcs::from_bytes::<SuiSystemStateWrapper>(move_object.contents())
        .map_err(|err| SuiErrorKind::SuiSystemStateReadError(err.to_string()))?;
    Ok(result)
}

/// The ID of the system state's inner object for `version`: the dynamic field of the
/// `SuiSystemState` wrapper (`0x5`) keyed by the wrapper's `version`.
pub fn sui_system_state_inner_id(version: u64) -> ObjectID {
    crate::dynamic_field::derive_dynamic_field_id(
        SUI_SYSTEM_STATE_OBJECT_ID,
        &move_core_types::language_storage::TypeTag::U64,
        &version.to_le_bytes(),
    )
    .expect("a u64 key type tag always serializes")
}

pub fn get_sui_system_state(object_store: &dyn ObjectStore) -> Result<SuiSystemState, SuiError> {
    let wrapper = get_sui_system_state_wrapper(object_store)?;
    let id = wrapper.id.id.bytes;
    match wrapper.version {
        1 => {
            let result: SuiSystemStateInnerV1 =
                get_dynamic_field_from_store(object_store, id, &wrapper.version).map_err(
                    |err| {
                        SuiErrorKind::DynamicFieldReadError(format!(
                            "Failed to load sui system state inner object with ID {:?} and version {:?}: {:?}",
                            id, wrapper.version, err
                        ))
                    },
                )?;
            Ok(SuiSystemState::V1(result))
        }
        2 => {
            let result: SuiSystemStateInnerV2 =
                get_dynamic_field_from_store(object_store, id, &wrapper.version).map_err(
                    |err| {
                        SuiErrorKind::DynamicFieldReadError(format!(
                            "Failed to load sui system state inner object with ID {:?} and version {:?}: {:?}",
                            id, wrapper.version, err
                        ))
                    },
                )?;
            Ok(SuiSystemState::V2(result))
        }
        #[cfg(msim)]
        SUI_SYSTEM_STATE_SIM_TEST_V1 => {
            let result: SimTestSuiSystemStateInnerV1 =
                get_dynamic_field_from_store(object_store, id, &wrapper.version).map_err(
                    |err| {
                        SuiErrorKind::DynamicFieldReadError(format!(
                            "Failed to load sui system state inner object with ID {:?} and version {:?}: {:?}",
                            id, wrapper.version, err
                        ))
                    },
                )?;
            Ok(SuiSystemState::SimTestV1(result))
        }
        #[cfg(msim)]
        SUI_SYSTEM_STATE_SIM_TEST_SHALLOW_V2 => {
            let result: SimTestSuiSystemStateInnerShallowV2 =
                get_dynamic_field_from_store(object_store, id, &wrapper.version).map_err(
                    |err| {
                        SuiErrorKind::DynamicFieldReadError(format!(
                            "Failed to load sui system state inner object with ID {:?} and version {:?}: {:?}",
                            id, wrapper.version, err
                        ))
                    },
                )?;
            Ok(SuiSystemState::SimTestShallowV2(result))
        }
        #[cfg(msim)]
        SUI_SYSTEM_STATE_SIM_TEST_DEEP_V2 => {
            let result: SimTestSuiSystemStateInnerDeepV2 =
                get_dynamic_field_from_store(object_store, id, &wrapper.version).map_err(
                    |err| {
                        SuiErrorKind::DynamicFieldReadError(format!(
                            "Failed to load sui system state inner object with ID {:?} and version {:?}: {:?}",
                            id, wrapper.version, err
                        ))
                    },
                )?;
            Ok(SuiSystemState::SimTestDeepV2(result))
        }
        _ => Err(SuiErrorKind::SuiSystemStateReadError(format!(
            "Unsupported SuiSystemState version: {}",
            wrapper.version
        ))
        .into()),
    }
}

/// Given a system state type version, and the ID of the table, along with a key, retrieve the
/// dynamic field as a Validator type. We need the version to determine which inner type to use for
/// the Validator type. This is assuming that the validator is stored in the table as
/// ValidatorWrapper type.
pub fn get_validator_from_table<K>(
    object_store: &dyn ObjectStore,
    table_id: ObjectID,
    key: &K,
) -> Result<SuiValidatorSummary, SuiError>
where
    K: Clone + MoveTypeTagTrait + Serialize + DeserializeOwned + fmt::Debug,
{
    let field: ValidatorWrapper = get_dynamic_field_from_store(object_store, table_id, key)
        .map_err(|err| {
            SuiErrorKind::SuiSystemStateReadError(format!(
                "Failed to load validator wrapper from table: {:?}",
                err
            ))
        })?;
    let versioned = field.inner;
    let version = versioned.version;
    match version {
        1 => {
            let validator: ValidatorV1 =
                get_dynamic_field_from_store(object_store, versioned.id.id.bytes, &version)
                    .map_err(|err| {
                        SuiErrorKind::SuiSystemStateReadError(format!(
                            "Failed to load inner validator from the wrapper: {:?}",
                            err
                        ))
                    })?;
            Ok(validator.into_sui_validator_summary())
        }
        #[cfg(msim)]
        SUI_SYSTEM_STATE_SIM_TEST_V1 => {
            let validator: SimTestValidatorV1 =
                get_dynamic_field_from_store(object_store, versioned.id.id.bytes, &version)
                    .map_err(|err| {
                        SuiErrorKind::SuiSystemStateReadError(format!(
                            "Failed to load inner validator from the wrapper: {:?}",
                            err
                        ))
                    })?;
            Ok(validator.into_sui_validator_summary())
        }
        #[cfg(msim)]
        SUI_SYSTEM_STATE_SIM_TEST_DEEP_V2 => {
            let validator: SimTestValidatorDeepV2 =
                get_dynamic_field_from_store(object_store, versioned.id.id.bytes, &version)
                    .map_err(|err| {
                        SuiErrorKind::SuiSystemStateReadError(format!(
                            "Failed to load inner validator from the wrapper: {:?}",
                            err
                        ))
                    })?;
            Ok(validator.into_sui_validator_summary())
        }
        _ => Err(SuiErrorKind::SuiSystemStateReadError(format!(
            "Unsupported Validator version: {}",
            version
        ))
        .into()),
    }
}

pub fn get_validators_from_table_vec<S, ValidatorType>(
    object_store: &S,
    table_id: ObjectID,
    table_size: u64,
) -> Result<Vec<ValidatorType>, SuiError>
where
    S: ObjectStore + ?Sized,
    ValidatorType: Serialize + DeserializeOwned,
{
    let mut validators = vec![];
    for i in 0..table_size {
        let validator: ValidatorType = get_dynamic_field_from_store(&object_store, table_id, &i)
            .map_err(|err| {
                SuiErrorKind::SuiSystemStateReadError(format!(
                    "Failed to load validator from table: {:?}",
                    err
                ))
            })?;
        validators.push(validator);
    }
    Ok(validators)
}

#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq, Default)]
pub struct PoolTokenExchangeRate {
    sui_amount: u64,
    pool_token_amount: u64,
}

impl PoolTokenExchangeRate {
    /// Rate of the staking pool, pool token amount : Sui amount
    pub fn rate(&self) -> f64 {
        if self.sui_amount == 0 {
            1_f64
        } else {
            self.pool_token_amount as f64 / self.sui_amount as f64
        }
    }

    pub fn new(sui_amount: u64, pool_token_amount: u64) -> Self {
        Self {
            sui_amount,
            pool_token_amount,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct ValidatorWrapper {
    pub inner: Versioned,
}

#[derive(Debug)]
pub struct AdvanceEpochParams {
    pub epoch: u64,
    pub next_protocol_version: ProtocolVersion,
    pub storage_charge: u64,
    pub computation_charge: u64,
    pub storage_rebate: u64,
    pub non_refundable_storage_fee: u64,
    pub storage_fund_reinvest_rate: u64,
    pub reward_slashing_rate: u64,
    pub epoch_start_timestamp_ms: u64,
}

#[cfg(msim)]
pub mod advance_epoch_result_injection {
    use crate::error::ExecutionErrorTrait;
    use crate::{
        committee::EpochId, error::ExecutionError, execution::ResultWithTimings,
        execution_status::ExecutionErrorKind,
    };
    /// Override the result of advance_epoch in the range [start, end).
    static OVERRIDE: std::sync::Mutex<Option<(EpochId, EpochId)>> = std::sync::Mutex::new(None);

    /// Override the result of advance_epoch transaction if new epoch is in the provided range [start, end).
    pub fn set_override(value: Option<(EpochId, EpochId)>) {
        *OVERRIDE.lock().unwrap() = value;
    }

    /// This function is used to modify the result of advance_epoch transaction for testing.
    /// If the override is set, the result will be an execution error, otherwise the original result will be returned.
    pub fn maybe_modify_result(
        result: ResultWithTimings<(), ExecutionError>,
        current_epoch: EpochId,
    ) -> ResultWithTimings<(), ExecutionError> {
        if let Some((start, end)) = *OVERRIDE.lock().unwrap() {
            if current_epoch >= start && current_epoch < end {
                return Err((
                    ExecutionError::new(ExecutionErrorKind::FunctionNotFound, None),
                    vec![],
                ));
            }
        }
        result
    }

    /// This function is used to modify the result of advance_epoch transaction for testing.
    /// If the override is set, the result will be an execution error, otherwise the original result will be returned.
    pub fn maybe_modify_result_for<E: ExecutionErrorTrait>(
        result: ResultWithTimings<(), E>,
        current_epoch: EpochId,
    ) -> ResultWithTimings<(), E> {
        if let Some((start, end)) = *OVERRIDE.lock().unwrap() {
            if current_epoch >= start && current_epoch < end {
                return Err((
                    // TODO use E constructor
                    ExecutionError::new(ExecutionErrorKind::FunctionNotFound, None).into(),
                    vec![],
                ));
            }
        }
        result
    }

    // For old execution versions that don't report timings
    pub fn maybe_modify_result_legacy(
        result: Result<(), ExecutionError>,
        current_epoch: EpochId,
    ) -> Result<(), ExecutionError> {
        if let Some((start, end)) = *OVERRIDE.lock().unwrap() {
            if current_epoch >= start && current_epoch < end {
                return Err(ExecutionError::new(
                    ExecutionErrorKind::FunctionNotFound,
                    None,
                ));
            }
        }
        result
    }
}
