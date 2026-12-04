// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checks that a transaction with a `SeizeAuth` input has no `Receiving` inputs, as signing
//! requires.

use crate::{execution_mode::ExecutionMode, static_programmable_transactions::loading::ast as L};
use sui_types::coin_regulation::RESOLVED_SEIZE_AUTH_STRUCT;

pub fn verify<Mode: ExecutionMode>(inputs: &L::Inputs) -> Result<(), Mode::Error> {
    let has_seize_auth = inputs.iter().any(|(input, ty)| match (input, ty) {
        (L::InputArg::Object(_), L::InputType::Fixed(L::Type::Datatype(dt))) => {
            dt.qualified_ident() == RESOLVED_SEIZE_AUTH_STRUCT
        }
        _ => false,
    });
    let has_receiving = inputs
        .iter()
        .any(|(input, _)| matches!(input, L::InputArg::Receiving(_)));
    assert_invariant!(
        !(has_seize_auth && has_receiving),
        "A transaction with a seize auth may not have Receiving inputs"
    );
    Ok(())
}
