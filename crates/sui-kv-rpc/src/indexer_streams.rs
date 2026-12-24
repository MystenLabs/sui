// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Sets the watermarks a replica serves from the `WatermarkService` streams of kvstore indexers,
//! without reading Bigtable's watermark rows.
//!
//! With the simulation version cache enabled, [`combined`] follows every writer and applies
//! coverage to a shared frontier before publishing the corresponding watermarks.
//!
//! Every kvstore indexer writes the same Bigtable instance, and a durable watermark that any of
//! them reports for a pipeline means that pipeline's rows up to it are in the cluster that indexer
//! writes to. So each pipeline counts with the highest watermark any indexer has reported
//! ([`sui_kvstore::streamed_watermarks`] merges them), the same watermark the replica would read
//! from Bigtable's watermark rows, and each request is served up to the lowest of those across the
//! pipelines its method reads (see [`crate::served_watermarks`]). Merged watermarks only move
//! forward, so neither does any served height.
//!
//! Bigtable replicates rows between clusters only later, so this bound holds only if the replica
//! reads from the cluster the indexers write to. Polling Bigtable's watermark rows needs no such
//! condition, because it reads them through the replica's own app profile.
//!
//! Bigtable's watermark rows also carry a `reader_lo`, and a pipeline whose watermark is below it
//! counts as missing. Streamed watermarks carry none, so this source cannot detect that case. The
//! kvstore does not prune, so the case does not arise; `GetServiceInfo` reports 0 as the lowest
//! available checkpoint for the same reason.
//!
//! An indexer's first response holds every pipeline it runs at the higher of its stored watermark
//! row, read when the indexer started, and its durable progress since. So a replica normally learns
//! its served checkpoint from the first response of one indexer, even during a chain halt. Until
//! every served pipeline has a watermark, requests that depend on the served checkpoint are
//! answered `Unavailable`, and [`crate::Health`] reports the replica not ready.

use std::time::Duration;

use anyhow::Context as _;
use sui_futures::service::Service;
use sui_kvstore::streamed_watermarks;
use sui_kvstore::streamed_watermarks::StreamedWatermarks;
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::info;
use tracing::warn;

use crate::KvRpcServer;

mod combined;

pub(crate) use combined::VersionStreams;

pub(crate) fn validate_version_streams(
    urls: &[String],
    capacity_bytes: usize,
    cache: &crate::ReadCacheConfig,
    features: crate::AlphaFeatures,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !urls.is_empty(),
        "simulation version cache requires indexer-urls"
    );
    anyhow::ensure!(
        features.objects_v2,
        "simulation version cache requires enable-objects-v2"
    );
    anyhow::ensure!(
        cache.capacity_bytes > 0 && cache.consistent_reads,
        "simulation version cache requires nonzero bigtable-read-cache.capacity-bytes and consistent-reads"
    );
    anyhow::ensure!(
        capacity_bytes >= crate::version_cache::MIN_CAPACITY_BYTES,
        "simulate-transaction-version-cache-bytes must be at least {} when enabled",
        crate::version_cache::MIN_CAPACITY_BYTES,
    );
    Ok(())
}

/// Minimum time between log lines naming the served pipelines that no indexer has streamed a
/// watermark for.
const MISSING_PIPELINES_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Where a replica learns how far the data in Bigtable goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WatermarkSource {
    /// Poll the pipelines' watermark rows in Bigtable.
    #[default]
    Bigtable,

    /// Follow the `WatermarkService` streams of the kvstore indexers at these gRPC URLs. Bigtable's
    /// watermark rows are never read, even while every stream is down. The replica must read from
    /// the Bigtable cluster the indexers write to.
    IndexerStreams(Vec<String>),

    /// Follow every writer's combined durable watermarks and object-version changes concurrently.
    ObjectVersionStreams {
        urls: Vec<String>,
        capacity_bytes: usize,
    },
}

/// Follow the indexers at `indexer_urls` and publish the watermarks their streams support to
/// `server`'s cache. Following stops when the returned service shuts down.
pub(crate) fn follow(server: &KvRpcServer, indexer_urls: &[String]) -> anyhow::Result<Service> {
    anyhow::ensure!(
        !indexer_urls.is_empty(),
        "following indexer watermark streams needs at least one indexer URL"
    );
    let (streamed, follower) = streamed_watermarks::follow(indexer_urls)
        .context("Failed to follow the indexers in indexer-urls")?;
    info!(
        ?indexer_urls,
        "Following kvstore indexer watermark streams; Bigtable watermark rows are not read"
    );

    let publisher =
        Service::new().spawn_aborting(publish_streamed_watermarks(server.clone(), streamed));
    Ok(follower.merge(publisher))
}

/// Publish the watermarks that `streamed` holds for the pipelines `server` serves to `server`'s
/// cache whenever one of them changes, until the sender behind `streamed` is dropped. The cache is
/// never cleared, so while every stream is down the replica keeps serving the last watermarks they
/// supported.
async fn publish_streamed_watermarks(
    server: KvRpcServer,
    mut streamed: watch::Receiver<StreamedWatermarks>,
) -> anyhow::Result<()> {
    let served = &server.served_pipelines;
    let mut published = false;
    let mut missing_logged_at: Option<Instant> = None;

    loop {
        let (watermarks, settled) = {
            let state = streamed.borrow_and_update();
            let watermarks = served.watermarks(|name| state.watermarks.get(name).copied());
            (watermarks, state.unsettled_instances == 0)
        };

        match watermarks {
            // `publish_watermarks` skips updates that move no served pipeline, so they do not wake
            // the monotonic reads waiting on the cache.
            Ok(watermarks) => {
                if !published {
                    info!(
                        "Every served pipeline has a streamed watermark; the served checkpoint is \
                         available",
                    );
                    published = true;
                }
                server.publish_watermarks(watermarks);
            }
            // Until every indexer has answered or failed once, a missing pipeline can still arrive
            // in an indexer's first response.
            Err(missing)
                if settled
                    && missing_logged_at.is_none_or(|logged| {
                        logged.elapsed() >= MISSING_PIPELINES_LOG_INTERVAL
                    }) =>
            {
                warn!(
                    ?missing,
                    "No indexer has streamed a watermark for these served pipelines; requests \
                     that depend on the served checkpoint are answered Unavailable until one does",
                );
                missing_logged_at = Some(Instant::now());
            }
            Err(_) => {}
        }

        if streamed.changed().await.is_err() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::time::Duration;

    use sui_indexer_alt_framework_store_traits::CommitterWatermark;
    use sui_kvstore::BigTableClient;
    use sui_kvstore::BitmapSchema;
    use sui_kvstore::EPOCH_END_PIPELINE;
    use sui_kvstore::EVENT_BITMAP_INDEX_V2_PIPELINE;
    use sui_kvstore::OBJECTS_PIPELINE;
    use sui_kvstore::PROTOCOL_CONFIGS_V2_PIPELINE;
    use sui_kvstore::rpc::RpcService;
    use sui_kvstore::rpc::proto::v1alpha::watermark_service_server::WatermarkServiceServer;
    use sui_kvstore::rpc::watermark_service::WatermarkService;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_rpc::proto::sui::rpc::v2::GetServiceInfoResponse;
    use sui_rpc_api::proto::timestamp_ms_to_proto;
    use sui_types::digests::ChainIdentifier;
    use tokio::time::sleep;
    use tokio::time::timeout;

    use super::*;
    use crate::AlphaFeatures;
    use crate::KvRpcConfig;
    use crate::ServerConfig;
    use crate::StagesConfig;
    use crate::served_height::ServedHeight;
    use crate::served_watermarks::Pipeline;
    use crate::served_watermarks::ServedPipelines;
    use crate::served_watermarks::ServedWatermarks;
    use crate::tests::get_service_info;
    use crate::tests::local_address;
    use crate::tests::seed_watermarks;
    use crate::tests::v2_ledger_history;
    use crate::tests::watermark_reads;

    /// Covers subscribing to an indexer that restarted, which waits out the follower's 2 s
    /// resubscribe interval.
    const WAIT: Duration = Duration::from_secs(10);

    /// Long enough for a 10 ms Bigtable polling loop, if one ran, to read the watermark rows many
    /// times, and for a streamed update to reach the replica.
    const QUIET_PERIOD: Duration = Duration::from_millis(300);

    fn watermark(checkpoint: u64) -> CommitterWatermark {
        CommitterWatermark {
            epoch_hi_inclusive: checkpoint / 10,
            checkpoint_hi_inclusive: checkpoint,
            tx_hi: 0,
            timestamp_ms_hi_inclusive: checkpoint * 1_000,
        }
    }

    /// A watermark for every pipeline a replica reads, with or without the alpha features, at
    /// the checkpoint `checkpoint` picks for it.
    fn served_watermarks(checkpoint: impl Fn(&str) -> u64) -> HashMap<String, CommitterWatermark> {
        [AlphaFeatures::default(), AlphaFeatures::all()]
            .into_iter()
            .flat_map(|alpha_features| {
                ServedPipelines::new(BitmapSchema::V2, alpha_features)
                    .names()
                    .collect::<Vec<_>>()
            })
            .map(|pipeline| (pipeline.to_string(), watermark(checkpoint(pipeline))))
            .collect()
    }

    /// A kvstore indexer's `WatermarkService`, streaming the durable progress in `progress`.
    struct Indexer {
        url: String,
        progress: watch::Sender<HashMap<String, CommitterWatermark>>,
        server: Service,
    }

    impl Indexer {
        async fn start(address: SocketAddr, progress: HashMap<String, CommitterWatermark>) -> Self {
            let progress = watch::Sender::new(progress);
            let rpc = RpcService::new(address);
            let (watermarks, relay) =
                WatermarkService::new(&HashMap::new(), progress.subscribe(), rpc.shutdown_token());
            let server = rpc
                .add_service(WatermarkServiceServer::new(watermarks))
                .run(std::future::ready(()))
                .await
                .unwrap()
                .attach(relay);
            Self {
                url: format!("http://{address}"),
                progress,
                server,
            }
        }

        fn record(&self, progress: HashMap<String, CommitterWatermark>) {
            self.progress
                .send_modify(|current| current.extend(progress));
        }
    }

    /// A replica reading the mock Bigtable at `bigtable` that follows the indexers at
    /// `indexer_urls` and serves `alpha_features`, with its gRPC service started.
    async fn start_replica(
        bigtable: SocketAddr,
        indexer_urls: Vec<String>,
        alpha_features: AlphaFeatures,
    ) -> (KvRpcServer, Service) {
        let server = KvRpcServer::new_local_with_config(
            bigtable.to_string(),
            "test".to_string(),
            ChainIdentifier::default(),
            None,
            crate::ReadCacheConfig::default(),
            v2_ledger_history(),
            KvRpcConfig::default().request_bigtable_concurrency(),
            KvRpcConfig::default().monotonic_read_wait_timeout(),
            StagesConfig::default(),
            WatermarkSource::IndexerStreams(indexer_urls),
            alpha_features,
        )
        .await
        .expect("create kv-rpc server");
        let service = server
            .clone()
            .start_service(local_address(), ServerConfig::default())
            .await
            .expect("start kv-rpc server");
        (server, service)
    }

    /// The `GetServiceInfo` answer once the lowest served watermark is `checkpoint`.
    async fn wait_for_served_checkpoint(
        server: &KvRpcServer,
        checkpoint: u64,
    ) -> GetServiceInfoResponse {
        wait_for_height(server, Pipeline::ALL, checkpoint).await;
        get_service_info(server).await.expect("GetServiceInfo")
    }

    /// The served watermarks once the height of a method reading `pipelines` is `checkpoint`.
    async fn wait_for_height(
        server: &KvRpcServer,
        pipelines: &[Pipeline],
        checkpoint: u64,
    ) -> ServedWatermarks {
        let mut cache = server.cache.subscribe();
        let served = timeout(
            WAIT,
            cache.wait_for(|served| {
                served
                    .as_ref()
                    .is_some_and(|served| served.watermark(pipelines).checkpoint == checkpoint)
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("height of {pipelines:?} never reached {checkpoint}"))
        .expect("service info sender dropped");
        served.clone().unwrap()
    }

    fn cached_checkpoint(server: &KvRpcServer) -> Option<u64> {
        server
            .cache
            .borrow()
            .as_ref()
            .map(|served| served.lowest().checkpoint)
    }

    #[tokio::test]
    async fn serves_the_lowest_of_each_pipelines_highest_watermark_across_indexers() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock Bigtable");

        // Each indexer leads on different pipelines. Per pipeline, the higher watermark counts:
        // objects at 30 and every other pipeline at 28, so the replica serves 28. The lower of the
        // two indexers' own lowest watermarks would be 10, and the higher 12.
        let a = Indexer::start(
            local_address(),
            served_watermarks(|pipeline| if pipeline == OBJECTS_PIPELINE { 30 } else { 10 }),
        )
        .await;
        let b = Indexer::start(
            local_address(),
            served_watermarks(|pipeline| if pipeline == OBJECTS_PIPELINE { 12 } else { 28 }),
        )
        .await;
        let (server, _replica) = start_replica(
            bigtable,
            vec![a.url.clone(), b.url.clone()],
            AlphaFeatures::default(),
        )
        .await;

        let info = wait_for_served_checkpoint(&server, 28).await;
        assert_eq!(info.epoch, Some(2));
        assert_eq!(info.timestamp, Some(timestamp_ms_to_proto(28_000)));
        assert_eq!(info.lowest_available_checkpoint, Some(0));
        assert_eq!(server.metrics.served_checkpoint.get(), 28);
        assert_eq!(server.metrics.served_checkpoint_timestamp_ms.get(), 28_000);
        // Each pipeline keeps its own merged watermark.
        let served = wait_for_height(&server, &[Pipeline::Objects], 30).await;
        assert_eq!(served.lowest().checkpoint, 28);

        // Indexer `a` passes `b` on every pipeline but objects, so objects bounds the served
        // checkpoint, at `a`'s 30 rather than `b`'s 12.
        a.record(served_watermarks(|pipeline| {
            if pipeline == OBJECTS_PIPELINE { 30 } else { 35 }
        }));
        let info = wait_for_served_checkpoint(&server, 30).await;
        assert_eq!(info.epoch, Some(3));
        assert_eq!(info.timestamp, Some(timestamp_ms_to_proto(30_000)));
        assert_eq!(server.metrics.served_checkpoint.get(), 30);
        assert_eq!(server.metrics.served_checkpoint_timestamp_ms.get(), 30_000);

        // A pipeline above the lowest moving alone is published too, for the methods that read
        // it, and leaves the lowest where it is.
        a.record(HashMap::from([(
            EVENT_BITMAP_INDEX_V2_PIPELINE.to_string(),
            watermark(50),
        )]));
        let served = wait_for_height(&server, &[Pipeline::EventBitmap], 50).await;
        assert_eq!(served.lowest().checkpoint, 30);

        assert_eq!(watermark_reads(&mock).await, 0);
    }

    /// A streamed protocol configs v2 watermark bounds the served checkpoint only on a replica
    /// that serves protocol configs from its table.
    #[tokio::test]
    async fn protocol_configs_v2_watermark_bounds_the_served_checkpoint_only_when_enabled() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock Bigtable");
        let indexer = Indexer::start(
            local_address(),
            served_watermarks(|pipeline| {
                if pipeline == PROTOCOL_CONFIGS_V2_PIPELINE {
                    20
                } else {
                    25
                }
            }),
        )
        .await;

        for (alpha_features, served_checkpoint) in
            [(AlphaFeatures::default(), 25), (AlphaFeatures::all(), 20)]
        {
            let (server, _replica) =
                start_replica(bigtable, vec![indexer.url.clone()], alpha_features).await;
            wait_for_served_checkpoint(&server, served_checkpoint).await;
        }
    }

    #[tokio::test]
    async fn never_falls_back_to_bigtable_watermark_rows() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock Bigtable");
        // Bigtable's watermark rows alone would let the replica serve checkpoint 50.
        let mut client = BigTableClient::new_local(bigtable.to_string(), "test".to_string())
            .await
            .expect("connect to mock Bigtable");
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        seed_watermarks(&mut client, &served, |_| 50).await;
        mock.clear_read_rows_calls().await;

        // The only indexer has not advanced the epoch end pipeline since it started.
        let address = local_address();
        let mut progress = served_watermarks(|_| 20);
        progress.remove(EPOCH_END_PIPELINE);
        let indexer = Indexer::start(address, progress).await;
        let (server, _replica) = start_replica(
            bigtable,
            vec![indexer.url.clone()],
            AlphaFeatures::default(),
        )
        .await;

        sleep(QUIET_PERIOD).await;
        assert_eq!(cached_checkpoint(&server), None);
        let error =
            tonic::Status::from(ServedHeight::of(&server.admitted_request(())).unwrap_err());
        assert_eq!(error.code(), tonic::Code::Unavailable);
        let error = get_service_info(&server).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert_eq!(server.metrics.served_checkpoint.get(), 0);
        assert!(!server.health().is_ready());

        indexer.record(served_watermarks(|_| 20));
        wait_for_served_checkpoint(&server, 20).await;
        assert!(server.health().is_ready());

        // With every stream down, the replica keeps serving the last streamed checkpoint.
        indexer.server.shutdown().await.unwrap();
        sleep(QUIET_PERIOD).await;
        let info = get_service_info(&server).await.unwrap();
        assert_eq!(info.checkpoint_height, Some(20));
        assert_eq!(server.metrics.served_checkpoint.get(), 20);
        assert_eq!(watermark_reads(&mock).await, 0);
        assert!(server.health().is_ready());

        // Once the indexer is back, its stream advances the served checkpoint again.
        let _indexer = Indexer::start(address, served_watermarks(|_| 30)).await;
        wait_for_served_checkpoint(&server, 30).await;
        assert_eq!(watermark_reads(&mock).await, 0);
    }

    #[tokio::test]
    async fn shutting_down_the_replica_stops_following_indexers() {
        let mock = MockBigtableServer::new();
        let (bigtable, _mock_server) = mock.start().await.expect("start mock Bigtable");
        let indexer = Indexer::start(local_address(), served_watermarks(|_| 20)).await;
        let (server, replica) = start_replica(
            bigtable,
            vec![indexer.url.clone()],
            AlphaFeatures::default(),
        )
        .await;
        wait_for_served_checkpoint(&server, 20).await;

        timeout(WAIT, replica.shutdown())
            .await
            .expect("kv-rpc shutdown did not finish")
            .unwrap();

        indexer.record(served_watermarks(|_| 30));
        sleep(QUIET_PERIOD).await;
        assert_eq!(cached_checkpoint(&server), Some(20));
    }
}
