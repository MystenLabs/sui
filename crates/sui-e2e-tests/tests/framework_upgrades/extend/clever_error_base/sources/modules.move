// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

module sui_system::msim_extra_1;

#[error]
const EBeforeUpgrade: vector<u8> = b"aborted in the version before the upgrade";

entry fun clever_abort() {
    abort EBeforeUpgrade
}
