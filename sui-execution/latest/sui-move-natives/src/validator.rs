// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{NativesCostTable, get_extension, object_runtime::ObjectRuntime};
use move_binary_format::errors::PartialVMResult;
use move_binary_format::partial_vm_error;
use move_binary_format::{safe_assert, safe_assert_eq};
use move_core_types::account_address::AccountAddress;
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::pop_arg;
use move_vm_runtime::{
    execution::Type, execution::values::Value, natives::functions::NativeResult,
};
use move_vm_runtime::{native_charge_gas_early_exit, natives::functions::NativeContext};
use smallvec::smallvec;
use std::collections::VecDeque;
use sui_types::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;
use sui_types::sui_system_state::validator_pq_pubkey::{
    PqPubkeyRegistrationError, verify_pq_pubkey_registration,
};

// Abort codes of `sui_system::validator`.
const E_PQ_PUBKEY_NOT_SUPPORTED: u64 = 22;
const E_INVALID_PQ_PUBKEY: u64 = 23;
const E_INVALID_PQ_PUBKEY_PROOF_OF_POSSESSION: u64 = 24;

#[derive(Clone, Debug)]
pub struct ValidatorValidateMetadataBcsCostParams {
    pub validator_validate_metadata_cost_base: InternalGas,
    pub validator_validate_metadata_data_cost_per_byte: InternalGas,
}
/***************************************************************************************************
 * native fun validate_metadata_bcs
 * Implementation of the Move native function `validate_metadata_bcs(metadata: vector<u8>)`
 *   gas cost: validator_validate_metadata_cost_base           | fixed cosrs
 *              + validator_validate_metadata_data_cost_per_byte * metadata_bytes.len()   | assume cost is proportional to size
 **************************************************************************************************/
pub fn validate_metadata_bcs(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    safe_assert!(ty_args.is_empty());
    safe_assert_eq!(args.len(), 1);

    let validator_validate_metadata_bcs_cost_params = get_extension!(context, NativesCostTable)?
        .validator_validate_metadata_bcs_cost_params
        .clone();

    native_charge_gas_early_exit!(
        context,
        validator_validate_metadata_bcs_cost_params.validator_validate_metadata_cost_base
    );

    let metadata_bytes = pop_arg!(args, Vec<u8>);

    native_charge_gas_early_exit!(
        context,
        validator_validate_metadata_bcs_cost_params
            .validator_validate_metadata_data_cost_per_byte
            .saturating_mul(metadata_bytes.len() as u64)
    );

    let validator_metadata =
        bcs::from_bytes::<ValidatorMetadataV1>(&metadata_bytes).map_err(|_| {
            partial_vm_error!(
                MALFORMED,
                "ValidateMetadata Move struct does not match internal ValidateMetadata struct"
            )
        })?;

    let cost = context.gas_used();

    let require_compressed_protocol_pubkey = get_extension!(context, ObjectRuntime)?
        .protocol_config
        .validator_metadata_require_compressed_protocol_pubkey();
    if let Result::Err(err_code) =
        validator_metadata.verify_with_options(true, require_compressed_protocol_pubkey)
    {
        return Ok(NativeResult::err(cost, err_code));
    }

    Ok(NativeResult::ok(cost, smallvec![]))
}

/***************************************************************************************************
 * native fun validate_pq_pubkey
 * Implementation of the Move native function
 * `validate_pq_pubkey(role: u8, pubkey: vector<u8>, proof_of_possession: vector<u8>, sui_address: address)`
 *   gas cost: validator_validate_metadata_cost_base           | covers the signature verification
 *              + validator_validate_metadata_data_cost_per_byte * (pubkey.len() + proof_of_possession.len())
 **************************************************************************************************/
pub fn validate_pq_pubkey(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    safe_assert!(ty_args.is_empty());
    safe_assert_eq!(args.len(), 4);

    let cost_params = get_extension!(context, NativesCostTable)?
        .validator_validate_metadata_bcs_cost_params
        .clone();

    native_charge_gas_early_exit!(context, cost_params.validator_validate_metadata_cost_base);

    let sui_address = pop_arg!(args, AccountAddress);
    let proof_of_possession = pop_arg!(args, Vec<u8>);
    let pubkey = pop_arg!(args, Vec<u8>);
    let role = pop_arg!(args, u8);

    native_charge_gas_early_exit!(
        context,
        cost_params
            .validator_validate_metadata_data_cost_per_byte
            .saturating_mul((pubkey.len() as u64).saturating_add(proof_of_possession.len() as u64))
    );

    let cost = context.gas_used();

    let protocol_config = &get_extension!(context, ObjectRuntime)?.protocol_config;
    if !protocol_config.validator_pq_pubkeys() {
        return Ok(NativeResult::err(cost, E_PQ_PUBKEY_NOT_SUPPORTED));
    }
    if let Err(err) = verify_pq_pubkey_registration(
        role,
        &pubkey,
        &proof_of_possession,
        sui_address.into(),
        protocol_config.validator_pq_network_pubkey_mldsa44(),
    ) {
        let err_code = match err {
            PqPubkeyRegistrationError::InvalidPubkey => E_INVALID_PQ_PUBKEY,
            PqPubkeyRegistrationError::InvalidProofOfPossession => {
                E_INVALID_PQ_PUBKEY_PROOF_OF_POSSESSION
            }
        };
        return Ok(NativeResult::err(cost, err_code));
    }

    Ok(NativeResult::ok(cost, smallvec![]))
}
