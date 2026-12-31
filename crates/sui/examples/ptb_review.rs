// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Offline review of raw unsigned TransactionData BCS, for a trusted wallet UI.
//! cargo run -p sui --example ptb_review -- unsigned.bcs
//! This does not simulate, sign, submit, or establish execution validity.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{env, fs::File, io::Read};
use sui_types::transaction::{TransactionData, TransactionKind};

const MAX_INPUT_BYTES: usize = 1024 * 1024;

fn review(bytes: &[u8]) -> Result<Value> {
    ensure!(bytes.len() <= MAX_INPUT_BYTES, "input exceeds example size limit");
    let data: TransactionData = bcs::from_bytes(bytes).context("invalid TransactionData BCS")?;
    ensure!(bcs::to_bytes(&data)? == bytes, "noncanonical BCS");
    let tx = data.as_v1();
    let TransactionKind::ProgrammableTransaction(ptb) = &tx.kind else {
        anyhow::bail!("expected a user programmable transaction");
    };

    Ok(json!({
        "version": 1,
        "transaction_digest": data.digest().to_string(),
        "sender": tx.sender.to_string(),
        "gas_owner": tx.gas_data.owner.to_string(),
        "gas_price_mist": tx.gas_data.price.to_string(),
        "gas_budget_mist": tx.gas_data.budget.to_string(),
        "gas_payment": tx.gas_data.payment,
        "expiration": tx.expiration,
        "inputs": ptb.inputs,
        "commands": ptb.commands,
        "simulation_status": "not_performed",
    }))
}

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let path = args.next().context("usage: ptb_review <unsigned.bcs>")?;
    ensure!(args.next().is_none(), "expected exactly one input path");
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    println!("{}", serde_json::to_string_pretty(&review(&bytes)?)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sui_types::{
        base_types::SuiAddress,
        transaction::{GasData, ProgrammableTransaction, TransactionDataV1, TransactionExpiration},
    };

    fn fixture(budget: u64) -> Vec<u8> {
        bcs::to_bytes(&TransactionData::V1(TransactionDataV1 {
            kind: TransactionKind::ProgrammableTransaction(ProgrammableTransaction {
                inputs: vec![],
                commands: vec![],
            }),
            sender: SuiAddress::default(),
            gas_data: GasData {
                payment: vec![],
                owner: SuiAddress::default(),
                price: 1,
                budget,
            },
            expiration: TransactionExpiration::None,
        }))
        .unwrap()
    }

    #[test]
    fn review_binds_gas_budget_and_preserves_large_integer() {
        let first = review(&fixture(9_007_199_254_740_993)).unwrap();
        let second = review(&fixture(9_007_199_254_740_994)).unwrap();
        assert_ne!(first["transaction_digest"], second["transaction_digest"]);
        assert_eq!(first["gas_budget_mist"], "9007199254740993");
        assert_eq!(first["simulation_status"], "not_performed");
    }

    #[test]
    fn rejects_malformed_and_oversized_input() {
        assert!(review(&[255]).is_err());
        assert!(review(&vec![0; MAX_INPUT_BYTES + 1]).is_err());
        let mut trailing = fixture(1000);
        trailing.push(0);
        assert!(review(&trailing).is_err());
    }
}
