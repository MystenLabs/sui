// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// Before protocol version 147, the BCS bytes of the TxContext contain the digest

//# init --protocol-version 146 --addresses test=0x0 --accounts A

//# publish
module test::m;

public fun check(ctx: &TxContext) {
    // sender (32), tx_hash (1 + 32), epoch (8), epoch_timestamp_ms (8), ids_created (8)
    let bytes = std::bcs::to_bytes(ctx);
    assert!(bytes.length() == 89);
    assert!(bytes[32] == 32);
    // at least one byte should be non-zero
    assert!(vector::tabulate!(32, |i| bytes[33 + i]).any!(|b| *b != 0));
}

//# programmable --sender A
//> test::m::check();
