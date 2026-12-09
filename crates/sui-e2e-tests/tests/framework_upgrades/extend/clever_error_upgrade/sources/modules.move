// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module sui_system::msim_extra_1;

#[error]
const EAfterUpgrade: vector<u8> = b"aborted in the upgraded version";

entry fun clever_abort() {
    abort EAfterUpgrade
}
