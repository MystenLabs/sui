// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{NativesCostTable, get_extension, object_runtime::ObjectRuntime};
use move_binary_format::errors::PartialVMResult;
use move_binary_format::partial_vm_error;
use move_binary_format::{safe_assert, safe_assert_eq};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::pop_arg;
use move_vm_runtime::{
    execution::Type, execution::values::Value, natives::functions::NativeResult,
};
use move_vm_runtime::{native_charge_gas_early_exit, natives::functions::NativeContext};
use smallvec::smallvec;
use std::collections::VecDeque;
use sui_types::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;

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
