// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `SimulateTransaction` on kv-rpc: the simulate core from sui-rpc-api, run against a snapshot of
//! BigTable at the request's served height (see [`service`]).

mod backend;
mod epoch;
mod metrics;
mod package_cache;
mod prefetch;
#[cfg(test)]
mod prefetch_tests;
mod service;
#[cfg(test)]
mod service_tests;
mod simulator;
#[cfg(test)]
mod simulator_tests;
mod snapshot;
#[cfg(test)]
mod snapshot_tests;

pub(crate) use service::SimulationService;
