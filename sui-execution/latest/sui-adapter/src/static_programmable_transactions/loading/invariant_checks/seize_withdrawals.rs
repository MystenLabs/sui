// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checks that a transaction has at most one seize withdrawal per frozen address, as signing
//! requires.

use crate::{execution_mode::ExecutionMode, static_programmable_transactions::loading::ast as L};
use std::collections::BTreeSet;

pub fn verify<Mode: ExecutionMode>(inputs: &L::Inputs) -> Result<(), Mode::Error> {
    let mut frozen_addresses = BTreeSet::new();
    for (input, _) in inputs {
        let L::InputArg::FundsWithdrawal(L::FundsWithdrawalArg {
            source: L::WithdrawalSource::Seize { frozen_address, .. },
            ..
        }) = input
        else {
            continue;
        };
        let is_new = frozen_addresses.insert(*frozen_address);
        assert_invariant!(
            is_new,
            "A transaction may have at most one FrozenAddress withdrawal per frozen address, but \
            has more than one from {frozen_address}"
        );
    }
    Ok(())
}
