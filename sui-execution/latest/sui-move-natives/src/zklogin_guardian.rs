// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::NativesCostTable;
use crate::crypto::nitro_attestation::pack_pcr_entries;
use crate::get_extension;
use crate::object_runtime::ObjectRuntime;
use move_binary_format::errors::PartialVMResult;
use move_binary_format::{safe_assert, safe_unwrap};
use move_core_types::gas_algebra::InternalGas;
use move_vm_runtime::native_charge_gas_early_exit;
use move_vm_runtime::natives::functions::NativeContext;
use move_vm_runtime::{
    execution::{
        Type,
        values::{Struct, Value},
    },
    natives::functions::NativeResult,
};
use smallvec::smallvec;
use std::collections::VecDeque;

const E_UNEXPECTED_PCRS: u64 = 1;

#[derive(Clone)]
pub struct ZkLoginGuardianCostParams {
    pub operator_policy_cost_base: Option<InternalGas>,
}

/***************************************************************************************************
 * native fun operator_policy
 * Implementation of the Move native function
 * `fun operator_policy(): (Option<address>, vector<nitro_attestation::PCREntry>)`
 *   gas cost: operator_policy_cost_base | fixed cost for reading the protocol config policy
 **************************************************************************************************/
pub fn operator_policy(
    context: &mut NativeContext,
    ty_args: Vec<Type>,
    args: VecDeque<Value>,
) -> PartialVMResult<NativeResult> {
    safe_assert!(ty_args.is_empty());
    safe_assert!(args.is_empty());

    let operator_policy_cost_base = safe_unwrap!(
        get_extension!(context, NativesCostTable)?
            .zklogin_guardian_cost_params
            .operator_policy_cost_base
    );
    native_charge_gas_early_exit!(context, operator_policy_cost_base);

    let protocol_config = &get_extension!(context, ObjectRuntime)?.protocol_config;
    let (operator, approved_pcrs) = match protocol_config.zklogin_guardian_policy() {
        Some(policy) => (Some(policy.operator), policy.approved_pcrs.as_slice()),
        None => (None, &[][..]),
    };
    if approved_pcrs
        .iter()
        .any(|(_, value)| value.iter().all(|&byte| byte == 0))
    {
        return Ok(NativeResult::err(context.gas_used(), E_UNEXPECTED_PCRS));
    }
    let operator = Value::struct_(Struct::pack([Value::vector_address(operator)]));
    let approved_pcrs = pack_pcr_entries(approved_pcrs.iter().cloned())?;

    Ok(NativeResult::ok(
        context.gas_used(),
        smallvec![operator, approved_pcrs],
    ))
}
