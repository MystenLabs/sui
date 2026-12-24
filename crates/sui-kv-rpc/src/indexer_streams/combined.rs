// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Each writer supplies a complete stream. Only the first copy of a covered range
//! invalidates residents. Every copy can advance the other pipelines.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Context as _;
use anyhow::ensure;
use parking_lot::Mutex;
use prometheus::IntCounter;
use prometheus::IntCounterVec;
use prometheus::Registry;
use prometheus::register_int_counter_vec_with_registry;
use prometheus::register_int_counter_with_registry;
use sui_futures::service::Service;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_kvstore::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE as VERSIONS;
use sui_kvstore::rpc::proto::v1alpha::SubscribeObjectVersionsResponse;
use sui_kvstore::rpc::proto::v1alpha::subscribe_object_versions_response::Coverage;
use sui_kvstore::rpc::watermark_service::MAX_CHANGE_BYTES;
use sui_kvstore::rpc::watermark_service::MAX_CHANGE_CHECKPOINTS;
use sui_kvstore::rpc::watermark_service::decode_watermark;
use sui_kvstore::streamed_watermarks::instance_endpoint;
use sui_types::base_types::ObjectID;

use crate::KvRpcServer;
use crate::version_cache::VersionCache;

mod subscription;
#[cfg(test)]
mod tests;

type Progress = HashMap<&'static str, CommitterWatermark>;

/// The endpoint's previous checkpoint validates its own no-op claims. Only the
/// shared frontier decides whether a range is already covered.
#[derive(Clone, Copy)]
enum Position {
    Initial(Option<u64>),
    Update(u64),
}

pub(crate) struct VersionStreams {
    pub(crate) cache: Arc<VersionCache>,
    // Writers take this lock before entering the cache. Readers take only the cache
    // lock. Neither path holds a served-watermark watch borrow while acquiring a lock.
    frontier: Mutex<Frontier>,
    events: IntCounterVec,
    received_bytes: IntCounter,
    applied_bytes: IntCounter,
}

#[derive(Default)]
struct Frontier {
    /// Only configured pipelines enter this map, including during startup before readiness.
    progress: Progress,
    /// When true, the version entry in `progress` is also the cache's applied H.
    /// A legacy advance can certify rows for ordinary reads but cannot certify intervals.
    covered: bool,
}

impl Frontier {
    fn height(&self) -> Option<u64> {
        self.progress
            .get(VERSIONS)
            .map(|w| w.checkpoint_hi_inclusive)
    }

    fn cursor(&self) -> Option<u64> {
        self.height().filter(|_| self.covered)
    }

    fn publish(&mut self, server: &KvRpcServer, updates: Progress) {
        let mut changed = false;
        for (name, sample) in updates {
            if self
                .progress
                .get(name)
                .is_none_or(|old| sample.checkpoint_hi_inclusive > old.checkpoint_hi_inclusive)
            {
                self.progress.insert(name, sample);
                changed = true;
            }
        }
        if changed
            && let Ok(watermarks) = server
                .served_pipelines
                .watermarks(|name| self.progress.get(name).copied())
        {
            server.publish_watermarks(watermarks);
        }
    }
}

/// A missing pipeline may never produce another notification. Wait longer than the
/// combined and legacy handshakes, then report until the first complete snapshot.
async fn report_missing_pipelines(server: KvRpcServer) -> anyhow::Result<()> {
    let streams = server.version_streams.get().unwrap();
    loop {
        tokio::time::sleep(super::MISSING_PIPELINES_LOG_INTERVAL).await;
        let frontier = streams.frontier.lock();
        match server
            .served_pipelines
            .watermarks(|name| frontier.progress.get(name).copied())
        {
            Ok(_) => return Ok(()),
            Err(missing) => tracing::warn!(
                ?missing,
                "No indexer has streamed a watermark for these served pipelines"
            ),
        }
    }
}

impl VersionStreams {
    pub(crate) fn new(capacity_bytes: usize, registry: &Registry) -> anyhow::Result<Self> {
        Ok(Self {
            cache: Arc::new(VersionCache::new(capacity_bytes, registry)),
            frontier: Mutex::default(),
            events: register_int_counter_vec_with_registry!(
                "kv_rpc_object_version_stream_events_total",
                "Object-version subscription events by outcome",
                &["event"],
                registry,
            )?,
            received_bytes: register_int_counter_with_registry!(
                "kv_rpc_object_version_stream_received_bytes_total",
                "Packed changed object IDs received across all writers",
                registry,
            )?,
            applied_bytes: register_int_counter_with_registry!(
                "kv_rpc_object_version_stream_applied_bytes_total",
                "Packed changed object IDs applied to simulation versions",
                registry,
            )?,
        })
    }

    pub(crate) fn follow(server: &KvRpcServer, urls: &[String]) -> anyhow::Result<Service> {
        let endpoints = urls
            .iter()
            .map(|url| instance_endpoint(url))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut service = Service::new().spawn_aborting(report_missing_pipelines(server.clone()));
        for endpoint in endpoints {
            service = service.spawn_aborting(subscription::follow(server.clone(), endpoint));
        }
        Ok(service)
    }

    fn event(&self, event: &'static str) {
        self.events.with_label_values(&[event]).inc();
    }

    fn apply(
        &self,
        server: &KvRpcServer,
        position: Position,
        response: SubscribeObjectVersionsResponse,
    ) -> anyhow::Result<u64> {
        let mut updates = Progress::new();
        for wire in response.watermarks {
            let (name, watermark) =
                decode_watermark(wire).context("incomplete durable watermark")?;
            if let Some(name) = server.served_pipelines.names().find(|&n| n == name) {
                ensure!(
                    updates.insert(name, watermark).is_none(),
                    "duplicate pipeline {name}"
                );
            }
        }
        let version = updates.get(VERSIONS).map(|w| w.checkpoint_hi_inclusive);
        let coverage = response
            .coverage
            .context("missing object-version coverage")?;
        let previous = match position {
            Position::Initial(resume) => {
                ensure!(version.is_some(), "missing initial version watermark");
                ensure!(
                    resume.is_some() || matches!(coverage, Coverage::Reset(_)),
                    "expected an initial reset"
                );
                resume
            }
            Position::Update(cursor) => Some(cursor),
        };
        let mut frontier = self.frontier.lock();
        let height = frontier.height();
        match coverage {
            Coverage::Changes(changes) => {
                let from = changes.from_exclusive.context("missing start")?;
                let through = changes.through_inclusive.context("missing end")?;
                let ids = changes.packed_ids.context("missing changed IDs")?;
                ensure!(
                    from < through
                        && through - from <= MAX_CHANGE_CHECKPOINTS
                        && version == Some(through),
                    "invalid change range"
                );
                ensure!(
                    ids.len() <= MAX_CHANGE_BYTES && ids.len().is_multiple_of(ObjectID::LENGTH),
                    "invalid packed IDs"
                );
                self.received_bytes.inc_by(ids.len() as u64);
                let applied = height.context("changes without a baseline")?;
                ensure!(from <= applied, "hole in version history after {applied}");
                if through < applied || (through == applied && frontier.covered) {
                    self.event("duplicate");
                } else if frontier.covered {
                    // The complete union includes every change in (applied, through]. We
                    // cannot subtract IDs in the prefix: they could occur again in the suffix.
                    self.cache.advance(applied, through, &ids)?;
                    self.applied_bytes.inc_by(ids.len() as u64);
                    self.event(if from < applied {
                        "overlap"
                    } else if matches!(position, Position::Initial(_)) {
                        "replay"
                    } else {
                        "changes"
                    });
                } else {
                    // A legacy writer advanced admission without IDs. The verified writer
                    // has caught up; establish a fresh baseline, never reuse pre-gap evidence.
                    self.rebase(&mut frontier, through);
                }
            }
            Coverage::Reset(reset) => {
                let through = reset.through_inclusive.context("missing baseline")?;
                ensure!(
                    version == Some(through),
                    "reset does not match durable progress"
                );
                if version > height || (version == height && !frontier.covered) {
                    self.rebase(&mut frontier, through);
                } else {
                    self.event("stale_reset");
                }
            }
            Coverage::NoVersionAdvance(_) => {
                ensure!(
                    previous.is_some()
                        && previous <= height
                        && (version.is_none() || version == previous),
                    "uncertified version advance"
                );
            }
        }
        // Writers are serialized until publication. Reads pinned before it already
        // see the complete change history; readers woken by it can take the cache lock.
        frontier.publish(server, updates);
        Ok(version
            .or(previous)
            .expect("initial version or a prior response"))
    }

    fn rebase(&self, frontier: &mut Frontier, through: u64) {
        self.cache.reset(Some(through));
        self.event(if frontier.covered {
            "history_reset"
        } else {
            "baseline"
        });
        frontier.covered = true;
    }

    fn apply_legacy(&self, server: &KvRpcServer, updates: Progress) {
        let mut frontier = self.frontier.lock();
        let version = updates.get(VERSIONS).map(|w| w.checkpoint_hi_inclusive);
        if frontier.covered && version > frontier.height() {
            self.cache.reset(None);
            frontier.covered = false;
            self.event("legacy_reset");
        }
        frontier.publish(server, updates);
    }
}
