// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0
use crate::object_runtime::ObjectRuntime;
use crate::{NativesCostTable, get_extension};
use fastcrypto::traits::{ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa65::{MLDSA65PublicKey, MLDSA65Signature};
use move_binary_format::{errors::PartialVMResult, partial_vm_error, safe_assert, safe_assert_eq};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::{
    execution::{
        Type,
        values::{Value, VectorRef},
    },
    natives::functions::NativeResult,
    pop_arg,
};
use move_vm_runtime::{native_charge_gas_early_exit, natives::functions::NativeContext};
use smallvec::smallvec;
use std::collections::VecDeque;

pub const NOT_SUPPORTED: u64 = 0;

/// The message is hashed with SHAKE256, whose rate is 136 bytes.
const MLDSA_BLOCK_SIZE: usize = 136;

#[derive(Clone)]
pub struct MldsaVerifyCostParams {
    pub mldsa_mldsa65_verify_cost_base: Option<InternalGas>,
    pub mldsa_mldsa65_verify_msg_cost_per_byte: Option<InternalGas>,
    pub mldsa_mldsa65_verify_msg_cost_per_block: Option<InternalGas>,
}

fn is_supported(context: &NativeContext) -> PartialVMResult<bool> {
    Ok(get_extension!(context, ObjectRuntime)?
        .protocol_config
        .enable_mldsa65_verify())
}

/***************************************************************************************************
 * native fun mldsa65_verify
 * Implementation of the Move native function `mldsa::mldsa65_verify(signature: &vector<u8>, public_key: &vector<u8>, msg: &vector<u8>): bool;`
 *   gas cost: mldsa_mldsa65_verify_cost_base                          | base cost for function call and fixed opers
 *              + mldsa_mldsa65_verify_msg_cost_per_byte * msg.len()   | cost depends on length of message
 *              + mldsa_mldsa65_verify_msg_cost_per_block * num_blocks(msg) | cost depends on number of blocks in message
 * Note: each block is of size `MLDSA_BLOCK_SIZE` bytes, and we round up.
 *       `signature` and `public_key` are fixed size, so their costs are included in the base cost.
 **************************************************************************************************/
pub fn mldsa65_verify(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    mut args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    safe_assert!(ty_args.is_empty());
    safe_assert_eq!(args.len(), 3);

    if !is_supported(context)? {
        return Ok(NativeResult::err(context.gas_used(), NOT_SUPPORTED));
    }

    let cost_params = get_extension!(context, NativesCostTable)?
        .mldsa_verify_cost_params
        .clone();
    let cost_base = cost_params.mldsa_mldsa65_verify_cost_base.ok_or_else(|| {
        partial_vm_error!(
            UNKNOWN_INVARIANT_VIOLATION_ERROR,
            "mldsa_mldsa65_verify_cost_base not available",
        )
    })?;
    let msg_cost_per_byte = cost_params
        .mldsa_mldsa65_verify_msg_cost_per_byte
        .ok_or_else(|| {
            partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "mldsa_mldsa65_verify_msg_cost_per_byte not available",
            )
        })?;
    let msg_cost_per_block = cost_params
        .mldsa_mldsa65_verify_msg_cost_per_block
        .ok_or_else(|| {
            partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "mldsa_mldsa65_verify_msg_cost_per_block not available",
            )
        })?;

    native_charge_gas_early_exit!(context, cost_base);

    let msg = pop_arg!(args, VectorRef);
    let msg_ref = msg.as_bytes_ref()?;
    let public_key_bytes = pop_arg!(args, VectorRef);
    let public_key_bytes_ref = public_key_bytes.as_bytes_ref()?;
    let signature_bytes = pop_arg!(args, VectorRef);
    let signature_bytes_ref = signature_bytes.as_bytes_ref()?;

    native_charge_gas_early_exit!(
        context,
        msg_cost_per_byte.saturating_mul(msg_ref.len() as u64)
            + msg_cost_per_block.saturating_mul(msg_ref.len().div_ceil(MLDSA_BLOCK_SIZE) as u64)
    );
    let cost = context.gas_used();

    let Ok(signature) = <MLDSA65Signature as ToFromBytes>::from_bytes(&signature_bytes_ref) else {
        return Ok(NativeResult::ok(cost, smallvec![Value::bool(false)]));
    };

    let Ok(public_key) = <MLDSA65PublicKey as ToFromBytes>::from_bytes(&public_key_bytes_ref)
    else {
        return Ok(NativeResult::ok(cost, smallvec![Value::bool(false)]));
    };

    Ok(NativeResult::ok(
        cost,
        smallvec![Value::bool(public_key.verify(&msg_ref, &signature).is_ok())],
    ))
}
