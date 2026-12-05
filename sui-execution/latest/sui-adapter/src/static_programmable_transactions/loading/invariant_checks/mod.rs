// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{execution_mode::ExecutionMode, static_programmable_transactions::loading::ast as L};
pub mod seize_auth_receiving;
pub mod seize_withdrawals;

pub fn transaction<Mode: ExecutionMode>(lt: &L::Transaction) -> Result<(), Mode::Error> {
    seize_withdrawals::verify::<Mode>(&lt.inputs)?;
    seize_auth_receiving::verify::<Mode>(&lt.inputs)?;
    // Add in other invariants checks here as needed/desired.
    Ok(())
}
