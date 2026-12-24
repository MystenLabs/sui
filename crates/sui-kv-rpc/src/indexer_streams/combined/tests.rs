// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use sui_kvstore::ObjectStatus;
use sui_kvstore::rpc::RpcService;
use sui_kvstore::rpc::proto::v1alpha::NoVersionAdvance;
use sui_kvstore::rpc::proto::v1alpha::ObjectVersionChanges;
use sui_kvstore::rpc::proto::v1alpha::ObjectVersionReset;
use sui_kvstore::rpc::proto::v1alpha::PipelineWatermark;
use sui_kvstore::rpc::proto::v1alpha::watermark_service_server::WatermarkServiceServer;
use sui_kvstore::rpc::watermark_service::ObjectVersionUpdates;
use sui_kvstore::rpc::watermark_service::WatermarkService;
use sui_kvstore::tables::object_versions_by_checkpoint as versions;
use sui_kvstore::testing::MockBigtableServer;
use sui_types::base_types::SequenceNumber;
use sui_types::digests::ChainIdentifier;
use tokio::sync::watch;
use tokio::time::timeout;

use super::*;
use crate::AlphaFeatures;
use crate::ReadCacheConfig;
use crate::StagesConfig;
use crate::WatermarkSource;
use crate::served_watermarks::Pipeline;
use crate::tests::local_address;
use crate::tests::v2_ledger_history;

const WAIT: Duration = Duration::from_secs(12);

async fn replica(addr: SocketAddr) -> KvRpcServer {
    let server = KvRpcServer::new_local_with_config(
        addr.to_string(),
        "test".into(),
        ChainIdentifier::default(),
        None,
        ReadCacheConfig {
            capacity_bytes: 1 << 20,
            consistent_reads: true,
        },
        v2_ledger_history(),
        10,
        Duration::from_secs(1),
        StagesConfig::default(),
        WatermarkSource::ObjectVersionStreams {
            urls: vec!["http://writer:7001".into()],
            capacity_bytes: 1 << 20,
        },
        AlphaFeatures::all(),
    )
    .await
    .unwrap();
    server
        .version_streams
        .get_or_init(|| VersionStreams::new(1 << 20, &Registry::new()).unwrap());
    server
}

fn watermark(checkpoint: u64) -> CommitterWatermark {
    CommitterWatermark {
        checkpoint_hi_inclusive: checkpoint,
        ..Default::default()
    }
}

fn frame(server: &KvRpcServer, height: u64, coverage: Coverage) -> SubscribeObjectVersionsResponse {
    SubscribeObjectVersionsResponse {
        watermarks: server
            .served_pipelines
            .names()
            .map(|name| PipelineWatermark {
                pipeline: Some(name.into()),
                checkpoint_hi_inclusive: Some(height),
                epoch_hi_inclusive: Some(0),
                timestamp_ms_hi_inclusive: Some(0),
                tx_hi: Some(0),
            })
            .collect(),
        coverage: Some(coverage),
    }
}

fn reset(height: u64) -> Coverage {
    Coverage::Reset(ObjectVersionReset {
        through_inclusive: Some(height),
    })
}

fn changes(from: u64, through: u64, ids: impl Into<Bytes>) -> Coverage {
    Coverage::Changes(ObjectVersionChanges {
        from_exclusive: Some(from),
        through_inclusive: Some(through),
        packed_ids: Some(ids.into()),
    })
}

fn height(server: &KvRpcServer) -> Option<u64> {
    server.cache.borrow().as_ref().map(|s| {
        s.watermark(&[Pipeline::ObjectVersionsByCheckpoint])
            .checkpoint
    })
}

async fn wait_for(server: &KvRpcServer, checkpoint: u64) {
    timeout(
        WAIT,
        server.cache.subscribe().wait_for(|s| {
            s.as_ref()
                .is_some_and(|s| s.lowest().checkpoint == checkpoint)
        }),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn rejects_incomplete_or_discontinuous_frames_before_publishing_any_pipeline() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let streams = server.version_streams.get().unwrap();
    assert!(
        streams
            .apply(
                &server,
                Position::Initial(None),
                frame(&server, 10, changes(9, 10, Bytes::new()))
            )
            .is_err()
    );
    assert_eq!(height(&server), None);
    streams
        .apply(
            &server,
            Position::Initial(None),
            frame(&server, 10, reset(10)),
        )
        .unwrap();
    let mut missing = frame(&server, 13, reset(13));
    missing.coverage = None;
    let mut truncated = frame(&server, 13, reset(13));
    truncated.watermarks[0].tx_hi = None;
    let mut duplicate = frame(&server, 13, reset(13));
    duplicate.watermarks.push(duplicate.watermarks[0].clone());
    let mut missing_height = frame(&server, 13, changes(10, 13, Bytes::new()));
    missing_height
        .watermarks
        .retain(|w| w.pipeline.as_deref() != Some(VERSIONS));
    for bad in [
        missing,
        truncated,
        duplicate,
        missing_height,
        frame(&server, 13, reset(12)),
        frame(&server, 13, Coverage::NoVersionAdvance(NoVersionAdvance {})),
        frame(&server, 13, changes(10, 12, Bytes::new())),
        frame(&server, 10, changes(10, 10, Bytes::new())),
        frame(&server, 13, changes(11, 13, Bytes::new())),
        frame(&server, 13, changes(10, 13, vec![0; 31])),
        frame(&server, 13, changes(10, 13, vec![0; MAX_CHANGE_BYTES + 32])),
        frame(&server, u64::MAX, changes(10, u64::MAX, Bytes::new())),
        frame(
            &server,
            13,
            Coverage::Changes(ObjectVersionChanges {
                from_exclusive: Some(10),
                through_inclusive: Some(13),
                packed_ids: None,
            }),
        ),
    ] {
        assert!(
            streams
                .apply(&server, Position::Initial(Some(10)), bad)
                .is_err()
        );
        assert_eq!(streams.frontier.lock().cursor(), Some(10));
        assert!(
            server
                .cache
                .borrow()
                .as_ref()
                .unwrap()
                .watermarks()
                .iter()
                .all(|w| w.watermark == watermark(10))
        );
    }
    let replay = frame(&server, 13, changes(10, 13, Bytes::new()));
    streams
        .apply(&server, Position::Initial(Some(10)), replay)
        .unwrap();
    // Another endpoint resumed at 10. Complete coverage through 13 does not
    // authorize its claim that advancing from 10 to 12 is a no-op.
    let mut contradictory = frame(&server, 15, Coverage::NoVersionAdvance(NoVersionAdvance {}));
    contradictory
        .watermarks
        .iter_mut()
        .find(|w| w.pipeline.as_deref() == Some(VERSIONS))
        .unwrap()
        .checkpoint_hi_inclusive = Some(12);
    for position in [Position::Initial(Some(10)), Position::Update(10)] {
        assert!(
            streams
                .apply(&server, position, contradictory.clone())
                .is_err()
        );
    }
    assert_eq!(
        server
            .cache
            .borrow()
            .as_ref()
            .unwrap()
            .watermark(&[Pipeline::Objects])
            .checkpoint,
        13
    );
    let mut unrelated = frame(&server, 15, Coverage::NoVersionAdvance(NoVersionAdvance {}));
    unrelated
        .watermarks
        .retain(|w| w.pipeline.as_deref() != Some(VERSIONS));
    assert_eq!(
        streams
            .apply(&server, Position::Update(10), unrelated)
            .unwrap(),
        10
    );
    assert_eq!(height(&server), Some(13));
    assert_eq!(
        server
            .cache
            .borrow()
            .as_ref()
            .unwrap()
            .watermark(&[Pipeline::Objects])
            .checkpoint,
        15
    );
}

#[tokio::test]
async fn differing_batches_only_close_the_uncovered_suffix_and_merge_other_progress() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let streams = server.version_streams.get().unwrap();
    let cache = &streams.cache;
    let id = ObjectID::from_single_byte(1);
    let ids = Bytes::copy_from_slice(id.as_ref());
    let live = Some((SequenceNumber::from_u64(2), ObjectStatus::Live));
    streams
        .apply(
            &server,
            Position::Initial(None),
            frame(&server, 10, reset(10)),
        )
        .unwrap();
    streams
        .apply(
            &server,
            Position::Update(10),
            frame(&server, 12, changes(10, 12, ids.clone())),
        )
        .unwrap();
    cache.get_or_load(id, 12, async { Ok(live) }).await.unwrap();

    // A second writer batches the same change differently. Its other pipeline is ahead.
    let mut duplicate = frame(&server, 12, changes(11, 12, ids.clone()));
    duplicate
        .watermarks
        .iter_mut()
        .find(|w| w.pipeline.as_deref() == Some(sui_kvstore::OBJECTS_V2_PIPELINE))
        .unwrap()
        .checkpoint_hi_inclusive = Some(18);
    streams
        .apply(&server, Position::Initial(Some(11)), duplicate)
        .unwrap();
    assert_eq!(
        server
            .cache
            .borrow()
            .as_ref()
            .unwrap()
            .watermark(&[Pipeline::Objects])
            .checkpoint,
        18
    );
    assert_eq!(streams.applied_bytes.get(), 32);
    assert_eq!(streams.received_bytes.get(), 64);
    for stale in [
        frame(&server, 12, reset(12)),
        frame(&server, 11, reset(11)),
        frame(&server, 11, Coverage::NoVersionAdvance(NoVersionAdvance {})),
    ] {
        streams
            .apply(&server, Position::Initial(Some(11)), stale)
            .unwrap();
        assert_eq!(
            cache.get_or_load(id, 12, async { Ok(None) }).await.unwrap(),
            live
        );
    }
    assert_eq!(height(&server), Some(12));

    // The union could include a second change at 13. Preserve the hit at 12 but
    // never use it at 13, or admit the historical answer for the tip at 14.
    streams
        .apply(
            &server,
            Position::Update(10),
            frame(&server, 14, changes(10, 14, ids)),
        )
        .unwrap();
    assert_eq!(
        cache.get_or_load(id, 12, async { Ok(None) }).await.unwrap(),
        live
    );
    let wrapped = Some((SequenceNumber::from_u64(3), ObjectStatus::Wrapped));
    assert_eq!(
        cache
            .get_or_load(id, 13, async { Ok(wrapped) })
            .await
            .unwrap(),
        wrapped
    );
    let recreated = Some((SequenceNumber::from_u64(4), ObjectStatus::Live));
    assert_eq!(
        cache
            .get_or_load(id, 14, async { Ok(recreated) })
            .await
            .unwrap(),
        recreated
    );
    assert_eq!(streams.applied_bytes.get(), 64);
    assert_eq!(height(&server), Some(14));
}

struct Writer {
    url: String,
    progress: watch::Sender<HashMap<String, CommitterWatermark>>,
    updates: ObjectVersionUpdates,
    service: Service,
}

impl Writer {
    async fn start(
        server: &KvRpcServer,
        addr: SocketAddr,
        checkpoint: u64,
        combined: bool,
    ) -> Self {
        let rpc = RpcService::new(addr);
        let updates = ObjectVersionUpdates::new(&Registry::new()).unwrap();
        let progress = watch::Sender::new(
            server
                .served_pipelines
                .names()
                .map(|n| (n.to_owned(), watermark(checkpoint)))
                .collect(),
        );
        let (service, relay) = if combined {
            let mut client = server.client.clone();
            assert!(
                client
                    .accepts_chain_id(VERSIONS, *server.chain_id.as_bytes())
                    .await
                    .unwrap()
            );
            WatermarkService::new_with_object_versions(
                &HashMap::new(),
                progress.subscribe(),
                rpc.shutdown_token(),
                updates.clone(),
                client,
            )
        } else {
            WatermarkService::new(&HashMap::new(), progress.subscribe(), rpc.shutdown_token())
        };
        let service = rpc
            .add_service(WatermarkServiceServer::new(service))
            .run(std::future::ready(()))
            .await
            .unwrap()
            .attach(relay);
        Self {
            url: format!("http://{addr}"),
            progress,
            updates,
            service,
        }
    }

    fn record(&self, checkpoint: u64, ids: &[ObjectID]) {
        self.updates.stage(checkpoint, ids.iter());
        self.progress.send_modify(|samples| {
            for sample in samples.values_mut() {
                *sample = watermark(checkpoint);
            }
        });
    }
}

fn follow(server: &KvRpcServer, writers: &[&Writer]) -> Service {
    let urls: Vec<_> = writers.iter().map(|writer| writer.url.clone()).collect();
    VersionStreams::follow(server, &urls).unwrap()
}

async fn wait_for_event(server: &KvRpcServer, event: &str, count: u64) {
    let counter = server
        .version_streams
        .get()
        .unwrap()
        .events
        .with_label_values(&[event]);
    timeout(WAIT, async {
        while counter.get() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("expected {count} {event} events, got {}", counter.get()));
}

#[tokio::test]
async fn coalesced_updates_match_ordinary_version_reads_at_each_admitted_bound() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let writer = Writer::start(&server, local_address(), 100, true).await;
    let streams = server.version_streams.get().unwrap();
    let follower = follow(&server, &[&writer]);
    wait_for(&server, 100).await;
    let id = ObjectID::random();
    let client = server
        .limited_client("SimulateTransaction", None)
        .with_version_cache(Some(streams.cache.clone()));
    assert_eq!(
        client
            .get_object_version_at_checkpoint(id, 100)
            .await
            .unwrap(),
        None
    );
    mock.clear_read_rows_calls().await;
    assert_eq!(
        client
            .get_object_version_at_checkpoint(id, 100)
            .await
            .unwrap(),
        None
    );
    assert!(mock.read_rows_calls().await.is_empty());
    let mut admitted = server.cache.subscribe();
    let mut ordinary = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".to_string())
        .await
        .unwrap();
    for (checkpoint, status) in [
        (101, ObjectStatus::Live),
        (103, ObjectStatus::Wrapped),
        (105, ObjectStatus::Deleted),
        (107, ObjectStatus::Live),
    ] {
        use sui_kvstore::KeyValueStoreReader;
        mock.insert_row(
            versions::NAME,
            versions::encode_key(&id, checkpoint),
            versions::encode(SequenceNumber::from_u64(checkpoint), status),
        )
        .await;
        writer.record(checkpoint, &[id]);
        writer.record(checkpoint + 1, &[]);
        wait_for(&server, checkpoint + 1).await;
        let pinned = admitted
            .borrow_and_update()
            .as_ref()
            .unwrap()
            .lowest()
            .checkpoint;
        for c in [pinned - 2, pinned - 1, pinned] {
            let expected = ordinary
                .get_object_version_at_checkpoint(id, c)
                .await
                .unwrap();
            let actual = client
                .get_object_version_at_checkpoint(id, c)
                .await
                .unwrap();
            assert_eq!(actual, expected, "at {c}");
        }
    }
    // The ordinary scan cache cannot prove the gap at a previously unread height.
    writer.record(109, &[]);
    wait_for(&server, 109).await;
    mock.clear_read_rows_calls().await;
    assert_eq!(
        client
            .get_object_version_at_checkpoint(id, 109)
            .await
            .unwrap(),
        Some((SequenceNumber::from_u64(107), ObjectStatus::Live))
    );
    assert!(mock.read_rows_calls().await.is_empty());
    timeout(WAIT, follower.shutdown()).await.unwrap().unwrap();
    writer.service.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_writers_stream_ids_and_reconnect_independently_across_a_roll() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let address = local_address();
    let a = Writer::start(&server, address, 20, true).await;
    let b = Writer::start(&server, local_address(), 20, true).await;
    let follower = follow(&server, &[&a, &b]);
    wait_for_event(&server, "subscribed", 2).await;
    let streams = server.version_streams.get().unwrap();
    let id = ObjectID::from_single_byte(2);
    b.record(21, &[id]);
    wait_for(&server, 21).await;
    a.record(21, &[id]);
    wait_for_event(&server, "duplicate", 1).await;
    assert_eq!(streams.received_bytes.get(), 64);
    assert_eq!(streams.applied_bytes.get(), 32);

    a.service.shutdown().await.unwrap();
    b.record(22, &[]);
    wait_for(&server, 22).await;
    streams
        .cache
        .get_or_load(id, 22, async { Ok(None) })
        .await
        .unwrap();
    // The replacement cannot honor the shared cursor yet. Its full snapshot is
    // stale and must not flush the answer supplied at 22.
    let replacement = Writer::start(&server, address, 21, true).await;
    wait_for_event(&server, "subscribed", 3).await;
    let created = Some((SequenceNumber::from_u64(3), ObjectStatus::Live));
    assert_eq!(
        streams
            .cache
            .get_or_load(id, 22, async { Ok(created) })
            .await
            .unwrap(),
        None
    );
    drop(b.service);
    replacement.record(22, &[]);
    replacement.record(23, &[id]);
    wait_for(&server, 23).await;
    assert_eq!(
        streams
            .cache
            .get_or_load(id, 23, async { Ok(created) })
            .await
            .unwrap(),
        created
    );
    assert_eq!(streams.applied_bytes.get(), 64);
    follower.shutdown().await.unwrap();
    replacement.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn losing_both_writers_keeps_the_last_snapshot_until_a_non_regressing_reset() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let address = local_address();
    let a = Writer::start(&server, address, 20, true).await;
    let b = Writer::start(&server, local_address(), 19, true).await;
    let follower = follow(&server, &[&a, &b]);
    wait_for(&server, 20).await;
    let streams = server.version_streams.get().unwrap();
    let id = ObjectID::random();
    streams
        .cache
        .get_or_load(id, 20, async { Ok(None) })
        .await
        .unwrap();
    b.service.shutdown().await.unwrap();
    a.service.shutdown().await.unwrap();
    wait_for_event(&server, "failure", 2).await;
    assert_eq!(height(&server), Some(20));
    let replacement = Writer::start(&server, address, 22, true).await;
    wait_for(&server, 22).await;
    let created = Some((SequenceNumber::from_u64(2), ObjectStatus::Live));
    assert_eq!(
        streams
            .cache
            .get_or_load(id, 22, async { Ok(created) })
            .await
            .unwrap(),
        created
    );
    follower.shutdown().await.unwrap();
    replacement.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_legacy_advance_disables_reuse_until_the_combined_stream_catches_up() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let legacy = Writer::start(&server, local_address(), 19, false).await;
    let writer = Writer::start(&server, local_address(), 20, true).await;
    let follower = follow(&server, &[&legacy, &writer]);
    wait_for_event(&server, "subscribed", 1).await;
    wait_for(&server, 20).await;
    let streams = server.version_streams.get().unwrap();
    let cache = &streams.cache;
    let id = ObjectID::random();
    cache.get_or_load(id, 20, async { Ok(None) }).await.unwrap();
    legacy.record(21, &[id]);
    wait_for(&server, 21).await;
    let created = Some((SequenceNumber::from_u64(1), ObjectStatus::Live));
    assert_eq!(
        cache
            .get_or_load(id, 21, async { Ok(created) })
            .await
            .unwrap(),
        created
    );
    assert_eq!(streams.frontier.lock().cursor(), None);
    writer.record(21, &[id]);
    wait_for_event(&server, "baseline", 2).await;
    assert_eq!(streams.frontier.lock().cursor(), Some(21));
    cache
        .get_or_load(id, 21, async { Ok(created) })
        .await
        .unwrap();
    writer.record(22, &[]);
    wait_for(&server, 22).await;
    assert_eq!(
        cache.get_or_load(id, 22, async { Ok(None) }).await.unwrap(),
        created
    );
    follower.shutdown().await.unwrap();
    writer.service.shutdown().await.unwrap();
    legacy.service.shutdown().await.unwrap();
}

/// Route the combined handshake and the fallback as separate connections, like a
/// per-indexer Service during a rolling replacement.
async fn route_handshake(
    server: &KvRpcServer,
    combined: SocketAddr,
    fallback: SocketAddr,
) -> (SocketAddr, Service) {
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;

    let listener = TcpListener::bind(local_address()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let follower = VersionStreams::follow(server, &[format!("http://{address}")]).unwrap();
    for target in [combined, fallback] {
        let (mut downstream, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
        let mut upstream = TcpStream::connect(target).await.unwrap();
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut upstream, &mut downstream).await;
        });
    }
    (address, follower)
}

#[tokio::test]
async fn fallback_routed_to_an_upgraded_writer_cannot_bypass_identity_checks() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let mut server = replica(addr).await;
    let old_addr = local_address();
    let old = Writer::start(&server, old_addr, 10, false).await;
    let new_addr = local_address();
    let replacement = Writer::start(&server, new_addr, 20, true).await;
    server.chain_id = ChainIdentifier::from(sui_types::digests::CheckpointDigest::new([7; 32]));
    let (_, follower) = route_handshake(&server, old_addr, new_addr).await;
    tokio::select! {
        _ = wait_for_event(&server, "failure", 1) => assert_eq!(height(&server), None),
        _ = wait_for(&server, 20) => panic!("admitted an unchecked replacement's watermarks"),
    }
    follower.shutdown().await.unwrap();
    old.service.shutdown().await.unwrap();
    replacement.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_upgrade_probes_keep_the_live_legacy_stream_until_verified() {
    use sui_kvstore::tables::watermarks;

    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let old_addr = local_address();
    let old = Writer::start(&server, old_addr, 10, false).await;
    let (address, follower) = route_handshake(&server, old_addr, old_addr).await;
    wait_for(&server, 10).await;

    let probe = || async {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::time::resume();
    };
    let assert_legacy = async |count| {
        tokio::select! {
            _ = wait_for_event(&server, "probe_failure", count) => {}
            _ = wait_for_event(&server, "failure", 1) => panic!("probe dropped a healthy legacy stream"),
        }
        old.record(10 + count, &[]);
        wait_for(&server, 10 + count).await;
    };
    // Nothing accepts new connections.
    probe().await;
    assert_legacy(1).await;

    // A terminating pod accepts the probe but closes before the first frame.
    let rpc = RpcService::new(address);
    let shutdown = rpc.shutdown_token().child_token();
    shutdown.cancel();
    let mut client = server.client.clone();
    assert!(
        client
            .accepts_chain_id(VERSIONS, *server.chain_id.as_bytes())
            .await
            .unwrap()
    );
    let (stopping, relay) = WatermarkService::new_with_object_versions(
        &HashMap::new(),
        old.progress.subscribe(),
        shutdown,
        old.updates.clone(),
        client,
    );
    let stopping = rpc
        .add_service(WatermarkServiceServer::new(stopping))
        .run(std::future::ready(()))
        .await
        .unwrap()
        .attach(relay);
    probe().await;
    assert_legacy(2).await;
    stopping.shutdown().await.unwrap();

    // The replacement accepts connections but cannot verify its identity yet.
    let replacement = Writer::start(&server, address, 14, true).await;
    let identity = |bytes| {
        mock.insert_row(
            watermarks::NAME,
            watermarks::encode_key(VERSIONS),
            [(watermarks::col::CHAIN_ID, bytes)],
        )
    };
    identity(Bytes::new()).await;
    probe().await;
    assert_legacy(3).await;
    identity(Bytes::copy_from_slice(server.chain_id.as_bytes())).await;
    probe().await;
    wait_for(&server, 14).await;
    wait_for_event(&server, "subscribed", 1).await;
    follower.shutdown().await.unwrap();
    replacement.service.shutdown().await.unwrap();
    old.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_mismatched_writer_cannot_admit_even_its_legacy_watermarks() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let mut server = replica(addr).await;
    let writer = Writer::start(&server, local_address(), 20, true).await;
    server.chain_id = ChainIdentifier::from(sui_types::digests::CheckpointDigest::new([7; 32]));
    let follower = follow(&server, &[&writer]);
    wait_for_event(&server, "failure", 1).await;
    assert_eq!(height(&server), None);
    follower.shutdown().await.unwrap();
    writer.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn legacy_disconnect_retries_the_combined_method_on_replacement() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let address = local_address();
    let legacy = Writer::start(&server, address, 10, false).await;
    let follower = follow(&server, &[&legacy]);
    wait_for(&server, 10).await;
    legacy.service.shutdown().await.unwrap();
    let upgraded = Writer::start(&server, address, 11, true).await;
    wait_for(&server, 11).await;
    let streams = server.version_streams.get().unwrap();
    assert_eq!(streams.frontier.lock().cursor(), Some(11));
    follower.shutdown().await.unwrap();
    upgraded.service.shutdown().await.unwrap();
}

#[tokio::test]
async fn single_legacy_writer_serves_without_authorizing_interval_hits() {
    let mock = MockBigtableServer::new();
    let (addr, _mock) = mock.start().await.unwrap();
    let server = replica(addr).await;
    let legacy = Writer::start(&server, local_address(), 10, false).await;
    let follower = follow(&server, &[&legacy]);
    wait_for(&server, 10).await;
    let cache = &server.version_streams.get().unwrap().cache;
    let id = ObjectID::random();
    assert_eq!(
        cache.get_or_load(id, 10, async { Ok(None) }).await.unwrap(),
        None
    );
    legacy.record(11, &[id]);
    wait_for(&server, 11).await;
    let created = Some((SequenceNumber::from_u64(1), ObjectStatus::Live));
    assert_eq!(
        cache
            .get_or_load(id, 11, async { Ok(created) })
            .await
            .unwrap(),
        created
    );
    follower.shutdown().await.unwrap();
    legacy.service.shutdown().await.unwrap();
}
