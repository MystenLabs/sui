// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A client-private FIFO for exact, positive point answers. A missing row is
//! never evidence for this tier, irrespective of its L1 gap certificate.

mod directory;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;

use anyhow::Result;
use bytes::{BufMut, Bytes};
use parking_lot::Mutex;
use prometheus::{GaugeVec, Histogram, IntCounterVec};

use super::{Cache, KvMetrics, Projection, Row, Scope, Stamp};
use crate::{DiskCacheConfig, DiskCacheMode};
use directory::{Directory, MAX_RECORD, UNIT};

impl DiskCacheConfig {
    pub fn validate(&self) -> Result<()> {
        directory::validate(self.capacity_bytes, self.index_capacity_bytes)
    }
}

impl Cache {
    pub(in crate::bigtable::client) fn enable_disk(
        &mut self,
        config: DiskCacheConfig,
        metrics: Option<&KvMetrics>,
    ) -> Result<()> {
        match config.mode {
            DiskCacheMode::Shadow => {
                let metrics = Metrics::new(metrics, "shadow");
                self.disk = Some(Shadow {
                    directory: Mutex::new(Directory::new(
                        config.capacity_bytes,
                        config.index_capacity_bytes,
                        &metrics,
                    )?),
                    hash: RandomState::new(),
                    tag: RandomState::new(),
                    metrics,
                });
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Metrics(Option<Handles>);

struct Handles {
    mode: &'static str,
    events: IntCounterVec,
    state: GaugeVec,
    sizes: Histogram,
}

impl Metrics {
    fn new(metrics: Option<&KvMetrics>, mode: &'static str) -> Self {
        Self(metrics.map(|m| Handles {
            mode,
            events: m.disk_events.clone(),
            state: m.disk_state.clone(),
            sizes: m.disk_record_bytes.with_label_values(&[mode]),
        }))
    }

    fn count(&self, event: &str, amount: u64) {
        if amount != 0
            && let Some(m) = &self.0
        {
            m.events.with_label_values(&[m.mode, event]).inc_by(amount);
        }
    }

    fn set(&self, name: &str, value: u64) {
        if let Some(m) = &self.0 {
            m.state.with_label_values(&[m.mode, name]).set(value as f64);
        }
    }

    fn record(&self, len: usize) {
        if let Some(m) = &self.0 {
            m.sizes.observe(len as f64);
        }
    }
}

/// Encode the certified request, not the returned qualifiers. The outer length
/// frames the last field; every variable-length interior field is delimited.
fn namespace(scope: &Scope) -> Bytes {
    let mut bytes = Vec::new();
    bytes.put_u32_le(scope.table.len() as u32);
    bytes.extend_from_slice(scope.table.as_bytes());
    match &scope.policy.projection {
        Projection::All => bytes.push(0),
        Projection::Columns(columns) => {
            bytes.push(1);
            for column in columns {
                bytes.put_u32_le(column.len() as u32);
                bytes.extend_from_slice(column);
            }
        }
        Projection::Exact(filter) => {
            bytes.push(2);
            bytes.extend_from_slice(filter);
        }
        Projection::AsOf {
            identity,
            end_micros,
        } => {
            bytes.push(3);
            bytes.put_i64_le(*end_micros);
            bytes.extend_from_slice(identity);
        }
    }
    bytes.into()
}

// Marker, absolute position, timestamp, namespace/key lengths, cell count,
// two u32 lengths per cell and a checksum over the entire padded record.
const FIXED: usize = 4 + 8 + 8 + 4 + 4 + 4 + 8;

fn row_bytes(row: &Row) -> usize {
    row.key.len() + Row::cell_bytes(&row.cells)
}

fn record_len(namespace: &[u8], row: &Row) -> usize {
    (FIXED + namespace.len() + row_bytes(row) + 8 * row.cells.len()).next_multiple_of(UNIT as usize)
}

pub(super) struct Shadow {
    directory: Mutex<Directory<u64>>,
    hash: RandomState,
    tag: RandomState,
    metrics: Metrics,
}

enum Probe {
    Bypass,
    Hit,
    Miss { hash: u64, tag: u64 },
}

pub(super) struct Demand {
    namespace: Bytes,
    probes: VecDeque<Probe>,
    total: u64,
    hits: u64,
    bytes: u64,
}

impl Shadow {
    pub(super) fn probe(&self, scope: &Scope, keys: &[Bytes]) -> Box<Demand> {
        let namespace = namespace(scope);
        let probes = keys
            .iter()
            .map(|key| {
                if scope.policy.facts(key).row != Stamp::Immutable {
                    self.metrics.count("bypass_keys", 1);
                    return Probe::Bypass;
                }
                let hash = self.hash.hash_one((&namespace, key));
                let tag = self.tag.hash_one((&namespace, key));
                if self.directory.lock().lookup(hash, tag).is_some() {
                    Probe::Hit
                } else {
                    Probe::Miss { hash, tag }
                }
            })
            .collect();
        Box::new(Demand {
            namespace,
            probes,
            total: keys.len() as u64,
            hits: 0,
            bytes: 0,
        })
    }
}

impl Demand {
    /// The wire advances slots in request order, including skipped keys. A
    /// cancelled or failed suffix cannot contribute a completed batch.
    pub(super) fn resolve(&mut self, shadow: &Shadow, row: Option<&Arc<Row>>) {
        let metrics = &shadow.metrics;
        match (self.probes.pop_front().unwrap(), row) {
            (Probe::Bypass, _) => {}
            (_, None) => metrics.count("absent_keys", 1),
            (Probe::Hit, Some(row)) => {
                self.hits += 1;
                self.bytes += row_bytes(row) as u64;
            }
            (Probe::Miss { hash, tag }, Some(row)) => {
                let len = record_len(&self.namespace, row);
                let mut directory = shadow.directory.lock();
                if len > MAX_RECORD || len as u64 > directory.capacity {
                    metrics.count("oversize", 1);
                } else if let Some(locator) = directory.reserve(hash, len, metrics) {
                    directory.publish(hash, tag, locator, metrics);
                }
            }
        }
        if self.probes.is_empty() {
            metrics.count("hit_keys", self.hits);
            metrics.count("hit_row_bytes", self.bytes);
            metrics.count("remaining_keys", self.total - self.hits);
            metrics.count(
                if self.hits == self.total {
                    "full_batches"
                } else if self.hits == 0 {
                    "miss_batches"
                } else {
                    "partial_batches"
                },
                1,
            );
        }
    }
}
