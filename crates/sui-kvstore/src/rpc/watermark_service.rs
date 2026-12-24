// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `sui.kvstore.v1alpha.WatermarkService`: streams how far this instance's pipelines have durable
//! data rows to peer instances and readers. Per pipeline, that is the higher of its stored
//! watermark row read at startup and this instance's durable progress since
//! ([`crate::DurableProgress`]).

mod object_versions;

pub use object_versions::MAX_CHANGE_BYTES;
pub use object_versions::MAX_CHANGE_CHECKPOINTS;
pub use object_versions::OBJECT_VERSION_SCHEMA_VERSION;
pub use object_versions::ObjectVersionUpdates;

use std::collections::HashMap;
use std::pin::Pin;

use futures::Stream;
use sui_futures::service::Service;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use tokio::sync::OnceCell;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tonic::Request;
use tonic::Response;
use tonic::Status;

use crate::BigTableClient;
use crate::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE;
use crate::WatermarkV1;
use crate::rpc::proto::v1alpha::PipelineWatermark;
use crate::rpc::proto::v1alpha::SubscribeObjectVersionsRequest;
use crate::rpc::proto::v1alpha::SubscribeObjectVersionsResponse;
use crate::rpc::proto::v1alpha::SubscribeWatermarksRequest;
use crate::rpc::proto::v1alpha::SubscribeWatermarksResponse;
use crate::rpc::proto::v1alpha::watermark_service_server;

/// Marks a number-only request made because a previous connection lacked combined
/// streaming. A combined writer must require a fresh chain/schema handshake instead.
pub const LEGACY_FALLBACK_HEADER: &str = "x-sui-object-version-fallback";

pub struct WatermarkService {
    /// The relay's copy of the durable watermarks, which open streams read.
    progress: watch::Receiver<HashMap<String, CommitterWatermark>>,
    shutdown: CancellationToken,
    object_versions: Option<VersionSource>,
}

struct VersionSource {
    updates: ObjectVersionUpdates,
    client: BigTableClient,
    genesis: OnceCell<[u8; 32]>,
}

impl WatermarkService {
    /// Serves, per pipeline, the higher of its row in `stored`, the stored watermark rows read at
    /// startup, and its entry in `progress`, this instance's durable watermarks. Including the
    /// stored rows lets a subscriber's first response give the height of every pipeline that has
    /// one, even a pipeline this instance has not advanced since it started (for example during a
    /// chain halt). Rows that readers treat as missing are left out. Open streams end when
    /// `shutdown` is cancelled or the returned relay stops.
    ///
    /// `watch` wakes every waiting receiver inside the call that updates the value, and the
    /// committers update `progress` on their commit path. So streams don't wait on `progress`
    /// themselves: the returned relay copies each update into a second channel that they read,
    /// and an update to `progress` wakes only the relay, however many streams are open. The relay
    /// runs until the sender behind `progress` is dropped, and is aborted on shutdown.
    pub fn new(
        stored: &HashMap<String, WatermarkV1>,
        progress: watch::Receiver<HashMap<String, CommitterWatermark>>,
        shutdown: CancellationToken,
    ) -> (Self, Service) {
        Self::start(stored, progress, shutdown, None)
    }

    /// Also serve object-version coverage from the updates staged by this writer's processor.
    pub fn new_with_object_versions(
        stored: &HashMap<String, WatermarkV1>,
        progress: watch::Receiver<HashMap<String, CommitterWatermark>>,
        shutdown: CancellationToken,
        updates: ObjectVersionUpdates,
        client: BigTableClient,
    ) -> (Self, Service) {
        let source = VersionSource {
            updates,
            client,
            genesis: OnceCell::new(),
        };
        Self::start(stored, progress, shutdown, Some(source))
    }

    fn start(
        stored: &HashMap<String, WatermarkV1>,
        mut progress: watch::Receiver<HashMap<String, CommitterWatermark>>,
        shutdown: CancellationToken,
        object_versions: Option<VersionSource>,
    ) -> (Self, Service) {
        let mut served: HashMap<String, CommitterWatermark> = stored
            .iter()
            .filter_map(|(pipeline, row)| Some((pipeline.clone(), row.readable()?)))
            .collect();
        copy_advanced(&progress.borrow_and_update(), &mut served);
        let updates = object_versions.as_ref().map(|source| &source.updates);
        advance_versions(updates, &served);

        let (relay_sender, relayed) = watch::channel(served);
        let relay = Service::new().spawn_aborting(relay_watermarks(
            progress,
            relay_sender,
            updates.cloned(),
        ));
        let service = Self {
            progress: relayed,
            shutdown,
            object_versions,
        };
        (service, relay)
    }
}

/// Copies every update of `progress` into `relayed` until the sender behind `progress` is
/// dropped.
async fn relay_watermarks(
    mut progress: watch::Receiver<HashMap<String, CommitterWatermark>>,
    relayed: watch::Sender<HashMap<String, CommitterWatermark>>,
    object_versions: Option<ObjectVersionUpdates>,
) -> anyhow::Result<()> {
    while progress.changed().await.is_ok() {
        relayed.send_if_modified(|copy| {
            // Drop the committers' watch borrow before touching replay state or waking streams.
            let changed = copy_advanced(&progress.borrow_and_update(), copy);
            if changed {
                advance_versions(object_versions.as_ref(), copy);
            }
            changed
        });
    }
    Ok(())
}

fn advance_versions(
    updates: Option<&ObjectVersionUpdates>,
    durable: &HashMap<String, CommitterWatermark>,
) {
    if let Some(updates) = updates
        && let Some(version) = durable.get(OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE)
    {
        updates.advance(version.checkpoint_hi_inclusive);
    }
}

/// Copies into `relayed` every entry of `progress` whose checkpoint is above `relayed`'s entry
/// for its pipeline. Returns whether `relayed` changed.
fn copy_advanced(
    progress: &HashMap<String, CommitterWatermark>,
    relayed: &mut HashMap<String, CommitterWatermark>,
) -> bool {
    let mut changed = false;
    for (pipeline, watermark) in progress {
        match relayed.get_mut(pipeline) {
            Some(known) if known.checkpoint_hi_inclusive >= watermark.checkpoint_hi_inclusive => {}
            Some(known) => {
                *known = *watermark;
                changed = true;
            }
            None => {
                relayed.insert(pipeline.clone(), *watermark);
                changed = true;
            }
        }
    }
    changed
}

#[tonic::async_trait]
impl watermark_service_server::WatermarkService for WatermarkService {
    type SubscribeObjectVersionsStream =
        Pin<Box<dyn Stream<Item = Result<SubscribeObjectVersionsResponse, Status>> + Send>>;

    async fn subscribe_object_versions(
        &self,
        request: Request<SubscribeObjectVersionsRequest>,
    ) -> Result<Response<Self::SubscribeObjectVersionsStream>, Status> {
        let source = self
            .object_versions
            .as_ref()
            .ok_or_else(|| Status::unimplemented("object-version streaming is disabled"))?;
        // The durable baseline belongs to the stored pipeline, even before ingestion starts.
        // A fresh store or a transient read failure can retry on the next subscription.
        let genesis = source
            .genesis
            .get_or_try_init(|| async {
                source
                    .client
                    .clone()
                    .pipeline_chain_id(OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE)
                    .await
            })
            .await
            .map_err(|error| {
                Status::unavailable(format!("cannot verify version pipeline: {error}"))
            })?;
        let request = request.into_inner();
        if request.chain_genesis_digest.as_deref() != Some(genesis.as_slice())
            || request.index_schema_version != Some(OBJECT_VERSION_SCHEMA_VERSION)
        {
            return Err(Status::failed_precondition(
                "chain or object-version schema mismatch",
            ));
        }

        let mut progress = self.progress.clone();
        let shutdown = self.shutdown.clone();
        let mut sent = HashMap::new();
        // Use this same receiver for the snapshot and all later notifications. The ring may
        // advance independently, but it can only supply the exact requested range or a reset.
        let mut watermarks = unsent_watermarks(&progress.borrow_and_update(), &mut sent);
        let mut through = *sent
            .get(OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE)
            .ok_or_else(|| Status::unavailable("no durable object-version watermark"))?;
        let mut cursor = request.resume_after;
        let updates = source.updates.clone();

        let stream = async_stream::stream! {
            while !shutdown.is_cancelled() {
                let coverage = Some(updates.coverage(cursor, through));
                yield Ok(SubscribeObjectVersionsResponse { watermarks, coverage });
                cursor = Some(through);

                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    changed = progress.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
                watermarks = unsent_watermarks(&progress.borrow_and_update(), &mut sent);
                through = sent[OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE];
            }
        };
        Ok(Response::new(Box::pin(stream)))
    }

    type SubscribeWatermarksStream =
        Pin<Box<dyn Stream<Item = Result<SubscribeWatermarksResponse, Status>> + Send>>;

    async fn subscribe_watermarks(
        &self,
        request: Request<SubscribeWatermarksRequest>,
    ) -> Result<Response<Self::SubscribeWatermarksStream>, Status> {
        if self.object_versions.is_some() && request.metadata().contains_key(LEGACY_FALLBACK_HEADER)
        {
            return Err(Status::failed_precondition(
                "retry SubscribeObjectVersions on this writer",
            ));
        }
        let mut progress = self.progress.clone();
        let shutdown = self.shutdown.clone();

        let stream = async_stream::stream! {
            // The highest checkpoint sent to this subscriber, per pipeline.
            let mut sent: HashMap<String, u64> = HashMap::new();
            let mut first_response = true;

            loop {
                let watermarks = unsent_watermarks(&progress.borrow_and_update(), &mut sent);
                if first_response || !watermarks.is_empty() {
                    first_response = false;
                    yield Ok(SubscribeWatermarksResponse { watermarks });
                }

                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    changed = progress.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                }
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }
}

/// Encodes a pipeline's committer watermark for the wire.
pub(crate) fn encode_watermark(
    pipeline: &str,
    watermark: &CommitterWatermark,
) -> PipelineWatermark {
    PipelineWatermark {
        pipeline: Some(pipeline.to_string()),
        epoch_hi_inclusive: Some(watermark.epoch_hi_inclusive),
        checkpoint_hi_inclusive: Some(watermark.checkpoint_hi_inclusive),
        tx_hi: Some(watermark.tx_hi),
        timestamp_ms_hi_inclusive: Some(watermark.timestamp_ms_hi_inclusive),
    }
}

/// Decodes a pipeline's committer watermark from the wire. Returns `None` if any field is
/// missing.
pub fn decode_watermark(watermark: PipelineWatermark) -> Option<(String, CommitterWatermark)> {
    Some((
        watermark.pipeline?,
        CommitterWatermark {
            epoch_hi_inclusive: watermark.epoch_hi_inclusive?,
            checkpoint_hi_inclusive: watermark.checkpoint_hi_inclusive?,
            tx_hi: watermark.tx_hi?,
            timestamp_ms_hi_inclusive: watermark.timestamp_ms_hi_inclusive?,
        },
    ))
}

/// The entries of `current` whose checkpoint is above what `sent` records for their pipeline,
/// encoded for the wire. Records them in `sent`.
fn unsent_watermarks(
    current: &HashMap<String, CommitterWatermark>,
    sent: &mut HashMap<String, u64>,
) -> Vec<PipelineWatermark> {
    let mut unsent = vec![];
    for (pipeline, watermark) in current {
        let checkpoint = watermark.checkpoint_hi_inclusive;
        if sent
            .get(pipeline)
            .is_none_or(|&sent_checkpoint| checkpoint > sent_checkpoint)
        {
            sent.insert(pipeline.clone(), checkpoint);
            unsent.push(encode_watermark(pipeline, watermark));
        }
    }
    unsent
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use futures::StreamExt;
    use prometheus::Registry;
    use sui_types::base_types::ObjectID;
    use tonic::Code;
    use watermark_service_server::WatermarkService as _;

    use super::*;
    use crate::DurableProgress;
    use crate::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE as VERSIONS;
    use crate::rpc::proto::v1alpha::NoVersionAdvance;
    use crate::rpc::proto::v1alpha::ObjectVersionChanges;
    use crate::rpc::proto::v1alpha::ObjectVersionReset;
    use crate::rpc::proto::v1alpha::subscribe_object_versions_response::Coverage;

    type CombinedStream = <WatermarkService as watermark_service_server::WatermarkService>::SubscribeObjectVersionsStream;

    fn request(resume_after: Option<u64>) -> Request<SubscribeObjectVersionsRequest> {
        Request::new(SubscribeObjectVersionsRequest {
            chain_genesis_digest: Some(Bytes::from_static(&[7; 32])),
            index_schema_version: Some(OBJECT_VERSION_SCHEMA_VERSION),
            resume_after,
        })
    }

    async fn version_client(mock: &crate::testing::MockBigtableServer) -> BigTableClient {
        let (addr, _server) = mock.start().await.unwrap();
        BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .unwrap()
    }

    async fn stored_versions() -> BigTableClient {
        let mock = crate::testing::MockBigtableServer::new();
        let mut client = version_client(&mock).await;
        assert!(client.accepts_chain_id(VERSIONS, [7; 32]).await.unwrap());
        client
    }

    async fn subscribe(service: &WatermarkService, resume_after: Option<u64>) -> CombinedStream {
        service
            .subscribe_object_versions(request(resume_after))
            .await
            .unwrap()
            .into_inner()
    }

    async fn next(stream: &mut CombinedStream) -> (HashMap<String, u64>, Coverage) {
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let heights = frame
            .watermarks
            .into_iter()
            .map(|row| {
                let (key, watermark) = decode_watermark(row).unwrap();
                (key, watermark.checkpoint_hi_inclusive)
            })
            .collect();
        (heights, frame.coverage.unwrap())
    }

    fn reset(through: u64) -> Coverage {
        Coverage::Reset(ObjectVersionReset {
            through_inclusive: Some(through),
        })
    }

    fn changes(from: u64, through: u64, ids: &[u8]) -> Coverage {
        Coverage::Changes(ObjectVersionChanges {
            from_exclusive: Some(from),
            through_inclusive: Some(through),
            packed_ids: Some(Bytes::copy_from_slice(ids)),
        })
    }

    fn stored_row(checkpoint: Option<u64>, reader_lo: u64) -> WatermarkV1 {
        WatermarkV1 {
            epoch_hi_inclusive: 0,
            checkpoint_hi_inclusive: checkpoint,
            tx_hi: 0,
            timestamp_ms_hi_inclusive: checkpoint.unwrap_or(0) * 1_000,
            reader_lo,
            pruner_hi: 0,
            pruner_timestamp_ms: 0,
            bucket_start_cp: None,
        }
    }

    fn watermark(checkpoint: u64) -> CommitterWatermark {
        CommitterWatermark {
            checkpoint_hi_inclusive: checkpoint,
            timestamp_ms_hi_inclusive: checkpoint * 1_000,
            ..Default::default()
        }
    }

    fn map<W>(entries: impl IntoIterator<Item = (&'static str, W)>) -> HashMap<String, W> {
        entries
            .into_iter()
            .map(|(pipeline, value)| (pipeline.to_string(), value))
            .collect()
    }

    /// The checkpoint `response` reports per pipeline.
    fn checkpoints(response: SubscribeWatermarksResponse) -> HashMap<String, u64> {
        response
            .watermarks
            .into_iter()
            .filter_map(decode_watermark)
            .map(|(pipeline, watermark)| (pipeline, watermark.checkpoint_hi_inclusive))
            .collect()
    }

    #[tokio::test]
    async fn first_response_starts_from_readable_stored_rows() {
        let stored = map([
            ("idle", stored_row(Some(10), 0)),
            ("advanced", stored_row(Some(10), 0)),
            ("behind_row", stored_row(Some(10), 0)),
            ("no_checkpoint", stored_row(None, 0)),
            ("below_reader_lo", stored_row(Some(10), 11)),
        ]);
        let (progress_sender, progress) = watch::channel(map([
            ("advanced", watermark(12)),
            ("behind_row", watermark(8)),
            ("unstored", watermark(3)),
        ]));
        let (service, _relay) = WatermarkService::new(&stored, progress, CancellationToken::new());
        let mut stream = service
            .subscribe_watermarks(Request::new(SubscribeWatermarksRequest {}))
            .await
            .unwrap()
            .into_inner();

        // A pipeline counts at the higher of its readable stored row and this instance's
        // progress; rows that readers treat as missing are left out.
        let first = checkpoints(stream.next().await.unwrap().unwrap());
        assert_eq!(
            first,
            map([
                ("idle", 10),
                ("advanced", 12),
                ("behind_row", 10),
                ("unstored", 3)
            ])
        );

        // Progress past a stored row is streamed; progress still below it is not.
        progress_sender.send_modify(|progress| {
            progress.insert("behind_row".to_string(), watermark(9));
            progress.insert("idle".to_string(), watermark(11));
        });
        let next = checkpoints(stream.next().await.unwrap().unwrap());
        assert_eq!(next, map([("idle", 11)]));
    }

    #[tokio::test]
    async fn combined_subscription_checks_capability_identity_and_cursor() {
        let progress = DurableProgress::new();
        let shutdown = CancellationToken::new();
        let (legacy, _relay) =
            WatermarkService::new(&map([]), progress.subscribe(), shutdown.clone());
        let rejection = legacy
            .subscribe_object_versions(request(None))
            .await
            .err()
            .unwrap();
        assert_eq!(rejection.code(), Code::Unimplemented);

        let (service, _relay) = WatermarkService::new_with_object_versions(
            &map([(VERSIONS, stored_row(Some(9), 10))]),
            progress.subscribe(),
            shutdown,
            ObjectVersionUpdates::new(&Registry::new()).unwrap(),
            stored_versions().await,
        );
        let rejection = service
            .subscribe_object_versions(request(None))
            .await
            .err()
            .unwrap();
        assert_eq!(rejection.code(), Code::Unavailable);

        let mut wrong_chain = request(None);
        wrong_chain.get_mut().chain_genesis_digest = Some(Bytes::from_static(&[8; 32]));
        let mut wrong_schema = request(None);
        wrong_schema.get_mut().index_schema_version = Some(OBJECT_VERSION_SCHEMA_VERSION + 1);
        let mut missing_chain = request(None);
        missing_chain.get_mut().chain_genesis_digest = None;
        let mut missing_schema = request(None);
        missing_schema.get_mut().index_schema_version = None;
        for invalid in [wrong_chain, wrong_schema, missing_chain, missing_schema] {
            let rejection = service
                .subscribe_object_versions(invalid)
                .await
                .err()
                .unwrap();
            assert_eq!(rejection.code(), Code::FailedPrecondition);
        }

        progress.record(VERSIONS, watermark(12));
        service.progress.clone().changed().await.unwrap();
        let mut behind = subscribe(&service, Some(13)).await;
        assert_eq!(next(&mut behind).await, (map([(VERSIONS, 12)]), reset(12)));
        let mut equal = subscribe(&service, Some(12)).await;
        assert_eq!(
            next(&mut equal).await,
            (
                map([(VERSIONS, 12)]),
                Coverage::NoVersionAdvance(NoVersionAdvance {})
            )
        );
    }

    #[tokio::test]
    async fn missing_identity_is_retried_and_only_the_stored_chain_can_subscribe() {
        let mock = crate::testing::MockBigtableServer::new();
        let mut client = version_client(&mock).await;
        let progress = DurableProgress::new();
        let (service, _relay) = WatermarkService::new_with_object_versions(
            &map([(VERSIONS, stored_row(Some(9), 0))]),
            progress.subscribe(),
            CancellationToken::new(),
            ObjectVersionUpdates::new(&Registry::new()).unwrap(),
            client.clone(),
        );
        let status = service
            .subscribe_object_versions(request(None))
            .await
            .err()
            .unwrap();
        assert_eq!(status.code(), Code::Unavailable);
        assert!(client.accepts_chain_id(VERSIONS, [8; 32]).await.unwrap());
        let status = service
            .subscribe_object_versions(request(None))
            .await
            .err()
            .unwrap();
        assert_eq!(status.code(), Code::FailedPrecondition);
        let mut correct = request(None);
        correct.get_mut().chain_genesis_digest = Some(Bytes::from_static(&[8; 32]));
        let mut stream = service
            .subscribe_object_versions(correct)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(next(&mut stream).await, (map([(VERSIONS, 9)]), reset(9)));
    }

    #[tokio::test]
    async fn combined_stream_uses_durable_cut_and_keeps_coalesced_changes() {
        let progress = DurableProgress::new();
        let shutdown = CancellationToken::new();
        let updates = ObjectVersionUpdates::new(&Registry::new()).unwrap();
        let stored = map([
            (VERSIONS, stored_row(Some(10), 0)),
            ("other", stored_row(Some(3), 0)),
        ]);
        let (service, relay) = WatermarkService::new_with_object_versions(
            &stored,
            progress.subscribe(),
            shutdown.clone(),
            updates.clone(),
            stored_versions().await,
        );

        let mut live = subscribe(&service, None).await;
        let mut slow = subscribe(&service, Some(9)).await;
        let mut legacy = service
            .subscribe_watermarks(Request::new(SubscribeWatermarksRequest {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            checkpoints(legacy.next().await.unwrap().unwrap()),
            map([(VERSIONS, 10), ("other", 3)])
        );
        updates.stage(13, [ObjectID::new([2; 32])].iter());
        updates.stage(11, [ObjectID::new([1; 32])].iter());
        updates.stage(12, std::iter::empty());
        progress.record(VERSIONS, watermark(9));
        progress.record("other", watermark(4));

        // The snapshot was sampled before the unrelated advance. Processed rows are not durable.
        assert_eq!(
            next(&mut live).await,
            (map([(VERSIONS, 10), ("other", 3)]), reset(10))
        );
        assert_eq!(
            next(&mut live).await,
            (
                map([("other", 4)]),
                Coverage::NoVersionAdvance(NoVersionAdvance {})
            )
        );
        assert_eq!(
            checkpoints(legacy.next().await.unwrap().unwrap()),
            map([("other", 4)])
        );

        progress.record(VERSIONS, watermark(11));
        assert_eq!(
            next(&mut live).await,
            (map([(VERSIONS, 11)]), changes(10, 11, &[1; 32]))
        );
        let mut resumed = subscribe(&service, Some(10)).await;
        progress.record(VERSIONS, watermark(12));
        assert_eq!(
            next(&mut live).await,
            (map([(VERSIONS, 12)]), changes(11, 12, &[]))
        );
        progress.record(VERSIONS, watermark(13));
        assert_eq!(
            next(&mut live).await,
            (map([(VERSIONS, 13)]), changes(12, 13, &[2; 32]))
        );

        // Even an unpolled first frame must be cut at its own snapshot, not the relay's latest.
        assert_eq!(
            next(&mut resumed).await,
            (
                map([(VERSIONS, 11), ("other", 4)]),
                changes(10, 11, &[1; 32])
            )
        );
        assert_eq!(
            next(&mut resumed).await,
            (map([(VERSIONS, 13)]), changes(11, 13, &[2; 32]))
        );
        assert_eq!(
            next(&mut slow).await,
            (map([(VERSIONS, 10), ("other", 3)]), reset(10))
        );
        assert_eq!(
            next(&mut slow).await,
            (
                map([(VERSIONS, 13), ("other", 4)]),
                changes(10, 13, &[[1; 32], [2; 32]].concat())
            )
        );
        assert_eq!(
            checkpoints(legacy.next().await.unwrap().unwrap()),
            map([(VERSIONS, 13)])
        );

        // Input 14 was lost. A reset cuts off reuse, but the complete suffix can still be replayed.
        updates.stage(15, [ObjectID::new([3; 32])].iter());
        progress.record(VERSIONS, watermark(15));
        assert_eq!(next(&mut live).await, (map([(VERSIONS, 15)]), reset(15)));
        let mut suffix = subscribe(&service, Some(14)).await;
        assert_eq!(
            next(&mut suffix).await,
            (
                map([(VERSIONS, 15), ("other", 4)]),
                changes(14, 15, &[3; 32])
            )
        );

        shutdown.cancel();
        assert!(live.next().await.is_none());
        assert!(slow.next().await.is_none());
        relay.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn slow_subscriber_resets_after_eviction_and_can_continue() {
        let progress = DurableProgress::new();
        let updates = ObjectVersionUpdates::new(&Registry::new()).unwrap();
        let (service, relay) = WatermarkService::new_with_object_versions(
            &map([(VERSIONS, stored_row(Some(0), 0))]),
            progress.subscribe(),
            CancellationToken::new(),
            updates.clone(),
            stored_versions().await,
        );
        let mut slow = subscribe(&service, None).await;
        assert_eq!(next(&mut slow).await, (map([(VERSIONS, 0)]), reset(0)));
        for checkpoint in 1..=400 {
            updates.stage(checkpoint, std::iter::empty());
        }
        progress.record(VERSIONS, watermark(400));
        assert_eq!(next(&mut slow).await, (map([(VERSIONS, 400)]), reset(400)));
        updates.stage(401, [ObjectID::new([4; 32])].iter());
        progress.record(VERSIONS, watermark(401));
        assert_eq!(
            next(&mut slow).await,
            (map([(VERSIONS, 401)]), changes(400, 401, &[4; 32]))
        );
        relay.shutdown().await.unwrap();
        assert!(slow.next().await.is_none());
    }
}
