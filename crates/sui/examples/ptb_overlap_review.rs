// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Conservative offline overlap review for two raw unsigned TransactionData BCS files.
//! cargo run -p sui --example ptb_overlap_review -- first.bcs second.bcs

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, env, fs::File, io::Read};
use sui_types::{
    base_types::ObjectID,
    transaction::{CallArg, ObjectArg, SharedObjectMutability, TransactionData, TransactionKind},
};

const MAX_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct Footprint {
    // true means potentially written; owned inputs cannot be classified from BCS alone.
    objects: BTreeMap<ObjectID, bool>,
    incomplete: bool,
}

impl Footprint {
    fn add(&mut self, id: ObjectID, may_write: bool) {
        self.objects
            .entry(id)
            .and_modify(|previous| *previous |= may_write)
            .or_insert(may_write);
    }
}

fn footprint(data: &TransactionData) -> Result<Footprint> {
    let tx = data.as_v1();
    let TransactionKind::ProgrammableTransaction(ptb) = &tx.kind else {
        anyhow::bail!("expected a user programmable transaction");
    };
    let mut result = Footprint::default();
    // Address-balance gas and accumulator reservations cannot be inferred
    // from object IDs alone. Do not label these candidates independent.
    result.incomplete = tx.gas_data.payment.is_empty();
    for gas in &tx.gas_data.payment {
        result.add(gas.0, true);
    }
    for input in &ptb.inputs {
        match input {
            CallArg::Pure(_) => {}
            CallArg::FundsWithdrawal(_) => result.incomplete = true,
            CallArg::Object(ObjectArg::ImmOrOwnedObject(reference))
            | CallArg::Object(ObjectArg::Receiving(reference)) => {
                result.add(reference.0, true);
            }
            CallArg::Object(ObjectArg::SharedObject { id, mutability, .. }) => {
                result.add(*id, *mutability != SharedObjectMutability::Immutable);
            }
        }
    }
    Ok(result)
}

fn compare(first: &TransactionData, second: &TransactionData) -> Result<Value> {
    let a = footprint(first)?;
    let b = footprint(second)?;
    let mut possible_conflicts = Vec::new();
    let mut shared_read_only = Vec::new();
    for (id, a_write) in &a.objects {
        if let Some(b_write) = b.objects.get(id) {
            if *a_write || *b_write {
                possible_conflicts.push(id.to_string());
            } else {
                shared_read_only.push(id.to_string());
            }
        }
    }
    Ok(json!({
        "version": 1,
        "first_digest": first.digest().to_string(),
        "second_digest": second.digest().to_string(),
        "possible_object_conflicts": possible_conflicts,
        "explicit_shared_read_only_overlap": shared_read_only,
        "address_balance_or_withdrawal_dependencies_unresolved": a.incomplete || b.incomplete,
        "analysis": "explicit object IDs only; not a scheduler or execution guarantee",
    }))
}

fn read(path: &std::ffi::OsStr) -> Result<TransactionData> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "input exceeds example size limit");
    let tx = bcs::from_bytes(&bytes).context("invalid TransactionData BCS")?;
    ensure!(bcs::to_bytes(&tx)? == bytes, "noncanonical BCS");
    Ok(tx)
}

fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    ensure!(args.len() == 2, "usage: ptb_overlap_review first.bcs second.bcs");
    println!("{}", serde_json::to_string_pretty(&compare(&read(&args[0])?, &read(&args[1])?)?)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_types::{
        base_types::{SequenceNumber, SuiAddress},
        transaction::{GasData, ProgrammableTransaction, TransactionDataV1, TransactionExpiration},
    };

    fn candidate(mutability: SharedObjectMutability) -> TransactionData {
        TransactionData::V1(TransactionDataV1 {
            kind: TransactionKind::ProgrammableTransaction(ProgrammableTransaction {
                inputs: vec![CallArg::Object(ObjectArg::SharedObject {
                    id: ObjectID::ZERO,
                    initial_shared_version: SequenceNumber::default(),
                    mutability,
                })],
                commands: vec![],
            }),
            sender: SuiAddress::default(),
            gas_data: GasData { payment: vec![], owner: SuiAddress::default(), price: 1, budget: 100 },
            expiration: TransactionExpiration::None,
        })
    }

    #[test]
    fn classifies_shared_read_and_possible_write_overlap() {
        let a = candidate(SharedObjectMutability::Immutable);
        let b = candidate(SharedObjectMutability::Mutable);
        let c = compare(&a, &a).unwrap();
        assert_eq!(c["explicit_shared_read_only_overlap"].as_array().unwrap().len(), 1);
        assert_eq!(c["possible_object_conflicts"].as_array().unwrap().len(), 0);
        let c = compare(&a, &b).unwrap();
        assert_eq!(c["possible_object_conflicts"].as_array().unwrap().len(), 1);
        assert_eq!(c["address_balance_or_withdrawal_dependencies_unresolved"], true);
    }
}
