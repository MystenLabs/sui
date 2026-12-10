// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module clever_abort::clever_abort;

#[error]
const ENotAllowed: vector<u8> = b"This call always aborts";

/// Aborts with a clever error.
public fun fail() {
    abort ENotAllowed
}
