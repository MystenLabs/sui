// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `SimulateTransaction` on kv-rpc: the simulate core from sui-rpc-api, run against a snapshot of
//! BigTable at the request's served height (see [`service`]).
//!
//! # Operations
//!
//! A request's latency is its wait for a permit, its snapshot, its prefetch, its simulation, and
//! the rendering of its response, which can read BigTable to resolve a clever error. The prefetch
//! reads what the request names concurrently, in two rounds, within one read timeout (see
//! [`prefetch`]). The transaction discovers some objects only as it runs, such as dynamic fields.
//! A cold latest read makes one `objects_v2` scan with contents at the served checkpoint. A
//! shared version-cache hit skips that scan. The first simulation of an epoch also
//! builds the epoch's executor, whose VM then loads and verifies the system packages.
//!
//! The metrics to watch (see [`metrics`]):
//!
//! - `kv_rpc_simulate_waiting_requests` and `kv_rpc_simulate_permit_wait_ms`. Requests wait for a
//!   permit without a bound on how many wait, each up to its timeout, and then answer
//!   `Unavailable`. A growing wait means that `simulate-transaction-max-concurrency` is too low
//!   for the load, or that simulations are slow.
//! - `kv_rpc_simulate_running_requests`, at most `simulate-transaction-max-concurrency`. Each
//!   running simulation holds a thread of tokio's blocking pool until it returns, also past its
//!   timeout. Each request also reads BigTable through its own limiter, of
//!   `request-bigtable-concurrency` reads at once, so the two settings together bound the
//!   simulations' reads in flight.
//! - `kv_rpc_simulate_prefetch_hits` and `kv_rpc_simulate_prefetch_misses`. The prefetch's hit
//!   rate is hits / (hits + misses). `kv_rpc_simulate_blocking_reads` and
//!   `kv_rpc_simulate_blocked_ms` measure logical blocking reads and their duration, including
//!   reads of older versions that follow a latest lookup and hits in the shared cache.
//! - `kv_rpc_simulate_snapshot_failures_total`, the requests that a failed read stopped, by kind.
//!   `read_timeout` points at slow BigTable reads. `deadline` means that the request ran out of
//!   time in a read or before one, which a long wait for a permit can cause too. `cancelled` means
//!   that the client went away during the simulation. `inconsistent` points at missing or
//!   invalid accumulator data.
//!
//! No metric measures the VM's package cache. The VM of an epoch's executor caches every package
//! that it loads, without a bound, until the epoch ends, as a fullnode's does. The adapter does
//! not update `move_vm_package_cache_count` or `move_vm_total_arena_size_bytes` in dev-inspect,
//! the mode in which simulations run, so they stay at zero, and the process's memory is the
//! signal.
//!
//! A replica simulates only in an epoch whose protocol version this binary supports, and answers
//! `Unavailable` in any other. Release kv-rpc to production before the network upgrades to a new
//! protocol version, as fullnodes are.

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
