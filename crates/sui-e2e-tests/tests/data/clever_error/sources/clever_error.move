// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module clever_error::clever_error;

#[error]
const EOrdinaryPackage: vector<u8> = b"aborted in an ordinary package";

entry fun clever_abort() {
    abort EOrdinaryPackage
}
