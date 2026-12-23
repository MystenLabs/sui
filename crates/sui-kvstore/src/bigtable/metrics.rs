// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use prometheus::GaugeVec;
use prometheus::HistogramOpts;
use prometheus::HistogramVec;
use prometheus::IntCounterVec;
use prometheus::Opts;
use prometheus::Registry;
use prometheus::register_gauge_vec_with_registry;
use prometheus::register_histogram_vec_with_registry;
use prometheus::register_int_counter_vec_with_registry;

pub(crate) struct KvMetrics {
    pub cache_events: IntCounterVec,
    pub disk_events: IntCounterVec,
    pub disk_state: GaugeVec,
    pub disk_record_bytes: HistogramVec,
    pub cache_lock_contentions: IntCounterVec,
    pub cache_wire_bytes: IntCounterVec,
    pub cache_bytes: GaugeVec,
    pub cache_latency: HistogramVec,
    pub kv_get_success: IntCounterVec,
    pub kv_get_not_found: IntCounterVec,
    pub kv_get_errors: IntCounterVec,
    pub kv_get_latency_ms: HistogramVec,
    pub kv_get_batch_size: HistogramVec,
    pub kv_get_latency_ms_per_key: HistogramVec,
    pub kv_get_stream_poll_wait_ms: HistogramVec,
    pub kv_get_stream_poll_wait_ms_per_key: HistogramVec,
    pub kv_scan_success: IntCounterVec,
    pub kv_scan_not_found: IntCounterVec,
    pub kv_scan_error: IntCounterVec,
    pub kv_scan_latency_ms: HistogramVec,
    pub kv_bt_chunk_latency_ms: HistogramVec,
    pub kv_bt_read_rows_started_total: IntCounterVec,
    pub kv_bt_read_rows_retries_total: IntCounterVec,
    pub kv_bt_read_rows_gap_timeouts_total: IntCounterVec,
    pub kv_bt_chunk_rows_returned_count: IntCounterVec,
    pub kv_bt_chunk_rows_seen_count: IntCounterVec,
    pub kv_bt_flow_control_effective_qps: GaugeVec,
    pub kv_bt_flow_control_last_observation_start_qps: GaugeVec,
    pub kv_bt_flow_control_write_latency_window_avg_ms: GaugeVec,
    pub kv_bt_flow_control_write_latency_baseline_ms: GaugeVec,
    pub kv_bt_flow_control_throttle_ms: HistogramVec,
    pub kv_bt_flow_control_server_feedback_total: IntCounterVec,
    pub kv_bt_flow_control_latency_feedback_total: IntCounterVec,
    pub kv_bt_flow_control_events_total: IntCounterVec,
}

impl KvMetrics {
    #[cfg(test)]
    pub(crate) fn new(registry: &Registry) -> Arc<Self> {
        Self::for_client(registry, "test")
    }

    pub(crate) fn for_client(registry: &Registry, client_name: &str) -> Arc<Self> {
        let cache_opts =
            |name: &str, help: &str| Opts::new(name, help).const_label("client", client_name);
        Arc::new(Self {
            disk_events: register_int_counter_vec_with_registry!(
                cache_opts(
                    "kv_bt_cache_disk_events_total",
                    "Point tier events; row bytes count keys, qualifiers and values, not wire bytes. Shadow savings are estimates on completed physical demands.",
                ),
                &["mode", "event"],
                registry,
            )
            .unwrap(),
            disk_state: register_gauge_vec_with_registry!(
                cache_opts(
                    "kv_bt_cache_disk_state",
                    "Point tier resources; occupied slots include expired records until their set is reclaimed",
                ),
                &["mode", "state"],
                registry,
            )
            .unwrap(),
            disk_record_bytes: register_histogram_vec_with_registry!(
                HistogramOpts::new(
                    "kv_bt_cache_disk_record_bytes",
                    "Encoded record bytes including alignment on eligible positive admissions",
                )
                .const_label("client", client_name)
                .buckets(prometheus::exponential_buckets(64., 2., 15).unwrap()),
                &["mode"],
                registry,
            )
            .unwrap(),
            cache_events: register_int_counter_vec_with_registry!(
                cache_opts(
                    "kv_bt_cache_events_total",
                    "Hit/miss count distinct point keys or delivered scan rows; empty_hit counts initial scans proven empty by cache coverage; physical counts ReadRows attempts",
                ),
                &["table", "shape", "freshness", "event"],
                registry,
            )
            .unwrap(),
            cache_lock_contentions: register_int_counter_vec_with_registry!(
                cache_opts(
                    "kv_bt_cache_lock_contentions_total",
                    "Cache shard lock acquisitions that could not proceed immediately, by requested mode",
                ),
                &["mode"],
                registry,
            )
            .unwrap(),
            cache_wire_bytes: register_int_counter_vec_with_registry!(
                cache_opts(
                    "kv_bt_cache_wire_bytes_total",
                    "Encoded protobuf bytes of attempted ReadRows requests and consumed response messages, including retries; excludes unread messages and transport framing",
                ),
                &["table", "shape", "freshness", "direction"],
                registry,
            )
            .unwrap(),
            cache_bytes: register_gauge_vec_with_registry!(
                cache_opts(
                    "kv_bt_cache_bytes",
                    "Weighted resident bytes and nonresident rows held by cache subscriptions, excluding decoded or handed-off results",
                ),
                &["table", "shape", "freshness", "state"],
                registry,
            )
            .unwrap(),
            cache_latency: register_histogram_vec_with_registry!(
                HistogramOpts::new(
                    "kv_bt_cache_logical_read_seconds",
                    "Logical read lifetime, including time between subscriber polls",
                )
                .const_label("client", client_name)
                .buckets(prometheus::exponential_buckets(0.00001, 2.0, 23).unwrap()),
                &["table", "shape", "freshness"],
                registry,
            )
            .unwrap(),
            kv_get_success: register_int_counter_vec_with_registry!(
                "kv_get_success",
                "Number of successful fetches from kv store",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_get_not_found: register_int_counter_vec_with_registry!(
                "kv_get_not_found",
                "Number of fetches from kv store that returned not found",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_get_errors: register_int_counter_vec_with_registry!(
                "kv_get_errors",
                "Number of fetches from kv store that returned an error",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_get_latency_ms: register_histogram_vec_with_registry!(
                "kv_get_latency_ms",
                "Latency of fetches from kv store",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 24)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_get_batch_size: register_histogram_vec_with_registry!(
                "kv_get_batch_size",
                "Number of keys fetched per batch from kv store",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 20)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_get_latency_ms_per_key: register_histogram_vec_with_registry!(
                "kv_get_latency_ms_per_key",
                "Latency of fetches from kv store per key",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 24)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_get_stream_poll_wait_ms: register_histogram_vec_with_registry!(
                "kv_get_stream_poll_wait_ms",
                "Accumulated demand-visible supply wait for a successfully drained streamed BigTable multi-get: ReadRows RPC open time plus time from downstream polling for a row until that demand returns a row or natural EOF. Excludes idle time after delivering a row and before the next downstream poll. May include BigTable service time, network transit, gRPC decoding, and executor scheduling while demand is pending; pair with kv_bt_chunk_latency_ms for BigTable frontend latency. Observed only after natural successful EOF, so errors, early drops, cancellations, and item-limit truncation are absent and create survivorship bias.",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 24)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_get_stream_poll_wait_ms_per_key: register_histogram_vec_with_registry!(
                "kv_get_stream_poll_wait_ms_per_key",
                "Accumulated demand-visible supply wait per requested key for a successfully drained streamed BigTable multi-get: ReadRows RPC open time plus downstream-active row poll-to-ready time, divided by requested keys. Excludes idle time between delivered rows and later demand. May include BigTable service time, network transit, gRPC decoding, and executor scheduling; pair with kv_bt_chunk_latency_ms. Observed only after natural successful EOF, so errors, early drops, cancellations, and item-limit truncation are absent and create survivorship bias.",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 24)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_scan_success: register_int_counter_vec_with_registry!(
                "kv_scan_success",
                "Number of successful scans from kv store",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_scan_not_found: register_int_counter_vec_with_registry!(
                "kv_scan_not_found",
                "Number of fetches from kv store that returned not found",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_scan_error: register_int_counter_vec_with_registry!(
                "kv_scan_error",
                "Number of scans from kv store that returned an error",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_scan_latency_ms: register_histogram_vec_with_registry!(
                "kv_scan_latency_ms",
                "Latency of scans from kv store",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 24)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_bt_chunk_latency_ms: register_histogram_vec_with_registry!(
                "kv_bt_chunk_latency_ms",
                "BigTable frontend latency from received request stats; excludes reads dropped before stats arrive",
                &["client", "table"],
                prometheus::exponential_buckets(1.0, 1.6, 24)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_bt_read_rows_started_total: register_int_counter_vec_with_registry!(
                "kv_bt_read_rows_started_total",
                "ReadRows RPCs initiated per table; incremented at RPC start, covering point multi-gets and range scans alike",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_bt_read_rows_retries_total: register_int_counter_vec_with_registry!(
                "kv_bt_read_rows_retries_total",
                "ReadRows attempts started after an earlier attempt of the same read failed, by reason: gap_timeout (no response message within the gap timeout), quarantine (the attempt's channel was quarantined), other (an Unavailable status, a stream BigTable refused with a GOAWAY, a stream cut off by its connection failing, or a request never sent because its connection closed). Each retry is a ReadRows RPC beyond kv_bt_read_rows_started_total and resumes after the last row already returned",
                &["client", "table", "reason"],
                registry,
            )
            .unwrap(),
            kv_bt_read_rows_gap_timeouts_total: register_int_counter_vec_with_registry!(
                "kv_bt_read_rows_gap_timeouts_total",
                "ReadRows attempts abandoned because the caller waited longer than the gap timeout for the next response message, by phase: headers (waiting for the response to start) or body (waiting for a later message)",
                &["client", "table", "phase"],
                registry,
            )
            .unwrap(),
            kv_bt_chunk_rows_returned_count: register_int_counter_vec_with_registry!(
                "kv_bt_chunk_rows_returned_count",
                "Rows returned according to received BigTable request stats; excludes reads dropped before stats arrive",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_bt_chunk_rows_seen_count: register_int_counter_vec_with_registry!(
                "kv_bt_chunk_rows_seen_count",
                "Rows seen according to received BigTable request stats; excludes reads dropped before stats arrive",
                &["client", "table"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_effective_qps: register_gauge_vec_with_registry!(
                "kv_bt_flow_control_effective_qps",
                "Effective MutateRows admission limit in requests per second",
                &["client"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_last_observation_start_qps: register_gauge_vec_with_registry!(
                "kv_bt_flow_control_last_observation_start_qps",
                "MutateRows start rate from the most recently completed feedback observation; may remain unchanged between observations",
                &["client"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_write_latency_window_avg_ms: register_gauge_vec_with_registry!(
                "kv_bt_flow_control_write_latency_window_avg_ms",
                "Window-average MutateRows RPC latency observed by BigTable batch-write flow control",
                &["client"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_write_latency_baseline_ms: register_gauge_vec_with_registry!(
                "kv_bt_flow_control_write_latency_baseline_ms",
                "Learned healthy-baseline MutateRows RPC latency used for flow-control classification",
                &["client"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_throttle_ms: register_histogram_vec_with_registry!(
                "kv_bt_flow_control_throttle_ms",
                "Time spent waiting for BigTable adaptive batch-write flow-control admission",
                &["client"],
                prometheus::exponential_buckets(1.0, 1.6, 32)
                    .unwrap()
                    .to_vec(),
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_server_feedback_total: register_int_counter_vec_with_registry!(
                "kv_bt_flow_control_server_feedback_total",
                "Valid Bigtable MutateRows RateLimitInfo messages by factor direction (decrease, neutral, or increase) and client handling outcome (queued or rejected)",
                &["client", "direction", "outcome"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_latency_feedback_total: register_int_counter_vec_with_registry!(
                "kv_bt_flow_control_latency_feedback_total",
                "Latency-derived feedback generated by Bigtable adaptive batch-write flow control (decrease, reanchor, or increase)",
                &["client", "direction"],
                registry,
            )
            .unwrap(),
            kv_bt_flow_control_events_total: register_int_counter_vec_with_registry!(
                "kv_bt_flow_control_events_total",
                "BigTable adaptive batch-write flow-control feedback and observation lifecycle events",
                &["client", "event"],
                registry,
            )
            .unwrap(),
        })
    }
}
