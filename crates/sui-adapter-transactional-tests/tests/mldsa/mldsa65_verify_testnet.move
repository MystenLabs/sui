// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

// `mldsa65_verify` is not enabled on `testnet`, so the native aborts with `ENotSupported`
// (code 0) in `sui::mldsa`.

//# init --addresses test=0x0 --chain testnet

//# publish
module test::mldsa;

use sui::mldsa::mldsa65_verify;

public entry fun verify() {
    mldsa65_verify(&vector[], &vector[], &vector[]);
}

//# run test::mldsa::verify
