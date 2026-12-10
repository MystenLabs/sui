// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `SimulateTransaction` on kv-rpc: the simulate core from sui-rpc-api, run against a snapshot of
//! BigTable at the request's served height.

#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the SimulateTransaction handler is not wired to the snapshot store yet"
    )
)]

mod package_cache;
mod snapshot;
#[cfg(test)]
mod snapshot_tests;
