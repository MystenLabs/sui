// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#[cfg(not(msim))]
use std::time::Duration;

use prometheus::Registry;
#[cfg(not(msim))]
use prometheus::{register_counter_vec_with_registry, register_int_gauge_vec_with_registry};
use sui_config::{NodeConfig, RpcConfig};
use tokio::runtime::Runtime;
#[cfg(not(msim))]
use tokio::runtime::RuntimeMetrics;

/// How often [`SuiRuntimes::start_metrics`] samples each runtime.
#[cfg(not(msim))]
const RUNTIME_METRICS_INTERVAL: Duration = Duration::from_secs(5);

pub struct SuiRuntimes {
    // Order in this struct is the order in which runtimes are stopped
    /// Serves RPC, on nodes that serve it, so that RPC load cannot take every core from execution
    /// and consensus. Sized by `RpcConfig::worker_threads`.
    pub rpc: Option<Runtime>,
    pub sui_node: Runtime,
    pub metrics: Runtime,
}

impl SuiRuntimes {
    pub fn new(config: &NodeConfig) -> Self {
        let default_rpc_config = RpcConfig::default();
        let rpc_config = config.rpc().unwrap_or(&default_rpc_config);
        // Matches when `SuiNode` starts its RPC servers: always on fullnodes, and on validators
        // that opt in.
        let serves_rpc =
            config.intended_node_role().is_fullnode() || rpc_config.enable_validator_rpc();
        let rpc = serves_rpc.then(|| {
            tokio::runtime::Builder::new_multi_thread()
                // At most 15 bytes, the limit of Linux thread names, so that tools such as
                // `top -H` tell these threads apart from `sui-node-runtime` ones.
                .thread_name("sui-rpc-runtime")
                .worker_threads(rpc_config.worker_threads())
                .enable_all()
                .build()
                .unwrap()
        });
        let sui_node = tokio::runtime::Builder::new_multi_thread()
            .thread_name("sui-node-runtime")
            .enable_all()
            .build()
            .unwrap();
        let metrics = tokio::runtime::Builder::new_multi_thread()
            .thread_name("metrics-runtime")
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        Self {
            rpc,
            sui_node,
            metrics,
        }
    }

    /// Simulated runtimes have no metrics to export.
    #[cfg(msim)]
    pub fn start_metrics(&self, _registry: &Registry) {}

    /// Exports how busy each runtime is to `registry`, sampled by a task on the metrics runtime.
    /// `rate(tokio_runtime_busy_seconds[1m]) / tokio_runtime_worker_threads` is the fraction of
    /// time a runtime's worker threads spend running tasks; near 1, the runtime is saturated.
    #[cfg(not(msim))]
    pub fn start_metrics(&self, registry: &Registry) {
        let worker_threads = register_int_gauge_vec_with_registry!(
            "tokio_runtime_worker_threads",
            "Number of worker threads of the Tokio runtime",
            &["runtime"],
            registry
        )
        .unwrap();
        let busy_seconds = register_counter_vec_with_registry!(
            "tokio_runtime_busy_seconds",
            "Total time the worker threads of the Tokio runtime have spent running tasks",
            &["runtime"],
            registry
        )
        .unwrap();
        let global_queue_depth = register_int_gauge_vec_with_registry!(
            "tokio_runtime_global_queue_depth",
            "Number of tasks waiting in the global queue of the Tokio runtime",
            &["runtime"],
            registry
        )
        .unwrap();
        let alive_tasks = register_int_gauge_vec_with_registry!(
            "tokio_runtime_alive_tasks",
            "Number of tasks alive in the Tokio runtime",
            &["runtime"],
            registry
        )
        .unwrap();

        // Each runtime with the total busy time of its workers at the previous sample.
        let mut runtimes: Vec<(&'static str, RuntimeMetrics, Duration)> = [
            ("rpc", self.rpc.as_ref()),
            ("sui_node", Some(&self.sui_node)),
            ("metrics", Some(&self.metrics)),
        ]
        .into_iter()
        .filter_map(|(name, runtime)| {
            runtime.map(|runtime| (name, runtime.metrics(), Duration::ZERO))
        })
        .collect();

        self.metrics.spawn(async move {
            let mut interval = tokio::time::interval(RUNTIME_METRICS_INTERVAL);
            loop {
                interval.tick().await;
                for (name, metrics, last_busy) in &mut runtimes {
                    let name = *name;
                    let workers = metrics.num_workers();
                    let busy: Duration = (0..workers)
                        .map(|worker| metrics.worker_total_busy_duration(worker))
                        .sum();
                    busy_seconds
                        .with_label_values(&[name])
                        .inc_by(busy.saturating_sub(*last_busy).as_secs_f64());
                    *last_busy = busy;
                    worker_threads
                        .with_label_values(&[name])
                        .set(workers as i64);
                    global_queue_depth
                        .with_label_values(&[name])
                        .set(metrics.global_queue_depth() as i64);
                    alive_tasks
                        .with_label_values(&[name])
                        .set(metrics.num_alive_tasks() as i64);
                }
            }
        });
    }
}
