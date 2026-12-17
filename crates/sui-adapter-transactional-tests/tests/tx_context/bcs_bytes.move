// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// The BCS bytes of the TxContext are all zeros, while the digest is available from `digest`

//# init --addresses test=0x0 --accounts A

//# publish
module test::m;

fun init(ctx: &mut TxContext) {
    check(ctx)
}

public fun check(ctx: &TxContext) {
    // sender (32), empty tx_hash (1), epoch (8), epoch_timestamp_ms (8), ids_created (8)
    let bytes = std::bcs::to_bytes(ctx);
    assert!(bytes.length() == 57);
    assert!(bytes.all!(|b| *b == 0));

    let digest = ctx.digest();
    assert!(digest.length() == 32);
    // at least one byte should be non-zero
    assert!(digest.any!(|b| *b != 0));
}

//# programmable --sender A
//> test::m::check();
