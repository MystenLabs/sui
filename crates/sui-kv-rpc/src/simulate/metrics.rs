// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Metrics of `SimulateTransaction` requests. See the operations notes in [`super`] for how to
//! read them.

use std::time::Duration;

use prometheus::Histogram;
use prometheus::IntCounter;
use prometheus::IntCounterVec;
use prometheus::IntGauge;
use prometheus::Registry;
use prometheus::register_histogram_with_registry;
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_counter_with_registry;
use prometheus::register_int_gauge_with_registry;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

use super::snapshot::RequestCounts;

/// The buckets of a count of BigTable reads or objects per request. A transaction may have up to
/// 2048 input objects, each of which can cost two reads.
const READ_BUCKETS: &[f64] = &[
    0.0, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1024.0, 2048.0, 4096.0,
];

/// The buckets of the runs of a request's transaction. The core runs a transaction once, a second
/// time when it estimates the budget first, and a third time when it first tries the transaction
/// without gas.
const EXECUTION_BUCKETS: &[f64] = &[0.0, 1.0, 2.0, 3.0];

/// The metrics of the requests that a simulation service runs.
pub(super) struct SimulationMetrics {
    waiting: IntGauge,
    running: IntGauge,
    permit_wait_ms: Histogram,
    prefetch_ms: Histogram,
    prefetch_reads: Histogram,
    prefetch_failures: IntCounter,
    prefetch_hits: Histogram,
    prefetch_misses: Histogram,
    prefetch_unused: Histogram,
    blocking_reads: Histogram,
    blocked_ms: Histogram,
    executions: Histogram,
    snapshot_failures: IntCounterVec,
}

/// Counts a request as waiting for a permit until it is dropped, and then records how long the
/// request waited.
pub(super) struct WaitingForPermit<'a> {
    metrics: &'a SimulationMetrics,
    started: Instant,
}

/// A request's permit, counted as running until it is dropped.
pub(super) struct HeldPermit {
    _permit: OwnedSemaphorePermit,
    running: IntGauge,
}

impl SimulationMetrics {
    pub(super) fn new(registry: &Registry) -> Self {
        Self {
            waiting: register_int_gauge_with_registry!(
                "kv_rpc_simulate_waiting_requests",
                "SimulateTransaction requests waiting for a permit. A request waits up to its \
                 timeout and then answers Unavailable.",
                registry,
            )
            .unwrap(),
            running: register_int_gauge_with_registry!(
                "kv_rpc_simulate_running_requests",
                "SimulateTransaction permits held. A request holds its permit until its \
                 simulation returns, also past its timeout, so this bounds the threads of \
                 tokio's blocking pool that simulations hold.",
                registry,
            )
            .unwrap(),
            permit_wait_ms: register_histogram_with_registry!(
                "kv_rpc_simulate_permit_wait_ms",
                "Time a SimulateTransaction request waited for a permit, whether or not it got \
                 one.",
                latency_ms_buckets(),
                registry,
            )
            .unwrap(),
            prefetch_ms: register_histogram_with_registry!(
                "kv_rpc_simulate_prefetch_ms",
                "Time a SimulateTransaction request spent reading what it names before its \
                 simulation ran, per request whose prefetch finished.",
                latency_ms_buckets(),
                registry,
            )
            .unwrap(),
            prefetch_reads: register_histogram_with_registry!(
                "kv_rpc_simulate_prefetch_reads",
                "BigTable reads that a SimulateTransaction request made before its simulation \
                 ran, per request that took a snapshot. A multi-get counts as one read.",
                READ_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            prefetch_failures: register_int_counter_with_registry!(
                "kv_rpc_simulate_prefetch_failures_total",
                "SimulateTransaction prefetch reads that failed or timed out, and rows they \
                 returned that do not decode. The request reads each such object again if it \
                 needs it.",
                registry,
            )
            .unwrap(),
            prefetch_hits: register_histogram_with_registry!(
                "kv_rpc_simulate_prefetch_hits",
                "Objects whose version a SimulateTransaction request's prefetch read and its \
                 simulation then looked up, per request that took a snapshot.",
                READ_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            prefetch_misses: register_histogram_with_registry!(
                "kv_rpc_simulate_prefetch_misses",
                "Objects whose version a SimulateTransaction request's simulation looked up and \
                 found in no cache of the request, per request that took a snapshot. Each such \
                 look-up blocks on a BigTable read, unless an earlier read failed. The prefetch \
                 hit rate is hits / (hits + misses).",
                READ_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            prefetch_unused: register_histogram_with_registry!(
                "kv_rpc_simulate_prefetch_unused",
                "Objects whose version a SimulateTransaction request's prefetch read and its \
                 simulation never looked up, per request that took a snapshot.",
                READ_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            blocking_reads: register_histogram_with_registry!(
                "kv_rpc_simulate_blocking_reads",
                "BigTable reads that blocked a SimulateTransaction request's thread while its \
                 simulation ran, each for a round trip, per request that took a snapshot.",
                READ_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            blocked_ms: register_histogram_with_registry!(
                "kv_rpc_simulate_blocked_ms",
                "Time a SimulateTransaction request's thread spent blocked on BigTable reads \
                 while its simulation ran, per request that took a snapshot.",
                latency_ms_buckets(),
                registry,
            )
            .unwrap(),
            executions: register_histogram_with_registry!(
                "kv_rpc_simulate_executions",
                "Times the simulate core ran a SimulateTransaction request's transaction, per \
                 request that took a snapshot: once, again when it estimates the budget first, \
                 and again when it first tries the transaction without gas. A run that the \
                 executor refuses before it executes counts too.",
                EXECUTION_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            snapshot_failures: register_int_counter_vec_with_registry!(
                "kv_rpc_simulate_snapshot_failures_total",
                "SimulateTransaction requests that took a snapshot and that a failed BigTable \
                 read stopped, by the kind of the first failure: read_error, read_timeout, \
                 deadline, cancelled, or inconsistent.",
                &["kind"],
                registry,
            )
            .unwrap(),
        }
    }

    /// Count a request as waiting for a permit until the returned guard is dropped.
    pub(super) fn wait_for_permit(&self) -> WaitingForPermit<'_> {
        self.waiting.inc();
        WaitingForPermit {
            metrics: self,
            started: Instant::now(),
        }
    }

    /// Count `permit` as running until the returned permit is dropped.
    pub(super) fn hold(&self, permit: OwnedSemaphorePermit) -> HeldPermit {
        self.running.inc();
        HeldPermit {
            _permit: permit,
            running: self.running.clone(),
        }
    }

    /// Record a request's prefetch, which took `took`.
    pub(super) fn observe_prefetch(&self, took: Duration) {
        self.prefetch_ms.observe(milliseconds(took));
    }

    /// Record what a request that took a snapshot did through it, once the request ends.
    pub(super) fn observe_request(&self, counts: &RequestCounts) {
        self.prefetch_reads.observe(counts.prefetch() as f64);
        self.prefetch_failures.inc_by(counts.prefetch_failures());
        self.prefetch_hits.observe(counts.prefetch_hits() as f64);
        self.prefetch_misses
            .observe(counts.prefetch_misses() as f64);
        self.prefetch_unused
            .observe(counts.prefetch_unused() as f64);
        self.blocking_reads.observe(counts.blocking() as f64);
        self.blocked_ms.observe(milliseconds(counts.blocked()));
        self.executions.observe(counts.executions() as f64);
        if let Some(kind) = counts.failure() {
            self.snapshot_failures.with_label_values(&[kind]).inc();
        }
    }
}

impl Drop for WaitingForPermit<'_> {
    fn drop(&mut self) {
        self.metrics.waiting.dec();
        self.metrics
            .permit_wait_ms
            .observe(milliseconds(self.started.elapsed()));
    }
}

impl Drop for HeldPermit {
    fn drop(&mut self) {
        self.running.dec();
    }
}

/// The buckets of a duration in milliseconds, from 0.5 ms to about a minute.
fn latency_ms_buckets() -> Vec<f64> {
    prometheus::exponential_buckets(0.5, 2.0, 18).expect("valid latency buckets")
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}
