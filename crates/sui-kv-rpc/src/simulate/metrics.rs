// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Metrics of `SimulateTransaction` requests.

use prometheus::Histogram;
use prometheus::IntCounter;
use prometheus::Registry;
use prometheus::register_histogram_with_registry;
use prometheus::register_int_counter_with_registry;

use super::snapshot::ReadCounts;

/// The buckets of a count of BigTable reads per request. A transaction may have up to 2048 input
/// objects, each of which can cost two reads.
const READ_BUCKETS: &[f64] = &[
    0.0, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0, 1024.0, 2048.0, 4096.0,
];

/// The metrics of the requests that a simulation service runs.
pub(super) struct SimulationMetrics {
    prefetch_reads: Histogram,
    prefetch_failures: IntCounter,
    blocking_reads: Histogram,
}

impl SimulationMetrics {
    pub(super) fn new(registry: &Registry) -> Self {
        Self {
            prefetch_reads: register_histogram_with_registry!(
                "kv_rpc_simulate_prefetch_reads",
                "BigTable reads that a SimulateTransaction request made before its simulation \
                 ran, per request that took a snapshot. A multi-get counts as one read.",
                READ_BUCKETS.to_vec(),
                registry,
            )
            .unwrap(),
            prefetch_failures: register_int_counter_with_registry!(
                "kv_rpc_simulate_prefetch_failures",
                "SimulateTransaction prefetch reads that failed or timed out, and rows they \
                 returned that do not decode. The request reads each such object again if it \
                 needs it.",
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
        }
    }

    /// Record the reads of a request that took a snapshot, once the request ends.
    pub(super) fn observe_reads(&self, reads: &ReadCounts) {
        self.prefetch_reads.observe(reads.prefetch() as f64);
        self.prefetch_failures.inc_by(reads.prefetch_failures());
        self.blocking_reads.observe(reads.blocking() as f64);
    }
}
