// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    state_sync::{
        Builder, GetCheckpointSummaryRequest, PeerStateSyncInfo, StateSync, StateSyncMessage,
        UnstartedStateSync,
    },
    utils::build_network,
};
use anemo::{PeerId, Request, types::response::StatusCode};
use anyhow::anyhow;
use futures::stream::FuturesOrdered;
use futures::{FutureExt, StreamExt};
use mysten_common::ZipDebugEqIteratorExt;
use prost::Message;
use std::num::NonZeroUsize;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant as StdInstant},
};
use sui_config::node::ArchiveReaderConfig;
use sui_config::object_storage_config::ObjectStoreConfig;
use sui_config::p2p::StateSyncConfig;
use sui_rpc::field::{FieldMask, FieldMaskUtil};
use sui_rpc::merge::Merge;
use sui_rpc::proto::sui::rpc;
use sui_swarm_config::test_utils::{CommitteeFixture, empty_contents};
use sui_types::full_checkpoint_content::CheckpointData;
use sui_types::{
    messages_checkpoint::CheckpointDigest,
    storage::{ReadStore, SharedInMemoryStore, WriteStore},
};
use tempfile::tempdir;
use tokio::time::{Instant, timeout};

#[tokio::test]
async fn server_push_checkpoint() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (ordered_checkpoints, _, _sequence_number_to_digest, _checkpoints) =
        committee.make_empty_checkpoints(2, None);
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    let (
        UnstartedStateSync {
            handle: _handle,
            mut mailbox,
            peer_heights,
            ..
        },
        server,
    ) = Builder::new()
        .store(store)
        .config(StateSyncConfig::randomized_for_testing())
        .build_internal();
    let peer_id = PeerId([9; 32]); // fake PeerId

    peer_heights.write().unwrap().peers.insert(
        peer_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );

    let checkpoint = ordered_checkpoints[1].inner().to_owned();
    let request = Request::new(checkpoint.clone()).with_extension(peer_id);
    server.push_checkpoint_summary(request).await.unwrap();

    assert_eq!(
        peer_heights.read().unwrap().peers.get(&peer_id),
        Some(&PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 1,
            lowest: 0,
        })
    );
    assert_eq!(
        peer_heights
            .read()
            .unwrap()
            .unprocessed_checkpoints
            .get(checkpoint.digest())
            .unwrap()
            .data(),
        checkpoint.data(),
    );
    assert_eq!(
        peer_heights
            .read()
            .unwrap()
            .highest_known_checkpoint_sequence_number(),
        Some(*checkpoint.sequence_number()),
    );
    assert!(matches!(
        mailbox.try_recv().unwrap(),
        StateSyncMessage::StartSyncJob
    ));
}

#[tokio::test]
async fn server_get_checkpoint() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (ordered_checkpoints, _, _sequence_number_to_digest, _checkpoints) =
        committee.make_empty_checkpoints(3, None);

    let (builder, server) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build_internal();

    builder.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    // Requests for the Latest checkpoint should return the genesis checkpoint
    let response = server
        .get_checkpoint_summary(Request::new(GetCheckpointSummaryRequest::Latest))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        response.unwrap().data(),
        ordered_checkpoints.first().unwrap().data(),
    );

    // Requests for checkpoints that aren't in the server's store
    let requests = [
        GetCheckpointSummaryRequest::BySequenceNumber(9),
        GetCheckpointSummaryRequest::ByDigest(CheckpointDigest::new([10; 32])),
    ];
    for request in requests {
        let response = server
            .get_checkpoint_summary(Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert!(response.is_none());
    }

    // Populate the node's store with some checkpoints
    for checkpoint in ordered_checkpoints.clone() {
        builder.store.inner_mut().insert_checkpoint(&checkpoint)
    }
    let latest = ordered_checkpoints.last().unwrap().clone();
    builder
        .store
        .inner_mut()
        .update_highest_synced_checkpoint(&latest);

    let request = Request::new(GetCheckpointSummaryRequest::Latest);
    let response = server
        .get_checkpoint_summary(request)
        .await
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(response.data(), latest.data());

    for checkpoint in ordered_checkpoints {
        let request = Request::new(GetCheckpointSummaryRequest::ByDigest(*checkpoint.digest()));
        let response = server
            .get_checkpoint_summary(request)
            .await
            .unwrap()
            .into_inner()
            .unwrap();
        assert_eq!(response.data(), checkpoint.data());

        let request = Request::new(GetCheckpointSummaryRequest::BySequenceNumber(
            *checkpoint.sequence_number(),
        ));
        let response = server
            .get_checkpoint_summary(request)
            .await
            .unwrap()
            .into_inner()
            .unwrap();
        assert_eq!(response.data(), checkpoint.data());
    }
}

#[tokio::test]
async fn isolated_sync_job() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    // build mock data
    let (ordered_checkpoints, _, sequence_number_to_digest, checkpoints) =
        committee.make_empty_checkpoints(100, None);

    // Build and connect two nodes
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (mut event_loop_1, _handle_1) = builder.build(network_1.clone());
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Init the root committee in both nodes
    event_loop_1.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    event_loop_2.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    // Node 2 will have all the data
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in ordered_checkpoints.clone() {
            store.insert_checkpoint(&checkpoint);
        }
    }

    // Node 1 will know that Node 2 has the data
    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: *ordered_checkpoints.last().unwrap().sequence_number(),
            lowest: 0,
        },
    );
    event_loop_1
        .peer_heights
        .write()
        .unwrap()
        .insert_checkpoint(ordered_checkpoints.last().cloned().unwrap().into_inner());

    // Sync the data
    event_loop_1.maybe_start_checkpoint_summary_sync_task();
    event_loop_1.tasks.join_next().await.unwrap().unwrap();
    assert_eq!(
        ordered_checkpoints.last().map(|x| x.data()),
        Some(
            event_loop_1
                .store
                .get_highest_verified_checkpoint()
                .unwrap()
                .data()
        )
    );

    {
        let store = event_loop_1.store.inner();
        let expected = checkpoints
            .iter()
            .map(|(key, value)| (key, value.data()))
            .collect::<HashMap<_, _>>();
        let actual = store
            .checkpoints()
            .iter()
            .map(|(key, value)| (key, value.data()))
            .collect::<HashMap<_, _>>();
        assert_eq!(actual, expected);
        assert_eq!(
            store.checkpoint_sequence_number_to_digest(),
            &sequence_number_to_digest
        );
    }
}

#[tokio::test]
async fn test_state_sync_using_archive() -> anyhow::Result<()> {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    // build mock data
    let (ordered_checkpoints, ordered_contents, sequence_number_to_digest, checkpoints) =
        committee.make_empty_checkpoints(100, None);
    let temp_dir = tempdir()?.keep();
    // We will delete all checkpoints older than this checkpoint on Node 2
    let oldest_checkpoint_to_keep: u64 = 10;

    // Populate the local directory with checkpoint files
    // It will be used as a checkpoint bucket
    for (idx, summary) in ordered_checkpoints.iter().enumerate() {
        let chk = CheckpointData {
            checkpoint_summary: summary.clone().into(),
            checkpoint_contents: ordered_contents[idx].clone().into_checkpoint_contents(),
            transactions: vec![],
        };
        let checkpoint: sui_types::full_checkpoint_content::Checkpoint = chk.into();
        let mask = FieldMask::from_paths([
            rpc::v2::Checkpoint::path_builder().sequence_number(),
            rpc::v2::Checkpoint::path_builder().summary().bcs().value(),
            rpc::v2::Checkpoint::path_builder().signature().finish(),
            rpc::v2::Checkpoint::path_builder().contents().bcs().value(),
        ]);
        let proto_checkpoint = rpc::v2::Checkpoint::merge_from(&checkpoint, &mask.into());
        let proto_bytes = proto_checkpoint.encode_to_vec();
        let compressed = zstd::encode_all(&proto_bytes[..], 3)?;
        let file_path = temp_dir.join(format!("{}.binpb.zst", summary.sequence_number));
        std::fs::write(file_path, compressed)?;
    }
    let archive_reader_config = ArchiveReaderConfig {
        remote_store_config: ObjectStoreConfig::default(),
        download_concurrency: NonZeroUsize::new(1).unwrap(),
        ingestion_url: Some(format!("file://{}", temp_dir.display())),
        remote_store_options: vec![],
        remote_store_headers: vec![],
    };
    // Build and connect two nodes where Node 1 will be given access to an archive store
    // Node 2 will prune older checkpoints, so Node 1 is forced to backfill from the archive
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .archive_config(Some(archive_reader_config))
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_1, _handle_1) = builder.build(network_1.clone());
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Init the root committee in both nodes
    event_loop_1.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    event_loop_2.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    // Node 2 will have all the data at first
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in ordered_checkpoints.clone() {
            store.insert_checkpoint(&checkpoint);
            store.insert_checkpoint_contents(&checkpoint, empty_contents());
            store.update_highest_synced_checkpoint(&checkpoint);
        }
    }
    // Prune first 10 checkpoint contents from Node 2
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in &ordered_checkpoints[0..(oldest_checkpoint_to_keep as usize)] {
            store.delete_checkpoint_content_test_only(checkpoint.sequence_number)?;
        }
        // Now Node 2 has deleted checkpoint contents from range [0, 10) on local store
        assert_eq!(
            store.get_lowest_available_checkpoint(),
            oldest_checkpoint_to_keep
        );
        assert_eq!(
            store
                .get_highest_synced_checkpoint()
                .unwrap()
                .sequence_number,
            ordered_checkpoints.last().unwrap().sequence_number
        );
        assert_eq!(
            store
                .get_highest_verified_checkpoint()
                .unwrap()
                .sequence_number,
            ordered_checkpoints.last().unwrap().sequence_number
        );
    }

    // Node 1 will know that Node 2 has the data starting checkpoint 10
    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: *ordered_checkpoints.last().unwrap().sequence_number(),
            lowest: oldest_checkpoint_to_keep,
        },
    );

    // Get handle to node 1 store
    let store_1 = event_loop_1.store.clone();

    // Sync the data
    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    let total_time = Instant::now();
    loop {
        {
            let store = store_1.inner();
            if let Some(highest_synced_checkpoint) = store.get_highest_synced_checkpoint()
                && highest_synced_checkpoint.sequence_number
                    == ordered_checkpoints.last().unwrap().sequence_number
            {
                // Node 1 is fully synced to the latest checkpoint on Node 2
                let expected = checkpoints
                    .iter()
                    .map(|(key, value)| (key, value.data()))
                    .collect::<HashMap<_, _>>();
                let actual = store
                    .checkpoints()
                    .iter()
                    .map(|(key, value)| (key, value.data()))
                    .collect::<HashMap<_, _>>();
                assert_eq!(actual, expected);
                assert_eq!(
                    store.checkpoint_sequence_number_to_digest(),
                    &sequence_number_to_digest
                );
                break;
            }
        }
        if total_time.elapsed() > Duration::from_secs(120) {
            return Err(anyhow!("Test timed out"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(())
}

#[tokio::test]
async fn sync_with_checkpoints_being_inserted() {
    telemetry_subscribers::init_for_testing();
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    // build mock data
    let (ordered_checkpoints, _contents, sequence_number_to_digest, checkpoints) =
        committee.make_empty_checkpoints(4, None);

    // Build and connect two nodes
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, handle_2) = builder.build(network_2.clone());
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Init the root committee in both nodes
    event_loop_1.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    event_loop_2.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    // get handles to each node's stores
    let store_1 = event_loop_1.store.clone();
    let store_2 = event_loop_2.store.clone();
    // make sure that node_1 knows about node_2
    event_loop_1.peer_heights.write().unwrap().peers.insert(
        network_2.peer_id(),
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );
    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    let mut subscriber_1 = handle_1.subscribe_to_synced_checkpoints();
    let mut subscriber_2 = handle_2.subscribe_to_synced_checkpoints();

    // Inject one checkpoint and verify that it was shared with the other node
    let mut checkpoint_iter = ordered_checkpoints.clone().into_iter().skip(1);
    let checkpoint = checkpoint_iter.next().unwrap();
    store_1
        .insert_checkpoint_contents(&checkpoint, empty_contents())
        .unwrap();
    store_1.insert_certified_checkpoint(&checkpoint);
    handle_1.send_checkpoint(checkpoint).await;

    timeout(Duration::from_secs(1), async {
        assert_eq!(
            subscriber_1.recv().await.unwrap().data(),
            ordered_checkpoints[1].data(),
        );
        assert_eq!(
            subscriber_2.recv().await.unwrap().data(),
            ordered_checkpoints[1].data()
        );
    })
    .await
    .unwrap();

    // Inject all the checkpoints
    for checkpoint in checkpoint_iter {
        store_1.insert_certified_checkpoint(&checkpoint);
        handle_1.send_checkpoint(checkpoint).await;
    }

    timeout(Duration::from_secs(1), async {
        for checkpoint in &ordered_checkpoints[2..] {
            assert_eq!(subscriber_1.recv().await.unwrap().data(), checkpoint.data());
            assert_eq!(subscriber_2.recv().await.unwrap().data(), checkpoint.data());
        }
    })
    .await
    .unwrap();

    let store_1 = store_1.inner();
    let store_2 = store_2.inner();
    assert_eq!(
        ordered_checkpoints.last().map(|x| x.digest()),
        store_1
            .get_highest_verified_checkpoint()
            .as_ref()
            .map(|x| x.digest())
    );
    assert_eq!(
        ordered_checkpoints.last().map(|x| x.digest()),
        store_2
            .get_highest_verified_checkpoint()
            .as_ref()
            .map(|x| x.digest())
    );

    let expected = checkpoints
        .iter()
        .map(|(key, value)| (key, value.data()))
        .collect::<HashMap<_, _>>();
    let actual_1 = store_1
        .checkpoints()
        .iter()
        .map(|(key, value)| (key, value.data()))
        .collect::<HashMap<_, _>>();
    assert_eq!(actual_1, expected);
    assert_eq!(
        store_1.checkpoint_sequence_number_to_digest(),
        &sequence_number_to_digest
    );

    let actual_2 = store_2
        .checkpoints()
        .iter()
        .map(|(key, value)| (key, value.data()))
        .collect::<HashMap<_, _>>();
    assert_eq!(actual_2, expected);
    assert_eq!(
        store_2.checkpoint_sequence_number_to_digest(),
        &sequence_number_to_digest
    );
}

fn watermark_test_config(hedge_delay_ms: Option<u64>) -> StateSyncConfig {
    StateSyncConfig {
        checkpoint_content_hedge_delay_ms: hedge_delay_ms,
        ..StateSyncConfig::randomized_for_testing()
    }
}

#[tokio::test]
async fn sync_with_checkpoints_watermark() {
    run_sync_with_checkpoints_watermark(None).await;
}

#[tokio::test]
async fn sync_with_checkpoints_watermark_hedged() {
    run_sync_with_checkpoints_watermark(Some(100)).await;
}

async fn run_sync_with_checkpoints_watermark(hedge_delay_ms: Option<u64>) {
    telemetry_subscribers::init_for_testing();
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    // build mock data
    let (ordered_checkpoints, contents, _sequence_number_to_digest, _checkpoints) =
        committee.make_random_checkpoints(4, None);
    let last_checkpoint_seq = *ordered_checkpoints
        .last()
        .cloned()
        .unwrap()
        .sequence_number();
    // Build and connect two nodes
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(watermark_test_config(hedge_delay_ms))
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_1, handle_1) = builder.build(network_1.clone());
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(watermark_test_config(hedge_delay_ms))
        .build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, handle_2) = builder.build(network_2.clone());

    // Init the root committee in both nodes
    let genesis_checkpoint_content = contents.first().cloned().unwrap();
    event_loop_1.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content.clone(),
        committee.committee().to_owned(),
    );
    event_loop_2.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content.clone(),
        committee.committee().to_owned(),
    );

    // get handles to each node's stores
    let store_1 = event_loop_1.store.clone();
    let store_2 = event_loop_2.store.clone();
    let peer_id_1 = network_1.peer_id();

    let peer_heights_1 = event_loop_1.peer_heights.clone();
    let peer_heights_2 = event_loop_2.peer_heights.clone();
    peer_heights_1
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    peer_heights_2
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));

    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    let mut subscriber_1 = handle_1.subscribe_to_synced_checkpoints();
    let mut subscriber_2 = handle_2.subscribe_to_synced_checkpoints();

    network_1.connect(network_2.local_addr()).await.unwrap();

    // Inject one checkpoint and verify that it was shared with the other node
    let mut checkpoint_iter = ordered_checkpoints.clone().into_iter().skip(1);
    let mut contents_iter = contents.clone().into_iter().skip(1);
    let checkpoint_1 = checkpoint_iter.next().unwrap();
    let contents_1 = contents_iter.next().unwrap();
    let checkpoint_seq = checkpoint_1.sequence_number();
    store_1
        .insert_checkpoint_contents(&checkpoint_1, contents_1.clone())
        .unwrap();
    store_1.insert_certified_checkpoint(&checkpoint_1);
    handle_1.send_checkpoint(checkpoint_1.clone()).await;

    timeout(Duration::from_secs(3), async {
        assert_eq!(
            subscriber_1.recv().await.unwrap().data(),
            ordered_checkpoints[1].data(),
        );
        assert_eq!(
            subscriber_2.recv().await.unwrap().data(),
            ordered_checkpoints[1].data()
        );
    })
    .await
    .unwrap();

    assert_eq!(
        store_1
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        checkpoint_seq
    );
    assert_eq!(
        store_2
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        checkpoint_seq
    );
    assert_eq!(
        store_1
            .get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        &1
    );
    assert_eq!(
        store_2
            .get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        &1
    );

    // So far so good.
    // Now we increase Peer 1's low watermark to a high number.
    let a_very_high_checkpoint_seq = 1000;
    store_1
        .inner_mut()
        .set_lowest_available_checkpoint(a_very_high_checkpoint_seq);

    assert!(peer_heights_2.write().unwrap().update_peer_info(
        peer_id_1,
        checkpoint_1.clone().into(),
        Some(a_very_high_checkpoint_seq),
    ));

    // Inject all the checkpoints to Peer 1
    for (checkpoint, contents) in checkpoint_iter.zip_debug_eq(contents_iter) {
        store_1
            .insert_checkpoint_contents(&checkpoint, contents)
            .unwrap();
        store_1.insert_certified_checkpoint(&checkpoint);
        handle_1.send_checkpoint(checkpoint).await;
    }

    // Peer 1 has all the checkpoint contents, but not Peer 2
    timeout(Duration::from_secs(1), async {
        for (checkpoint, contents) in ordered_checkpoints[2..]
            .iter()
            .zip_debug_eq(contents.clone().into_iter().skip(2))
        {
            assert_eq!(subscriber_1.recv().await.unwrap().data(), checkpoint.data());
            let content_digest = contents.into_checkpoint_contents_digest();
            store_1
                .get_full_checkpoint_contents(None, &content_digest)
                .unwrap();
            assert_eq!(
                store_2.get_full_checkpoint_contents(None, &content_digest),
                None
            );
        }
    })
    .await
    .unwrap();
    subscriber_2.try_recv().unwrap_err();

    assert_eq!(
        store_1
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints.last().unwrap().sequence_number()
    );
    assert_eq!(
        store_2
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints[1].sequence_number()
    );

    assert_eq!(
        store_1
            .get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq
    );

    // Add Peer 3
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(watermark_test_config(hedge_delay_ms))
        .build();
    let network_3 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_3, handle_3) = builder.build(network_3.clone());

    let mut subscriber_3 = handle_3.subscribe_to_synced_checkpoints();
    network_3.connect(network_1.local_addr()).await.unwrap();
    network_3.connect(network_2.local_addr()).await.unwrap();
    let store_3 = event_loop_3.store.clone();
    let peer_heights_3 = event_loop_3.peer_heights.clone();
    peer_heights_3
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    event_loop_3.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content.clone(),
        committee.committee().to_owned(),
    );
    tokio::spawn(event_loop_3.start());

    // Peer 3 is able to sync checkpoint 1 with the help from Peer 2
    timeout(Duration::from_secs(1), async {
        assert_eq!(
            subscriber_3.recv().await.unwrap().data(),
            ordered_checkpoints[1].data()
        );
        let content_digest = contents[1].clone().into_checkpoint_contents_digest();
        store_3
            .get_full_checkpoint_contents(None, &content_digest)
            .unwrap();
    })
    .await
    .unwrap();
    subscriber_3.try_recv().unwrap_err();
    subscriber_2.try_recv().unwrap_err();

    assert_eq!(
        store_2
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints[1].sequence_number(),
    );
    assert_eq!(
        store_3
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        ordered_checkpoints[1].sequence_number(),
    );

    // Now set Peer 1's low watermark back to 0
    store_1.inner_mut().set_lowest_available_checkpoint(0);

    // Peer 2 and Peer 3 will know about this change by `get_checkpoint_availability`
    // Soon we expect them to have all checkpoints's content.
    timeout(Duration::from_secs(10), async {
        for (checkpoint, contents) in ordered_checkpoints[2..]
            .iter()
            .zip_debug_eq(contents.clone().into_iter().skip(2))
        {
            assert_eq!(subscriber_2.recv().await.unwrap().data(), checkpoint.data());
            assert_eq!(subscriber_3.recv().await.unwrap().data(), checkpoint.data());
            let content_digest = contents.into_checkpoint_contents_digest();
            store_2
                .get_full_checkpoint_contents(None, &content_digest)
                .unwrap();
            store_3
                .get_full_checkpoint_contents(None, &content_digest)
                .unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store_2
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq
    );
    assert_eq!(
        store_3
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq
    );
    assert_eq!(
        store_2
            .get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq
    );
    assert_eq!(
        store_3
            .get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq
    );

    // Now set Peer 1 and 2's low watermark to a very high number
    store_1
        .inner_mut()
        .set_lowest_available_checkpoint(a_very_high_checkpoint_seq);

    store_2
        .inner_mut()
        .set_lowest_available_checkpoint(a_very_high_checkpoint_seq);

    // Start Peer 4
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(watermark_test_config(hedge_delay_ms))
        .build();
    let network_4 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_4, handle_4) = builder.build(network_4.clone());

    let mut subscriber_4 = handle_4.subscribe_to_synced_checkpoints();
    let store_4 = event_loop_4.store.clone();
    let peer_heights_4 = event_loop_4.peer_heights.clone();
    peer_heights_4
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    event_loop_4.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        genesis_checkpoint_content,
        committee.committee().to_owned(),
    );
    tokio::spawn(event_loop_4.start());
    // Need to connect 4 to 1, 2, 3 manually, as it does not have discovery enabled
    network_4.connect(network_1.local_addr()).await.unwrap();
    network_4.connect(network_2.local_addr()).await.unwrap();
    network_4.connect(network_3.local_addr()).await.unwrap();

    // Peer 4 syncs everything with Peer 3
    timeout(Duration::from_secs(3), async {
        for (checkpoint, contents) in ordered_checkpoints[1..]
            .iter()
            .zip_debug_eq(contents.clone().into_iter().skip(1))
        {
            assert_eq!(subscriber_4.recv().await.unwrap().data(), checkpoint.data());
            let content_digest = contents.into_checkpoint_contents_digest();
            store_4
                .get_full_checkpoint_contents(None, &content_digest)
                .unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store_4
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq
    );
}

/// Tests that the max_checkpoint_lookahead config correctly limits how far ahead
/// pushed checkpoints can be stored, and that state sync still works correctly
/// to eventually sync all checkpoints.
#[tokio::test]
async fn sync_with_max_lookahead_rejection() {
    telemetry_subscribers::init_for_testing();
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);

    let num_checkpoints: u64 = 20;
    let (ordered_checkpoints, _contents, _sequence_number_to_digest, _checkpoints) =
        committee.make_empty_checkpoints(num_checkpoints as usize, None);
    let small_lookahead: u64 = 5;
    let config_with_small_lookahead = StateSyncConfig {
        max_checkpoint_lookahead: Some(small_lookahead),
        ..StateSyncConfig::randomized_for_testing()
    };

    // Build Node 1 (the receiving node) with small lookahead.
    let store_1 = SharedInMemoryStore::default();
    let (
        UnstartedStateSync {
            handle: _handle_1,
            mailbox: _mailbox_1,
            peer_heights: peer_heights_1,
            ..
        },
        server_1,
    ) = Builder::new()
        .store(store_1.clone())
        .config(config_with_small_lookahead.clone())
        .build_internal();

    // Build Node 2 (the source node with all checkpoints)
    let (builder, state_sync_router) = Builder::new()
        .store(SharedInMemoryStore::default())
        .config(StateSyncConfig::randomized_for_testing())
        .build();
    let network_2 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_2, _handle_2) = builder.build(network_2.clone());

    // Init genesis state in both nodes
    store_1.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );
    event_loop_2.store.inner_mut().insert_genesis_state(
        ordered_checkpoints.first().cloned().unwrap(),
        empty_contents(),
        committee.committee().to_owned(),
    );

    // Populate Node 2's store with all checkpoints and contents
    {
        let mut store = event_loop_2.store.inner_mut();
        for checkpoint in ordered_checkpoints.iter().skip(1) {
            store.insert_certified_checkpoint(checkpoint);
            store.insert_checkpoint_contents(checkpoint, empty_contents());
        }
        store.update_highest_synced_checkpoint(ordered_checkpoints.last().unwrap());
    }

    // Set up peer info so the server recognizes the fake peer for initial test
    let fake_peer_id = PeerId([9; 32]);
    peer_heights_1.write().unwrap().insert_peer_info(
        fake_peer_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 0,
            lowest: 0,
        },
    );

    // Phase 1: Verify lookahead rejection by manually pushing checkpoints
    // Push all checkpoints via the server handler - server should reject those beyond lookahead
    for checkpoint in ordered_checkpoints.iter().skip(1) {
        let request = Request::new(checkpoint.clone().into_inner()).with_extension(fake_peer_id);
        server_1.push_checkpoint_summary(request).await.unwrap();
    }

    // Verify the lookahead logic:
    // - Checkpoints 1-5 should be stored (within lookahead from genesis at 0)
    // - Checkpoints 6-19 should NOT be stored (beyond lookahead)
    {
        let heights = peer_heights_1.read().unwrap();

        for seq in 1..=small_lookahead {
            let checkpoint = &ordered_checkpoints[seq as usize];
            assert!(
                heights
                    .unprocessed_checkpoints
                    .contains_key(checkpoint.digest()),
                "Checkpoint {seq} should be stored (within lookahead of {small_lookahead})",
            );
        }

        for seq in (small_lookahead + 1)..num_checkpoints {
            let checkpoint = &ordered_checkpoints[seq as usize];
            assert!(
                !heights
                    .unprocessed_checkpoints
                    .contains_key(checkpoint.digest()),
                "Checkpoint {seq} should NOT be stored (beyond lookahead of {small_lookahead})",
            );
        }

        // Peer height should be updated even for rejected checkpoints
        let peer_info = heights.peers.get(&fake_peer_id).unwrap();
        assert_eq!(
            peer_info.height,
            *ordered_checkpoints.last().unwrap().sequence_number(),
            "Peer height should be updated even for rejected checkpoints"
        );
    }

    // Phase 2: Now build a proper Node 1 with networking and start the sync loop
    // to verify that sync works correctly despite the lookahead limit
    let (builder, state_sync_router) = Builder::new()
        .store(store_1.clone())
        .config(config_with_small_lookahead)
        .build();
    let network_1 = build_network(|router| router.merge(state_sync_router));
    let (event_loop_1, _handle_1) = builder.build(network_1.clone());

    let peer_heights_1 = event_loop_1.peer_heights.clone();
    peer_heights_1
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));

    let peer_id_2 = network_2.peer_id();

    // Start both event loops
    tokio::spawn(event_loop_1.start());
    tokio::spawn(event_loop_2.start());

    // Connect the networks
    network_1.connect(network_2.local_addr()).await.unwrap();

    // Wait for peer discovery
    timeout(Duration::from_secs(5), async {
        loop {
            if peer_heights_1
                .read()
                .unwrap()
                .peers
                .contains_key(&peer_id_2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Peer discovery timed out");

    // Wait for sync to complete - Node 1 should eventually sync all checkpoints
    // despite the lookahead limit, because the sync loop handles this correctly
    let last_checkpoint_seq = *ordered_checkpoints.last().unwrap().sequence_number();
    timeout(Duration::from_secs(10), async {
        loop {
            let highest_synced = store_1
                .get_highest_synced_checkpoint()
                .map(|c| *c.sequence_number())
                .unwrap_or(0);
            if highest_synced >= last_checkpoint_seq {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Sync timed out - Node 1 should have synced all checkpoints");

    // Verify final state: all checkpoints should be synced
    assert_eq!(
        store_1
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq,
        "Node 1 should have synced all checkpoints"
    );
    assert_eq!(
        store_1
            .get_highest_verified_checkpoint()
            .unwrap()
            .sequence_number(),
        &last_checkpoint_seq,
        "Node 1 should have verified all checkpoints"
    );

    // Verify all checkpoint contents are available
    for checkpoint in ordered_checkpoints.iter().skip(1) {
        let seq = *checkpoint.sequence_number();
        let contents_digest = &checkpoint.content_digest;
        assert!(
            store_1
                .get_full_checkpoint_contents(Some(seq), contents_digest)
                .is_some(),
            "Checkpoint {} contents should be available",
            seq
        );
    }
}

#[test]
fn test_peer_score_throughput_calculation() {
    use super::PeerScore;

    let window = Duration::from_secs(60);
    let failure_rate = 0.3;
    let mut score = PeerScore::new(window, failure_rate);

    // No samples - should return None
    assert!(score.effective_throughput().is_none());
    assert!(!score.is_failing());

    // Single sample: 100 units in 1 second = 100 throughput
    score.record_success(100, Duration::from_secs(1));
    let throughput = score.effective_throughput().unwrap();
    assert!((throughput - 100.0).abs() < 0.01);

    // Add another sample: 200 units in 2 seconds = 100 throughput
    // Combined: 300 units in 3 seconds = 100 throughput
    score.record_success(200, Duration::from_secs(2));
    let throughput = score.effective_throughput().unwrap();
    assert!((throughput - 100.0).abs() < 0.01);

    // Add a faster sample: 500 units in 1 second
    // Combined: 800 units in 4 seconds = 200 throughput
    score.record_success(500, Duration::from_secs(1));
    let throughput = score.effective_throughput().unwrap();
    assert!((throughput - 200.0).abs() < 0.01);
}

#[test]
fn test_peer_score_failure_tracking() {
    use super::PeerScore;

    let window = Duration::from_secs(60);
    let failure_rate = 0.3;
    let mut score = PeerScore::new(window, failure_rate);

    // Initially not failing (no samples)
    assert!(!score.is_failing());

    // Record 7 successes
    for _ in 0..7 {
        score.record_success(100, Duration::from_secs(1));
    }

    // Record 2 failures: 2/9 = 22% < 30%, and below min samples (10)
    score.record_failure();
    score.record_failure();
    assert!(!score.is_failing());

    // Record 1 more success to reach 10 samples: 2/10 = 20% < 30%, not failing
    score.record_success(100, Duration::from_secs(1));
    assert!(!score.is_failing());

    // Record 1 more failure: 3/11 = 27% < 30%, not failing
    score.record_failure();
    assert!(!score.is_failing());

    // Record 1 more failure: 4/12 = 33% >= 30%, is_failing
    score.record_failure();
    assert!(score.is_failing());
}

#[test]
fn test_peer_heights_score_recording() {
    use super::{PeerHeights, PeerStateSyncInfo};
    use anemo::PeerId;
    use sui_types::digests::CheckpointDigest;

    let peer_id = PeerId([1; 32]);

    let mut peer_heights = PeerHeights {
        peers: HashMap::from([(
            peer_id,
            PeerStateSyncInfo {
                genesis_checkpoint_digest: CheckpointDigest::default(),
                on_same_chain_as_us: true,
                height: 0,
                lowest: 0,
            },
        )]),
        unprocessed_checkpoints: HashMap::new(),
        sequence_number_to_digest: HashMap::new(),
        scores: HashMap::new(),
        wait_interval_when_no_peer_to_sync_content: Duration::from_secs(1),
        peer_scoring_window: Duration::from_secs(60),
        peer_failure_rate: 0.3,
        checkpoint_content_timeout_min: Duration::from_secs(10),
        checkpoint_content_timeout_max: Duration::from_secs(30),
        exploration_probability: 0.1,
    };

    // Initially no throughput data and not failing
    assert!(peer_heights.get_throughput(&peer_id).is_none());
    assert!(!peer_heights.is_failing(&peer_id));

    // Record some successes
    peer_heights.record_success(peer_id, 100, Duration::from_secs(1));
    let throughput = peer_heights.get_throughput(&peer_id).unwrap();
    assert!((throughput - 100.0).abs() < 0.01);

    // Record more successes
    peer_heights.record_success(peer_id, 200, Duration::from_secs(1));
    let throughput = peer_heights.get_throughput(&peer_id).unwrap();
    // 300 bytes / 2 seconds = 150 bytes/sec
    assert!((throughput - 150.0).abs() < 0.01);

    // Record more successes to reach 8 total
    for _ in 0..6 {
        peer_heights.record_success(peer_id, 100, Duration::from_secs(1));
    }

    // Record 2 failures: 2/10 = 20% < 30%, not failing
    peer_heights.record_failure(peer_id);
    peer_heights.record_failure(peer_id);
    assert!(!peer_heights.is_failing(&peer_id));

    // Record 2 more failures: 4/12 = 33% >= 30%, is_failing
    peer_heights.record_failure(peer_id);
    peer_heights.record_failure(peer_id);
    assert!(peer_heights.is_failing(&peer_id));
}

#[tokio::test]
async fn test_peer_balancer_sorts_by_throughput() {
    use super::{PeerBalancer, PeerCheckpointRequestType, PeerHeights, PeerStateSyncInfo};
    use std::sync::{Arc, RwLock};

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (ordered_checkpoints, _, _, _) = committee.make_empty_checkpoints(2, None);

    let network_1 = build_network(|r| r);
    let network_2 = build_network(|r| r);
    let network_3 = build_network(|r| r);

    network_1.connect(network_2.local_addr()).await.unwrap();
    network_1.connect(network_3.local_addr()).await.unwrap();

    let mut peer_heights = PeerHeights {
        peers: HashMap::new(),
        unprocessed_checkpoints: HashMap::new(),
        sequence_number_to_digest: HashMap::new(),
        scores: HashMap::new(),
        wait_interval_when_no_peer_to_sync_content: Duration::from_secs(1),
        peer_scoring_window: Duration::from_secs(60),
        peer_failure_rate: 0.3,
        checkpoint_content_timeout_min: Duration::from_secs(10),
        checkpoint_content_timeout_max: Duration::from_secs(30),
        exploration_probability: 0.1,
    };

    let peer_2_id = network_2.peer_id();
    let peer_3_id = network_3.peer_id();

    peer_heights.peers.insert(
        peer_2_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 10,
            lowest: 0,
        },
    );
    peer_heights.peers.insert(
        peer_3_id,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: *ordered_checkpoints[0].digest(),
            on_same_chain_as_us: true,
            height: 10,
            lowest: 0,
        },
    );

    // peer_2: slow (10 bytes/sec)
    peer_heights.record_success(peer_2_id, 100, Duration::from_secs(10));
    // peer_3: fast (1000 bytes/sec)
    peer_heights.record_success(peer_3_id, 1000, Duration::from_secs(1));

    let peer_heights = Arc::new(RwLock::new(peer_heights));

    let balancer = PeerBalancer::new(&network_1, peer_heights, PeerCheckpointRequestType::Summary);

    let peers: Vec<_> = balancer.collect();

    // Both peers should be present, fast peer first
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0].inner().peer_id(), peer_3_id);
    assert_eq!(peers[1].inner().peer_id(), peer_2_id);
}

#[test]
fn test_peer_score_failing_since_tracking() {
    use super::PeerScore;

    let window = Duration::from_secs(60);
    let failure_rate = 0.3;
    let mut score = PeerScore::new(window, failure_rate);

    // Initially, failing_since should be None
    assert!(score.failing_since.is_none());

    // Not enough samples to be failing, update_failing_state should keep None
    score.update_failing_state();
    assert!(score.failing_since.is_none());

    // Make the peer failing: 7 successes + 4 failures = 11 samples, 4/11 = 36% > 30%
    for _ in 0..7 {
        score.record_success(100, Duration::from_secs(1));
    }
    for _ in 0..4 {
        score.record_failure();
    }
    assert!(score.is_failing());

    // update_failing_state should set failing_since
    score.update_failing_state();
    assert!(score.failing_since.is_some());
    let first_failing_since = score.failing_since.unwrap();

    // Calling again should not change the timestamp
    std::thread::sleep(Duration::from_millis(10));
    score.update_failing_state();
    assert_eq!(score.failing_since.unwrap(), first_failing_since);

    // A single success does NOT clear failing_since while the windowed failure rate is still
    // above the threshold (8 successes + 4 failures = 33% >= 30%, still failing).
    score.record_success(100, Duration::from_secs(1));
    assert!(score.is_failing());
    score.update_failing_state();
    assert_eq!(score.failing_since.unwrap(), first_failing_since);

    // failing_since is cleared only once the windowed failure rate drops back below the
    // threshold (14 successes + 4 failures = ~22% < 30%), which update_failing_state detects.
    for _ in 0..6 {
        score.record_success(100, Duration::from_secs(1));
    }
    assert!(!score.is_failing());
    score.update_failing_state();
    assert!(score.failing_since.is_none());
}

#[test]
fn test_peer_score_consistently_failing() {
    use super::PeerScore;

    let window = Duration::from_secs(60);
    let failure_rate = 0.3;
    let mut score = PeerScore::new(window, failure_rate);

    // Not failing yet
    assert!(!score.consistently_failing(Duration::from_millis(50)));

    // Make the peer failing
    for _ in 0..7 {
        score.record_success(100, Duration::from_secs(1));
    }
    for _ in 0..4 {
        score.record_failure();
    }
    score.update_failing_state();
    assert!(score.failing_since.is_some());

    // Just became failing, should not be consistently failing with any positive threshold
    assert!(!score.consistently_failing(Duration::from_secs(1)));

    // But should be consistently failing with zero threshold
    assert!(score.consistently_failing(Duration::ZERO));

    // Wait a bit and check with a small threshold
    std::thread::sleep(Duration::from_millis(60));
    assert!(score.consistently_failing(Duration::from_millis(50)));
}

#[test]
fn test_find_peer_to_report_for_failure() {
    use super::{PeerHeights, PeerScore, PeerStateSyncInfo};
    use anemo::PeerId;

    let mut peer_heights = PeerHeights {
        peers: HashMap::new(),
        unprocessed_checkpoints: HashMap::new(),
        sequence_number_to_digest: HashMap::new(),
        scores: HashMap::new(),
        wait_interval_when_no_peer_to_sync_content: Duration::from_secs(1),
        peer_scoring_window: Duration::from_secs(60),
        peer_failure_rate: 0.3,
        checkpoint_content_timeout_min: Duration::from_secs(10),
        checkpoint_content_timeout_max: Duration::from_secs(30),
        exploration_probability: 0.1,
    };

    let peer_a = PeerId([1; 32]);
    let peer_b = PeerId([2; 32]);
    let genesis_digest = CheckpointDigest::default();

    peer_heights.peers.insert(
        peer_a,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: genesis_digest,
            on_same_chain_as_us: true,
            height: 10,
            lowest: 0,
        },
    );
    peer_heights.peers.insert(
        peer_b,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: genesis_digest,
            on_same_chain_as_us: true,
            height: 10,
            lowest: 0,
        },
    );

    // No scores yet, should return None
    assert!(
        peer_heights
            .find_peer_to_report_for_failure(Duration::from_secs(1))
            .is_none()
    );

    // Create a score for peer_a that has been failing for longer
    let mut score_a = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..7 {
        score_a.record_success(100, Duration::from_secs(1));
    }
    for _ in 0..4 {
        score_a.record_failure();
    }
    // Manually set failing_since to a time in the past
    score_a.failing_since = Some(StdInstant::now() - Duration::from_secs(120));
    peer_heights.scores.insert(peer_a, score_a);

    // Create a score for peer_b that has been failing for less time
    let mut score_b = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..7 {
        score_b.record_success(100, Duration::from_secs(1));
    }
    for _ in 0..4 {
        score_b.record_failure();
    }
    score_b.failing_since = Some(StdInstant::now() - Duration::from_secs(30));
    peer_heights.scores.insert(peer_b, score_b);

    // With a 10-second threshold, both are eligible but peer_a has been failing longer
    let result = peer_heights.find_peer_to_report_for_failure(Duration::from_secs(10));
    assert_eq!(result, Some(peer_a));

    // With a 60-second threshold, only peer_a qualifies
    let result = peer_heights.find_peer_to_report_for_failure(Duration::from_secs(60));
    assert_eq!(result, Some(peer_a));

    // With a 200-second threshold, neither qualifies
    let result = peer_heights.find_peer_to_report_for_failure(Duration::from_secs(200));
    assert!(result.is_none());
}

#[test]
fn test_find_peer_to_report_respects_same_chain() {
    use super::{PeerHeights, PeerScore, PeerStateSyncInfo};
    use anemo::PeerId;

    let mut peer_heights = PeerHeights {
        peers: HashMap::new(),
        unprocessed_checkpoints: HashMap::new(),
        sequence_number_to_digest: HashMap::new(),
        scores: HashMap::new(),
        wait_interval_when_no_peer_to_sync_content: Duration::from_secs(1),
        peer_scoring_window: Duration::from_secs(60),
        peer_failure_rate: 0.3,
        checkpoint_content_timeout_min: Duration::from_secs(10),
        checkpoint_content_timeout_max: Duration::from_secs(30),
        exploration_probability: 0.1,
    };

    let peer_a = PeerId([1; 32]);
    let genesis_digest = CheckpointDigest::default();

    peer_heights.peers.insert(
        peer_a,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: genesis_digest,
            on_same_chain_as_us: true,
            height: 10,
            lowest: 0,
        },
    );

    // Peer not on same chain should not be selected
    let peer_b = PeerId([2; 32]);
    peer_heights.peers.insert(
        peer_b,
        PeerStateSyncInfo {
            genesis_checkpoint_digest: genesis_digest,
            on_same_chain_as_us: false,
            height: 10,
            lowest: 0,
        },
    );

    let mut score_a = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..7 {
        score_a.record_success(100, Duration::from_secs(1));
    }
    for _ in 0..4 {
        score_a.record_failure();
    }
    score_a.failing_since = Some(StdInstant::now() - Duration::from_secs(600));
    peer_heights.scores.insert(peer_a, score_a);

    // peer_b has a failing score too, but is NOT on same chain
    let mut score_b = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..7 {
        score_b.record_success(100, Duration::from_secs(1));
    }
    for _ in 0..4 {
        score_b.record_failure();
    }
    score_b.failing_since = Some(StdInstant::now() - Duration::from_secs(600));
    peer_heights.scores.insert(peer_b, score_b);

    // find_peer_to_report should only return peer_a (on same chain)
    let result = peer_heights.find_peer_to_report_for_failure(Duration::from_secs(10));
    assert_eq!(result, Some(peer_a));
}

#[test]
fn test_adaptive_timeout_calculation() {
    use super::compute_adaptive_timeout;

    let min_timeout = Duration::from_secs(10);
    let max_timeout = Duration::from_secs(30);

    // Helper to check timeout is within expected range (base ± 10% jitter)
    let assert_in_range = |timeout: Duration, expected_base: f64| {
        let timeout_secs = timeout.as_secs_f64();
        let jitter_range = expected_base * 0.1;
        let min_expected = (expected_base - jitter_range).max(min_timeout.as_secs_f64());
        let max_expected = expected_base + jitter_range;
        assert!(
            timeout_secs >= min_expected && timeout_secs <= max_expected,
            "timeout {} not in range [{}, {}]",
            timeout_secs,
            min_expected,
            max_expected
        );
    };

    // Empty checkpoint - base timeout only (10s ± 10%)
    let timeout = compute_adaptive_timeout(0, min_timeout, max_timeout);
    assert_in_range(timeout, 10.0);

    // Medium checkpoint with 1000 txns: base 12s ± 10%
    let timeout = compute_adaptive_timeout(1000, min_timeout, max_timeout);
    assert_in_range(timeout, 12.0);

    // Half-full checkpoint with 5000 txns: base 20s ± 10%
    let timeout = compute_adaptive_timeout(5000, min_timeout, max_timeout);
    assert_in_range(timeout, 20.0);

    // A checkpoint at the maximum gets exactly the maximum, and no jitter exceeds it.
    for _ in 0..100 {
        assert_eq!(
            compute_adaptive_timeout(10000, min_timeout, max_timeout),
            max_timeout
        );
        assert!(compute_adaptive_timeout(9500, min_timeout, max_timeout) <= max_timeout);
    }

    assert_eq!(
        compute_adaptive_timeout(10000, Duration::ZERO, Duration::ZERO),
        Duration::ZERO
    );
}

/// Serves state sync like `Server`, but waits `delay` before answering each checkpoint
/// contents request, or only requests for `delayed_digest` if it is set.
struct DelayedContentsServer<S> {
    inner: super::server::Server<S>,
    delay: Duration,
    delayed_digest: Option<sui_types::digests::CheckpointContentsDigest>,
    /// If this is set, v2 contents requests fail with this status after the delay.
    failure: Option<StatusCode>,
    /// Makes the contents digests request, the first request of a paginated download, fail if it is
    /// set.
    pages_fail: bool,
}

impl<S> DelayedContentsServer<S> {
    async fn delay(&self, digest: &sui_types::digests::CheckpointContentsDigest) {
        if self.delayed_digest.is_none_or(|delayed| delayed == *digest) {
            tokio::time::sleep(self.delay).await;
        }
    }
}

#[anemo::async_trait]
impl<S> StateSync for DelayedContentsServer<S>
where
    S: WriteStore + Send + Sync + 'static,
{
    async fn push_checkpoint_summary(
        &self,
        request: Request<sui_types::messages_checkpoint::CertifiedCheckpointSummary>,
    ) -> Result<anemo::Response<()>, anemo::rpc::Status> {
        self.inner.push_checkpoint_summary(request).await
    }

    async fn get_checkpoint_summary(
        &self,
        request: Request<GetCheckpointSummaryRequest>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::CertifiedCheckpointSummary>>,
        anemo::rpc::Status,
    > {
        self.inner.get_checkpoint_summary(request).await
    }

    async fn get_checkpoint_availability(
        &self,
        request: Request<()>,
    ) -> Result<anemo::Response<super::GetCheckpointAvailabilityResponse>, anemo::rpc::Status> {
        self.inner.get_checkpoint_availability(request).await
    }

    async fn get_checkpoint_contents(
        &self,
        request: Request<sui_types::digests::CheckpointContentsDigest>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::FullCheckpointContents>>,
        anemo::rpc::Status,
    > {
        self.delay(request.inner()).await;
        self.inner.get_checkpoint_contents(request).await
    }

    async fn get_checkpoint_contents_v2(
        &self,
        request: Request<sui_types::digests::CheckpointContentsDigest>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::VersionedFullCheckpointContents>>,
        anemo::rpc::Status,
    > {
        self.delay(request.inner()).await;
        if let Some(failure) = self.failure {
            return Err(anemo::rpc::Status::new(failure));
        }
        self.inner.get_checkpoint_contents_v2(request).await
    }

    async fn get_checkpoint_contents_digests(
        &self,
        request: Request<sui_types::messages_checkpoint::CheckpointSequenceNumber>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::CheckpointContents>>,
        anemo::rpc::Status,
    > {
        if self.pages_fail {
            return Err(anemo::rpc::Status::new(StatusCode::InternalServerError));
        }
        self.inner.get_checkpoint_contents_digests(request).await
    }

    async fn get_checkpoint_transactions(
        &self,
        request: Request<super::GetCheckpointTransactionsRequest>,
    ) -> Result<
        anemo::Response<Option<Vec<sui_types::base_types::ExecutionData>>>,
        anemo::rpc::Status,
    > {
        self.inner.get_checkpoint_transactions(request).await
    }
}

/// Builds a peer whose store holds the first `checkpoints_with_contents` of `checkpoints`
/// (genesis included) with their contents. It answers each contents request after
/// `contents_delay`.
fn build_contents_peer(
    committee: &CommitteeFixture,
    checkpoints: &[sui_types::messages_checkpoint::VerifiedCheckpoint],
    contents: &[sui_types::messages_checkpoint::VerifiedCheckpointContents],
    checkpoints_with_contents: usize,
    contents_delay: Duration,
) -> anemo::Network {
    build_delayed_contents_peer(
        committee,
        checkpoints,
        contents,
        checkpoints_with_contents,
        contents_delay,
        None,
        None,
    )
}

/// Like `build_contents_peer`, but if `delayed_digest` is set, only requests for those contents
/// wait `contents_delay`. If `failure` is set, v2 contents requests fail with that status.
fn build_delayed_contents_peer(
    committee: &CommitteeFixture,
    checkpoints: &[sui_types::messages_checkpoint::VerifiedCheckpoint],
    contents: &[sui_types::messages_checkpoint::VerifiedCheckpointContents],
    checkpoints_with_contents: usize,
    contents_delay: Duration,
    delayed_digest: Option<sui_types::digests::CheckpointContentsDigest>,
    failure: Option<StatusCode>,
) -> anemo::Network {
    build_contents_peer_with_options(
        committee,
        checkpoints,
        contents,
        checkpoints_with_contents,
        contents_delay,
        delayed_digest,
        failure,
        false,
    )
}

/// Like `build_delayed_contents_peer`, but if `pages_fail` is set, the contents digests request
/// that starts a paginated download fails.
#[allow(clippy::too_many_arguments)]
fn build_contents_peer_with_options(
    committee: &CommitteeFixture,
    checkpoints: &[sui_types::messages_checkpoint::VerifiedCheckpoint],
    contents: &[sui_types::messages_checkpoint::VerifiedCheckpointContents],
    checkpoints_with_contents: usize,
    contents_delay: Duration,
    delayed_digest: Option<sui_types::digests::CheckpointContentsDigest>,
    failure: Option<StatusCode>,
    pages_fail: bool,
) -> anemo::Network {
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    for (checkpoint, checkpoint_contents) in checkpoints
        .iter()
        .zip_debug_eq(contents)
        .take(checkpoints_with_contents)
        .skip(1)
    {
        store.insert_checkpoint(checkpoint).unwrap();
        store
            .insert_checkpoint_contents(checkpoint, checkpoint_contents.clone())
            .unwrap();
        store.update_highest_synced_checkpoint(checkpoint).unwrap();
    }
    let (_state_sync, server) = Builder::new().store(store).build_internal();
    let router =
        anemo::Router::new().add_rpc_service(super::StateSyncServer::new(DelayedContentsServer {
            inner: server,
            delay: contents_delay,
            delayed_digest,
            failure,
            pages_fail,
        }));
    build_network(|r| r.merge(router))
}

/// A node that downloads checkpoint contents from test peers, with the peer heights it uses to
/// pick them.
struct HedgeTestClient {
    network: anemo::Network,
    store: SharedInMemoryStore,
    peer_heights: std::sync::Arc<std::sync::RwLock<super::PeerHeights>>,
    metrics: super::metrics::Metrics,
    genesis_digest: CheckpointDigest,
}

impl HedgeTestClient {
    /// Connects to each peer and records it as having announced the given height.
    async fn new(genesis_digest: CheckpointDigest, peers: &[(&anemo::Network, u64)]) -> Self {
        let store = SharedInMemoryStore::default();
        let (state_sync, _) = Builder::new().store(store.clone()).build_internal();
        let client = Self {
            network: build_network(|r| r),
            store,
            peer_heights: state_sync.peer_heights.clone(),
            metrics: super::metrics::Metrics::enabled(&prometheus::Registry::new()),
            genesis_digest,
        };
        for (peer, height) in peers {
            client.network.connect(peer.local_addr()).await.unwrap();
            client.announce(peer.peer_id(), *height);
        }
        client
    }

    fn announce(&self, peer_id: PeerId, height: u64) {
        self.peer_heights.write().unwrap().peers.insert(
            peer_id,
            PeerStateSyncInfo {
                genesis_checkpoint_digest: self.genesis_digest,
                on_same_chain_as_us: true,
                height,
                lowest: 0,
            },
        );
    }

    /// Records `peer_id` as having announced `height` after `delay`.
    fn announce_after(
        &self,
        peer_id: PeerId,
        height: u64,
        delay: Duration,
    ) -> tokio::task::JoinHandle<()> {
        let peer_heights = self.peer_heights.clone();
        let genesis_checkpoint_digest = self.genesis_digest;
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            peer_heights.write().unwrap().peers.insert(
                peer_id,
                PeerStateSyncInfo {
                    genesis_checkpoint_digest,
                    on_same_chain_as_us: true,
                    height,
                    lowest: 0,
                },
            );
        })
    }

    /// Makes `peer_id` slow from this node: it answered within `fastest` a few times, but most
    /// requests to it were still running after 25 times that when a hedge won. Its expected
    /// response time is `fastest`, and its slow-response threshold is `fastest` plus 25% or plus
    /// 20 ms, whichever is more.
    fn record_slow_peer_responses(&self, peer_id: PeerId, fastest: Duration) {
        use super::ContentResponseTime::{Answered, LongerThan};

        let mut peer_heights = self.peer_heights.write().unwrap();
        for _ in 0..3 {
            peer_heights.record_content_response_time(peer_id, Answered(fastest));
        }
        for _ in 0..7 {
            peer_heights.record_content_response_time(peer_id, LongerThan(fastest * 25));
        }
        assert!(peer_heights.slow_peer_hedge_delay(&peer_id).is_some());
    }

    /// Records ten answers from `peer_id` that each took `elapsed`, so its expected response time
    /// is `elapsed` and it is not slow from this node.
    fn record_answers(&self, peer_id: PeerId, elapsed: Duration) {
        use super::ContentResponseTime::Answered;

        let mut peer_heights = self.peer_heights.write().unwrap();
        for _ in 0..10 {
            peer_heights.record_content_response_time(peer_id, Answered(elapsed));
        }
    }

    /// Counts the requests to slow peer `peer_id` that come before a slow-peer probe, so that
    /// the next request to it is a probe.
    fn make_next_request_a_probe(&self, peer_id: PeerId) {
        for _ in 1..super::SLOW_PEER_PROBE_INTERVAL {
            assert_eq!(
                self.peer_heights
                    .write()
                    .unwrap()
                    .classify_new_request(&peer_id),
                super::SlowPeerRequest::NotProbe
            );
        }
    }

    /// Downloads `checkpoint`'s contents in hedged mode with `hedge_delay`, with checkpoint
    /// `highest_synced` as the highest synced one, giving up after `limit`. Returns whether the
    /// store has the contents.
    async fn fetch_hedged(
        &self,
        checkpoint: &sui_types::messages_checkpoint::VerifiedCheckpoint,
        hedge_delay: Duration,
        highest_synced: u64,
        limit: Duration,
    ) -> Result<bool, tokio::time::error::Elapsed> {
        let hedge = super::ContentHedge {
            delay: hedge_delay,
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(highest_synced)),
        };
        let fetch = self.content_fetch(checkpoint);
        timeout(
            limit,
            super::get_full_checkpoint_contents(fetch, &self.store, Some(&hedge)),
        )
        .await
    }

    /// Downloads `checkpoint`'s contents one peer at a time. Returns whether the store has them.
    async fn fetch(&self, checkpoint: &sui_types::messages_checkpoint::VerifiedCheckpoint) -> bool {
        let fetch = self.content_fetch(checkpoint);
        super::get_full_checkpoint_contents(fetch, &self.store, None).await
    }

    fn content_fetch<'a>(
        &'a self,
        checkpoint: &'a sui_types::messages_checkpoint::VerifiedCheckpoint,
    ) -> super::ContentFetch<'a> {
        self.content_fetch_with_timeouts(
            checkpoint,
            Duration::from_secs(20),
            Duration::from_secs(20),
        )
    }

    fn content_fetch_with_timeouts<'a>(
        &'a self,
        checkpoint: &'a sui_types::messages_checkpoint::VerifiedCheckpoint,
        timeout: Duration,
        max_timeout: Duration,
    ) -> super::ContentFetch<'a> {
        super::ContentFetch {
            network: &self.network,
            max_timeout,
            largest_expired_timeout: std::sync::Mutex::new(Duration::ZERO),
            too_slow_for_full_contents: std::sync::atomic::AtomicBool::new(false),
            expired_at_max_timeout: std::sync::Mutex::new(HashSet::new()),
            last_counted_timeout: std::sync::Mutex::new(None),
            running: None,
            peer_heights: &self.peer_heights,
            checkpoint,
            use_get_checkpoint_contents_v2: true,
            timeout,
            metrics: &self.metrics,
        }
    }

    /// Whether the store holds every transaction and effects of `contents`.
    fn has_all_transactions(
        &self,
        contents: &sui_types::messages_checkpoint::VerifiedCheckpointContents,
    ) -> bool {
        contents.iter().all(|data| {
            let digest = data.transaction.digest();
            self.store.get_transaction(digest).is_some()
                && self.store.get_transaction_effects(digest).as_ref() == Some(&data.effects)
        })
    }
}

/// When the download of checkpoint 1 starts, only a peer that answers after 30 s has announced
/// it. Another peer announces it 50 ms later. The hedge must go to that peer.
#[tokio::test]
async fn hedged_contents_fetch_asks_peer_that_announced_after_start() {
    use super::metrics::{ContentRequestOutcome, HedgeEvent};

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let fast_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 1), (&fast_peer, 0)],
    )
    .await;
    let announce = client.announce_after(fast_peer.peer_id(), 1, Duration::from_millis(50));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_millis(100),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the hedge to the second peer should finish long before the slow peer answers");
    announce.await.unwrap();

    assert!(fetched);
    assert!(
        client
            .store
            .get_full_checkpoint_contents(Some(1), &checkpoints[1].content_digest)
            .is_some()
    );
    assert_eq!(
        client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        1
    );
    assert_eq!(client.metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);
    // Test peers are not in the client's known-peer set, so they share the `other` label.
    assert_eq!(
        client
            .metrics
            .checkpoint_content_peer_requests("other", ContentRequestOutcome::Success),
        1
    );
    assert_eq!(
        client
            .metrics
            .checkpoint_content_peer_requests("other", ContentRequestOutcome::Cancelled),
        1
    );
}

/// When the download of checkpoint 1 starts, the only peer that has announced it doesn't have
/// its contents. Another peer announces it 300 ms later. The download must move on to that peer
/// instead of giving up and waiting for the retry interval.
#[tokio::test]
async fn hedged_contents_fetch_falls_back_to_peer_that_announced_after_failure() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let empty_peer = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
    let good_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&empty_peer, 1), (&good_peer, 0)],
    )
    .await;
    let announce = client.announce_after(good_peer.peer_id(), 1, Duration::from_millis(300));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_millis(100),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the download should move on to the second peer once it announces the checkpoint");
    announce.await.unwrap();

    assert!(fetched);
    // The second peer is normally reached by a fallback after the first request failed. If the
    // first request is still running when the second peer announces, a hedge reaches it instead.
    assert_eq!(
        client.metrics.checkpoint_content_fallback_requests()
            + client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        1
    );
}

/// When a hedge fails while the request it hedged is still running, the next hedge is due once
/// that request has run for its hedge delay, not a full hedge delay after the failed hedge was
/// sent. The first peer never answers in time. The hedge, after 1 s, goes to a peer without the
/// contents and fails right away. A third peer announces the checkpoint at 1.2 s and gets the next
/// hedge then, instead of at about 2 s.
#[tokio::test]
async fn hedged_contents_fetch_hedges_again_soon_after_a_hedge_fails() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let silent_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let empty_peer = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
    let good_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&silent_peer, 1), (&empty_peer, 1), (&good_peer, 0)],
    )
    .await;
    // The empty peer is expected to take 150 ms and the silent peer, with no recent answers, one
    // local round trip, so the first request goes to the silent peer and the hedge to the empty
    // peer.
    client.record_answers(empty_peer.peer_id(), Duration::from_millis(150));
    let announce = client.announce_after(good_peer.peer_id(), 1, Duration::from_millis(1200));

    let start = std::time::Instant::now();
    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(1),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the good peer should get a hedge and answer");
    let elapsed = start.elapsed();
    announce.await.unwrap();

    assert!(fetched);
    assert!(
        elapsed < Duration::from_millis(1600),
        "the good peer's hedge went out about 1 s after the failed hedge: download took {elapsed:?}"
    );
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Sent), 2);
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);
    assert_eq!(metrics.checkpoint_content_fallback_requests(), 0);
}

/// A response that arrives before the hedge delay ends the download without a hedge.
#[tokio::test]
async fn hedged_contents_fetch_does_not_hedge_a_response_within_the_delay() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 1), (&peer_b, 1)]).await;

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(2),
            0,
            Duration::from_secs(1),
        )
        .await
        .expect("a peer that answers right away should finish the download");

    assert!(fetched);
    assert_eq!(
        client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        0
    );
}

/// Checkpoints more than `CONTENT_HEDGE_WINDOW` past the highest synced checkpoint are not
/// hedged, even when another peer has them, and a slow peer's shortened hedge delay, which
/// can't trigger a hedge there, is not recorded.
#[tokio::test]
async fn hedged_contents_fetch_does_not_hedge_far_from_release_frontier() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(11, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        11,
        Duration::from_secs(30),
    );
    let fast_peer = build_contents_peer(&committee, &checkpoints, &contents, 11, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 10), (&fast_peer, 0)],
    )
    .await;
    // The slow peer's slow-response threshold, 40 ms, is shorter than the hedge delay.
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_millis(20));
    let announce = client.announce_after(fast_peer.peer_id(), 10, Duration::from_millis(20));

    // Checkpoint 10 is 9 past the highest synced checkpoint 1.
    let result = client
        .fetch_hedged(
            &checkpoints[10],
            Duration::from_millis(50),
            1,
            Duration::from_millis(500),
        )
        .await;
    announce.await.unwrap();

    assert!(
        result.is_err(),
        "only the slow peer should be asked for a checkpoint outside the hedge window"
    );
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Sent), 0);
    assert_eq!(
        metrics.checkpoint_content_slow_peer_hedge_delays("other"),
        0
    );
}

/// A request to a peer that is slow from this node is hedged after the peer's slow-response
/// threshold instead of the configured delay. The request is a slow-peer probe, so it is not
/// hedged right away just because its peer is slow. No other peer has the checkpoint when the
/// threshold passes, so the hedge goes out as soon as one announces it.
#[tokio::test]
async fn adaptive_hedge_delay_hedges_slow_peer_early() {
    use super::ContentResponseTime::LongerThan;
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let fast_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 1), (&fast_peer, 0)],
    )
    .await;
    // The slow peer's slow-response threshold is 40 ms.
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_millis(20));
    client.make_next_request_a_probe(slow_peer.peer_id());
    let announce = client.announce_after(fast_peer.peer_id(), 1, Duration::from_millis(100));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the slow peer's request should be hedged long before the 10 s hedge delay");
    announce.await.unwrap();

    assert!(fetched);
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_slow_peer_probes("other"), 1);
    assert_eq!(
        metrics.checkpoint_content_slow_peer_hedge_delays("other"),
        1
    );
    // The hedge was due at 40 ms, before the other peer announced the checkpoint at 100 ms.
    assert_eq!(
        metrics.checkpoint_content_hedges(HedgeEvent::NoCandidate),
        1
    );
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Sent), 1);
    assert_eq!(
        metrics.checkpoint_content_hedges(HedgeEvent::SentAroundSlowPeer),
        0
    );
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);

    // The probe was cancelled when the hedge won, after it had run past the 40 ms threshold, so
    // it adds a slow sample that keeps the peer flagged. The winning hedge adds no sample for
    // the fast peer.
    let peer_heights = client.peer_heights.read().unwrap();
    let slow_samples = &peer_heights.scores[&slow_peer.peer_id()].content_response_times;
    assert_eq!(slow_samples.len(), 11);
    assert!(matches!(
        slow_samples.back(),
        Some((_, LongerThan(ran))) if *ran >= Duration::from_millis(40)
    ));
    assert!(
        peer_heights
            .scores
            .get(&fast_peer.peer_id())
            .is_none_or(|score| score.content_response_times.is_empty())
    );
    assert!(
        peer_heights
            .slow_peer_hedge_delay(&slow_peer.peer_id())
            .is_some()
    );
}

/// A request to a peer that is far away from this node is hedged as soon as a nearby peer
/// announces the checkpoint, long before the hedge delay. Local round trips are all about zero,
/// so the far peer's recent answers make it look far away.
#[tokio::test]
async fn closer_peer_hedge_goes_out_when_a_faster_peer_announces() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let far_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let fast_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&far_peer, 1), (&fast_peer, 0)]).await;
    // The far peer's expected response time is 2 s, and it is not slow.
    client.record_answers(far_peer.peer_id(), Duration::from_secs(2));
    let announce = client.announce_after(fast_peer.peer_id(), 1, Duration::from_millis(50));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the request to the far peer should be hedged long before the 10 s hedge delay");
    announce.await.unwrap();

    assert!(fetched);
    assert_eq!(
        client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        1
    );
    assert_eq!(
        client
            .metrics
            .checkpoint_content_hedges(HedgeEvent::SentToCloserPeer),
        1
    );
    assert_eq!(client.metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);

    // The far peer had the checkpoint when the first request went out, so its announce delay
    // is about zero. The fast peer was first seen at about 50 ms, after its announcement.
    // Test peers are not in the client's known-peer set, so they share the `other` label.
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_peer_announce_delays("other"), 2);
    assert_eq!(
        metrics.checkpoint_content_peer_announce_delays_within("other", 0.005),
        1
    );
    assert_eq!(
        metrics.checkpoint_content_peer_announce_delays_within("other", 0.025),
        1
    );
    assert_eq!(
        metrics.checkpoint_content_peer_announce_delays_within("other", 1.0),
        2
    );
}

/// The first request goes to a peer that isn't slow from this node, even though a slow peer has
/// a lower expected response time.
#[tokio::test]
async fn closer_peer_first_request_avoids_slow_peer() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let healthy_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 1), (&healthy_peer, 1)],
    )
    .await;
    // The slow peer's expected response time is 20 ms, the healthy peer's 60 ms. The slow peer
    // is not expected to finish `CLOSER_PEER_MIN_GAIN` sooner than the healthy peer, so an early
    // hedge can't go to it while the request to the healthy peer is in flight.
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_millis(20));
    client.record_answers(healthy_peer.peer_id(), Duration::from_millis(60));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the first request should go to the healthy peer, which answers right away");

    assert!(fetched);
    assert_eq!(
        client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        0
    );
}

/// A request to a slow peer is hedged as soon as a peer that isn't slow announces the
/// checkpoint: before the slow peer's slow-response threshold, and although that peer is not
/// expected to finish `CLOSER_PEER_MIN_GAIN` sooner.
#[tokio::test]
async fn closer_peer_hedges_around_slow_peer_in_flight() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let healthy_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 1), (&healthy_peer, 0)],
    )
    .await;
    // The slow peer's expected response time is 2 s and its slow-response threshold 2.5 s. The
    // healthy peer is expected to take 2 s too, so when it announces at 50 ms, it is not
    // expected to finish sooner than the request in flight.
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_secs(2));
    client.record_answers(healthy_peer.peer_id(), Duration::from_secs(2));
    let announce = client.announce_after(healthy_peer.peer_id(), 1, Duration::from_millis(50));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the request to the slow peer should be hedged long before its 2.5 s threshold");
    announce.await.unwrap();

    assert!(fetched);
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Sent), 1);
    assert_eq!(
        metrics.checkpoint_content_hedges(HedgeEvent::SentAroundSlowPeer),
        1
    );
    assert_eq!(
        metrics.checkpoint_content_hedges(HedgeEvent::SentToCloserPeer),
        0
    );
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);
    assert_eq!(metrics.checkpoint_content_slow_peer_probes("other"), 0);
}

/// A slow-peer probe is not hedged right away just because its peer is slow: the fourth request
/// to a slow peer runs until the peer's slow-response threshold, although a peer that isn't slow
/// announces the checkpoint long before. The probe's cancellation after the threshold adds a
/// sample that keeps the peer flagged.
#[tokio::test]
async fn closer_peer_does_not_hedge_around_slow_peer_probe() {
    use super::ContentResponseTime::LongerThan;
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let healthy_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 1), (&healthy_peer, 0)],
    )
    .await;
    // The slow peer's expected response time is 200 ms and its slow-response threshold 250 ms.
    // The healthy peer is expected to take 200 ms too, so it is not expected to finish sooner than
    // the request in flight.
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_millis(200));
    client.record_answers(healthy_peer.peer_id(), Duration::from_millis(200));
    client.make_next_request_a_probe(slow_peer.peer_id());
    let announce = client.announce_after(healthy_peer.peer_id(), 1, Duration::from_millis(50));

    let start = std::time::Instant::now();
    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the probe should be hedged at the slow peer's 250 ms threshold");
    let elapsed = start.elapsed();
    announce.await.unwrap();

    assert!(fetched);
    assert!(
        elapsed >= Duration::from_millis(250),
        "the probe was hedged after {elapsed:?}, before the slow peer's threshold"
    );
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_slow_peer_probes("other"), 1);
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Sent), 1);
    assert_eq!(
        metrics.checkpoint_content_hedges(HedgeEvent::SentAroundSlowPeer),
        0
    );
    assert_eq!(
        metrics.checkpoint_content_hedges(HedgeEvent::SentToCloserPeer),
        0
    );
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);
    let peer_heights = client.peer_heights.read().unwrap();
    let slow_samples = &peer_heights.scores[&slow_peer.peer_id()].content_response_times;
    assert_eq!(slow_samples.len(), 11);
    assert!(matches!(
        slow_samples.back(),
        Some((_, LongerThan(ran))) if *ran >= Duration::from_millis(250)
    ));
}

/// While a peer is slow from this node, the answer to a request to it that is not a slow-peer
/// probe is not kept as a response-time sample. Such requests are hedged right away once a peer
/// that isn't slow has the checkpoint, so only their fast answers would be kept. Here the slow
/// peer is the only one with the checkpoint, so it answers.
#[tokio::test]
async fn slow_peer_answer_to_non_probe_is_not_sampled() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&slow_peer, 1)]).await;
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_millis(20));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the slow peer should answer");

    assert!(fetched);
    assert_eq!(
        client.metrics.checkpoint_content_slow_peer_probes("other"),
        0
    );
    let peer_heights = client.peer_heights.read().unwrap();
    assert_eq!(
        peer_heights.scores[&slow_peer.peer_id()]
            .content_response_times
            .len(),
        10
    );
}

/// While a peer is slow from this node, a request to it that is not a slow-peer probe and is
/// cancelled after the peer's slow-response threshold is not kept as a sample either: only probes
/// decide whether the peer is still slow. The slow peer's threshold is 40 ms, and the hedge that
/// cancels its request can't go out before another peer announces the checkpoint at 100 ms.
#[tokio::test]
async fn slow_peer_cancelled_non_probe_is_not_sampled() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(30),
    );
    let fast_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_peer, 1), (&fast_peer, 0)],
    )
    .await;
    client.record_slow_peer_responses(slow_peer.peer_id(), Duration::from_millis(20));
    let announce = client.announce_after(fast_peer.peer_id(), 1, Duration::from_millis(100));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the slow peer's request should be hedged once the fast peer announces");
    announce.await.unwrap();

    assert!(fetched);
    let metrics = &client.metrics;
    assert_eq!(metrics.checkpoint_content_slow_peer_probes("other"), 0);
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Sent), 1);
    assert_eq!(metrics.checkpoint_content_hedges(HedgeEvent::Won), 1);
    let peer_heights = client.peer_heights.read().unwrap();
    assert_eq!(
        peer_heights.scores[&slow_peer.peer_id()]
            .content_response_times
            .len(),
        10
    );
}

/// A download has at most two requests in flight: the first request and one hedge. Neither the
/// hedge delay, which keeps passing while every request is still running, nor a peer that
/// announces the checkpoint after the hedge went out and is expected to answer much sooner gets
/// a third request out.
#[tokio::test]
async fn hedged_contents_fetch_keeps_at_most_two_requests_in_flight() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let silent = || {
        build_contents_peer(
            &committee,
            &checkpoints,
            &contents,
            2,
            Duration::from_secs(30),
        )
    };
    let (peer_a, peer_b, peer_c) = (silent(), silent(), silent());
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&peer_a, 1), (&peer_b, 1), (&peer_c, 0)],
    )
    .await;
    // A and B are each expected to take 2 s, so neither gets an early hedge for the other; B gets
    // the hedge after the 50 ms hedge delay. C, with no recent answers, is expected to take one
    // local round trip.
    client.record_answers(peer_a.peer_id(), Duration::from_secs(2));
    client.record_answers(peer_b.peer_id(), Duration::from_secs(2));
    let announce = client.announce_after(peer_c.peer_id(), 1, Duration::from_millis(150));

    let result = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_millis(50),
            0,
            Duration::from_millis(500),
        )
        .await;
    announce.await.unwrap();

    assert!(result.is_err(), "no peer answers within the limit");
    assert_eq!(
        client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        1
    );
}

/// Near the release frontier, the first request goes to the peer with the lowest expected
/// response time. The other two peers never answer and are expected to be at least 100 ms slower,
/// so a first request to either of them would get an early hedge to the soonest peer.
#[tokio::test]
async fn closer_peer_first_request_goes_to_the_soonest_peer() {
    use super::metrics::HedgeEvent;

    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let silent = || {
        build_contents_peer(
            &committee,
            &checkpoints,
            &contents,
            2,
            Duration::from_secs(30),
        )
    };
    let (peer_300, peer_200) = (silent(), silent());
    let peer_100 = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&peer_300, 1), (&peer_100, 1), (&peer_200, 1)],
    )
    .await;
    client.record_answers(peer_300.peer_id(), Duration::from_millis(300));
    client.record_answers(peer_100.peer_id(), Duration::from_millis(100));
    client.record_answers(peer_200.peer_id(), Duration::from_millis(200));

    let fetched = client
        .fetch_hedged(
            &checkpoints[1],
            Duration::from_secs(10),
            0,
            Duration::from_secs(5),
        )
        .await
        .expect("the soonest peer should answer right away");

    assert!(fetched);
    assert_eq!(
        client.metrics.checkpoint_content_hedges(HedgeEvent::Sent),
        0
    );
}

#[test]
fn test_worth_hedging_early() {
    use super::{CLOSER_PEER_MIN_GAIN, worth_hedging_early};
    use std::time::Instant;

    let ms = Duration::from_millis;
    let start = Instant::now();
    // The request in flight was just sent to a peer expected to answer in 500 ms.
    let in_flight_expected = ms(500);
    let threshold = in_flight_expected - CLOSER_PEER_MIN_GAIN;

    // A peer expected to finish exactly the minimum gain sooner is worth it; one expected to
    // finish 1 ms later is not.
    assert!(worth_hedging_early(
        start,
        start,
        in_flight_expected,
        threshold
    ));
    assert!(!worth_hedging_early(
        start,
        start,
        in_flight_expected,
        threshold + ms(1)
    ));

    // The time the request in flight has already run counts: 300 ms in, it is expected to
    // finish in 200 ms.
    let now = start + ms(300);
    let remaining_threshold = ms(200) - CLOSER_PEER_MIN_GAIN;
    assert!(worth_hedging_early(
        now,
        start,
        in_flight_expected,
        remaining_threshold
    ));
    assert!(!worth_hedging_early(
        now,
        start,
        in_flight_expected,
        remaining_threshold + ms(1)
    ));

    // A request that has run past its expected finish is not worth hedging early, even to a peer
    // expected to answer right away.
    assert!(!worth_hedging_early(
        start + ms(600),
        start,
        in_flight_expected,
        Duration::ZERO
    ));
}

#[test]
fn test_content_hedge_window() {
    use super::{CONTENT_HEDGE_WINDOW, ContentHedge};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    let hedge = ContentHedge {
        delay: Duration::from_millis(100),
        highest_synced: Arc::new(AtomicU64::new(100)),
    };
    assert!(hedge.covers(101));
    assert!(hedge.covers(100 + CONTENT_HEDGE_WINDOW));
    assert!(!hedge.covers(100 + CONTENT_HEDGE_WINDOW + 1));

    // The window end saturates instead of overflowing.
    hedge.highest_synced.store(u64::MAX - 3, Ordering::Relaxed);
    assert!(hedge.covers(u64::MAX));
}

#[test]
fn test_peer_score_slow_peer_hedge_delay() {
    use super::ContentResponseTime::{Answered, LongerThan};
    use super::PeerScore;

    let ms = Duration::from_millis;
    let mut score = PeerScore::new(Duration::from_secs(60), 0.3);
    assert_eq!(score.slow_peer_hedge_delay(), None);

    // The fastest response is 100 ms, so responses over 125 ms are slow. 3 of 9 are slow, but 9
    // samples are too few to tell.
    for _ in 0..6 {
        score.record_content_response_time(Answered(ms(100)));
    }
    for _ in 0..3 {
        score.record_content_response_time(LongerThan(ms(300)));
    }
    assert_eq!(score.slow_peer_hedge_delay(), None);

    // A response of exactly the threshold is not slow: 3 of 10 slow is over a quarter.
    score.record_content_response_time(Answered(ms(125)));
    assert_eq!(score.slow_peer_hedge_delay(), Some(ms(125)));

    // Two more fast responses: 3 of 12 slow is exactly a quarter, still slow.
    for _ in 0..2 {
        score.record_content_response_time(Answered(ms(100)));
    }
    assert_eq!(score.slow_peer_hedge_delay(), Some(ms(125)));

    // 3 of 13 is under a quarter.
    score.record_content_response_time(Answered(ms(110)));
    assert_eq!(score.slow_peer_hedge_delay(), None);

    // Only the 20 most recent samples count: 17 slow and 3 fast ones make the peer slow, and 20
    // fast ones after that make it not slow again.
    for _ in 0..17 {
        score.record_content_response_time(LongerThan(ms(300)));
    }
    for _ in 0..3 {
        score.record_content_response_time(Answered(ms(100)));
    }
    assert_eq!(score.slow_peer_hedge_delay(), Some(ms(125)));
    for _ in 0..20 {
        score.record_content_response_time(Answered(ms(100)));
    }
    assert_eq!(score.slow_peer_hedge_delay(), None);

    // For a nearby peer, the threshold is at least 20 ms over the fastest response.
    let mut nearby = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..7 {
        nearby.record_content_response_time(Answered(ms(40)));
    }
    for _ in 0..3 {
        nearby.record_content_response_time(LongerThan(ms(100)));
    }
    assert_eq!(nearby.slow_peer_hedge_delay(), Some(ms(60)));

    // A request cancelled before the threshold might have been answered in time, so it counts
    // neither way. Such a sample is only stored while the peer has no threshold yet. Here 5 are
    // stored first; with 7 fast and 3 slow answers after them, 3 of the 10 samples that count are
    // slow. Counting the 5 as fast would make it 3 of 15, which is not slow.
    let mut early = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..5 {
        early.record_content_response_time(LongerThan(ms(110)));
    }
    for _ in 0..7 {
        early.record_content_response_time(Answered(ms(100)));
    }
    for _ in 0..3 {
        early.record_content_response_time(LongerThan(ms(300)));
    }
    assert_eq!(early.content_response_times.len(), 15);
    assert_eq!(early.slow_peer_hedge_delay(), Some(ms(125)));

    // Counting such samples as slow would make 5 of 15 slow here.
    let mut early = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..5 {
        early.record_content_response_time(LongerThan(ms(110)));
    }
    for _ in 0..10 {
        early.record_content_response_time(Answered(ms(100)));
    }
    assert_eq!(early.content_response_times.len(), 15);
    assert_eq!(early.slow_peer_hedge_delay(), None);
}

/// A request cancelled before the peer's slow-response threshold, which can't count either way,
/// is not stored, so it doesn't push out samples that count. Without a threshold yet, it is
/// stored.
#[test]
fn test_peer_score_drops_samples_cancelled_before_threshold() {
    use super::ContentResponseTime::{Answered, LongerThan};
    use super::PeerScore;

    let ms = Duration::from_millis;

    // No answers yet, so no threshold to compare against: the sample is kept.
    let mut score = PeerScore::new(Duration::from_secs(60), 0.3);
    score.record_content_response_time(LongerThan(ms(50)));
    assert_eq!(score.content_response_times.len(), 1);

    // 7 slow and 3 fast samples: slow, with a 125 ms threshold.
    let mut score = PeerScore::new(Duration::from_secs(60), 0.3);
    for _ in 0..7 {
        score.record_content_response_time(LongerThan(ms(300)));
    }
    for _ in 0..3 {
        score.record_content_response_time(Answered(ms(100)));
    }
    assert_eq!(score.slow_peer_hedge_delay(), Some(ms(125)));

    // Twenty requests cancelled before the threshold take no slots, so the peer stays slow.
    for _ in 0..20 {
        score.record_content_response_time(LongerThan(ms(110)));
    }
    assert_eq!(score.content_response_times.len(), 10);
    assert_eq!(score.slow_peer_hedge_delay(), Some(ms(125)));

    // A request cancelled at the threshold is slow and is kept.
    score.record_content_response_time(LongerThan(ms(125)));
    assert_eq!(score.content_response_times.len(), 11);
}

/// While a peer is slow, every fourth request that is not a hedge is a slow-peer probe.
/// Requests sent while it isn't slow are not counted.
#[test]
fn test_peer_score_slow_peer_probe_interval() {
    use super::ContentResponseTime::{Answered, LongerThan};
    use super::SlowPeerRequest::{NotProbe, PeerNotSlow, Probe};
    use super::{PeerScore, SLOW_PEER_PROBE_INTERVAL};

    let ms = Duration::from_millis;
    let mut score = PeerScore::new(Duration::from_secs(60), 0.3);
    assert_eq!(SLOW_PEER_PROBE_INTERVAL, 4);

    // Not slow: no probes, and nothing counted.
    for _ in 0..10 {
        assert_eq!(score.classify_new_request(), PeerNotSlow);
    }
    assert_eq!(score.requests_since_probe, 0);

    for _ in 0..7 {
        score.record_content_response_time(LongerThan(ms(300)));
    }
    for _ in 0..3 {
        score.record_content_response_time(Answered(ms(100)));
    }
    assert!(score.slow_peer_hedge_delay().is_some());
    let requests: Vec<_> = (0..8).map(|_| score.classify_new_request()).collect();
    assert_eq!(
        requests,
        [
            NotProbe, NotProbe, NotProbe, Probe, NotProbe, NotProbe, NotProbe, Probe
        ]
    );
}

/// Simulates `requests` contents requests to a peer that starts out slow from this node, with
/// hedging to a closer peer and adaptive hedge delays, and returns whether the peer is slow
/// after each. A share `slow_share` of the peer's responses would take 500 ms, and the rest
/// take 175 ms, which sets its slow-response threshold to about 219 ms. A peer that isn't slow
/// has the checkpoint shortly after each request goes out and answers in 175 ms. Each outcome is
/// what `ContentFetch::hedged` would see, and is recorded as it would record it.
fn simulate_slow_peer_with_closer_peer_hedging(
    slow_share: f64,
    requests: usize,
    seed: u64,
) -> Vec<bool> {
    use super::ContentResponseTime::{Answered, LongerThan};
    use super::PeerScore;
    use super::SlowPeerRequest::{NotProbe, PeerNotSlow, Probe};
    use rand::{Rng, SeedableRng};

    let ms = Duration::from_millis;
    let mut score = PeerScore::new(Duration::from_secs(3600), 0.3);
    for _ in 0..7 {
        score.record_content_response_time(LongerThan(ms(400)));
    }
    for _ in 0..3 {
        score.record_content_response_time(Answered(ms(175)));
    }
    assert!(score.slow_peer_hedge_delay().is_some());

    let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
    (0..requests)
        .map(|_| {
            let request = score.classify_new_request();
            let outcome = match (request, rng.gen_bool(slow_share)) {
                // Answers before any hedge does.
                (_, false) => Answered(ms(175)),
                // Hedged after the 205 ms hedge delay, and cancelled when the hedge answers.
                (PeerNotSlow, true) => LongerThan(ms(380)),
                // Hedged after the peer's threshold, and cancelled when the hedge answers.
                (Probe, true) => LongerThan(ms(394)),
                // Hedged right away, and cancelled when the hedge answers, before the threshold.
                (NotProbe, true) => LongerThan(ms(200)),
            };
            if request.records_response_time() {
                score.record_content_response_time(outcome);
            }
            score.slow_peer_hedge_delay().is_some()
        })
        .collect()
}

/// A peer that is slow about half the time stays slow under hedging to a closer peer, over many
/// times the 20 samples that decide it. If its fast answers to requests that are not probes were
/// recorded, they would outweigh its slow responses, which are cut short before they count, and
/// the peer would keep switching between slow and not slow: about 250 times in 5000 requests.
/// With 20 samples, a run of fast probes can still bring the slow share under a quarter now and
/// then, a few times in 5000 requests; every outcome is recorded again then, so the peer is slow
/// again within a few requests.
#[test]
fn test_slow_peer_stays_slow_with_closer_peer_hedging() {
    let stopped_being_slow: usize = (0..10)
        .map(|seed| {
            simulate_slow_peer_with_closer_peer_hedging(0.5, 5_000, seed)
                .windows(2)
                .filter(|pair| pair[0] && !pair[1])
                .count()
        })
        .sum();
    assert!(
        stopped_being_slow <= 150,
        "the peer stopped being slow {stopped_being_slow} times in 10 runs of 5000 requests"
    );
}

/// A peer that is slow only a tenth of the time stops being slow under hedging to a closer
/// peer, through its probes.
#[test]
fn test_mostly_fast_peer_stops_being_slow_with_closer_peer_hedging() {
    for seed in 0..10 {
        let first_not_slow = simulate_slow_peer_with_closer_peer_hedging(0.1, 1_000, seed)
            .iter()
            .position(|slow| !*slow);
        assert!(
            first_not_slow.is_some_and(|request| request < 400),
            "seed {seed}: the peer was still slow after 400 requests"
        );
    }
}

#[test]
fn test_peer_score_cancelled_samples_never_raise_throughput() {
    use super::PeerScore;

    let mut score = PeerScore::new(Duration::from_secs(60), 0.3);

    // Without an estimate, a cancelled request says nothing usable and is dropped.
    score.record_cancelled(100_000, Duration::from_millis(400));
    assert!(score.effective_throughput().is_none());

    for _ in 0..7 {
        score.record_success(100_000, Duration::from_secs(1));
    }
    let estimate = score.effective_throughput().unwrap();
    assert!((estimate - 100_000.0).abs() < 0.01);

    // A request cancelled sooner than this peer usually answers would imply a higher
    // throughput. It is only an upper bound, so it must not raise the estimate.
    score.record_cancelled(100_000, Duration::from_millis(400));
    assert!((score.effective_throughput().unwrap() - estimate).abs() < 0.01);

    // A request that ran longer than this peer usually takes lowers the estimate.
    score.record_cancelled(100_000, Duration::from_secs(4));
    assert!(score.effective_throughput().unwrap() < estimate);

    // Cancelled requests count as neither successes nor failures: 3 failures out of 10
    // samples is still a 30% failure rate.
    for _ in 0..3 {
        score.record_failure();
    }
    score.record_cancelled(100_000, Duration::from_secs(10));
    assert!(score.is_failing());
}

/// Serves state sync like `Server`. With `scramble_pages`, it reverses the order of the
/// transactions in each `GetCheckpointTransactions` response.
struct PaginatedTestServer<S> {
    inner: super::server::Server<S>,
    scramble_pages: bool,
}

#[anemo::async_trait]
impl<S> StateSync for PaginatedTestServer<S>
where
    S: WriteStore + Send + Sync + 'static,
{
    async fn push_checkpoint_summary(
        &self,
        request: Request<sui_types::messages_checkpoint::CertifiedCheckpointSummary>,
    ) -> Result<anemo::Response<()>, anemo::rpc::Status> {
        self.inner.push_checkpoint_summary(request).await
    }

    async fn get_checkpoint_summary(
        &self,
        request: Request<GetCheckpointSummaryRequest>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::CertifiedCheckpointSummary>>,
        anemo::rpc::Status,
    > {
        self.inner.get_checkpoint_summary(request).await
    }

    async fn get_checkpoint_availability(
        &self,
        request: Request<()>,
    ) -> Result<anemo::Response<super::GetCheckpointAvailabilityResponse>, anemo::rpc::Status> {
        self.inner.get_checkpoint_availability(request).await
    }

    async fn get_checkpoint_contents(
        &self,
        request: Request<sui_types::digests::CheckpointContentsDigest>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::FullCheckpointContents>>,
        anemo::rpc::Status,
    > {
        self.inner.get_checkpoint_contents(request).await
    }

    async fn get_checkpoint_contents_v2(
        &self,
        request: Request<sui_types::digests::CheckpointContentsDigest>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::VersionedFullCheckpointContents>>,
        anemo::rpc::Status,
    > {
        self.inner.get_checkpoint_contents_v2(request).await
    }

    async fn get_checkpoint_contents_digests(
        &self,
        request: Request<sui_types::messages_checkpoint::CheckpointSequenceNumber>,
    ) -> Result<
        anemo::Response<Option<sui_types::messages_checkpoint::CheckpointContents>>,
        anemo::rpc::Status,
    > {
        self.inner.get_checkpoint_contents_digests(request).await
    }

    async fn get_checkpoint_transactions(
        &self,
        request: Request<super::GetCheckpointTransactionsRequest>,
    ) -> Result<
        anemo::Response<Option<Vec<sui_types::base_types::ExecutionData>>>,
        anemo::rpc::Status,
    > {
        let mut response = self.inner.get_checkpoint_transactions(request).await?;
        if self.scramble_pages
            && let Some(page) = response.inner_mut()
        {
            page.reverse();
        }
        Ok(response)
    }
}

/// Builds a peer whose store holds all of `checkpoints` with their contents. It refuses full
/// contents larger than `max_full_contents_response_size` and answers
/// `GetCheckpointTransactions` within `checkpoint_transactions_response_budget`.
fn build_paginated_peer(
    committee: &CommitteeFixture,
    checkpoints: &[sui_types::messages_checkpoint::VerifiedCheckpoint],
    contents: &[sui_types::messages_checkpoint::VerifiedCheckpointContents],
    max_full_contents_response_size: usize,
    checkpoint_transactions_response_budget: usize,
    scramble_pages: bool,
) -> anemo::Network {
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    for (checkpoint, checkpoint_contents) in checkpoints.iter().zip_debug_eq(contents).skip(1) {
        store.insert_checkpoint(checkpoint).unwrap();
        store
            .insert_checkpoint_contents(checkpoint, checkpoint_contents.clone())
            .unwrap();
        store.update_highest_synced_checkpoint(checkpoint).unwrap();
    }
    let (_state_sync, mut server) = Builder::new().store(store).build_internal();
    server.max_full_contents_response_size = max_full_contents_response_size;
    server.checkpoint_transactions_response_budget = checkpoint_transactions_response_budget;
    let router =
        anemo::Router::new().add_rpc_service(super::StateSyncServer::new(PaginatedTestServer {
            inner: server,
            scramble_pages,
        }));
    build_network(|r| r.merge(router))
}

/// A peer refuses full contents, so the download falls back to pages of one transaction each.
/// The client stores the contents and every transaction and effects, but no full contents.
#[tokio::test]
async fn paginated_download_after_full_contents_refused() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;

    assert!(client.fetch(&checkpoints[1]).await);

    assert!(
        client
            .store
            .get_checkpoint_contents_by_digest(&checkpoints[1].content_digest)
            .is_some()
    );
    assert!(client.has_all_transactions(&contents[1]));
    assert!(!client.store.inner().has_full_checkpoint_contents(1));
}

/// A peer that sends full contents is not asked for pages.
#[tokio::test]
async fn full_contents_download_does_not_paginate() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let peer = build_paginated_peer(&committee, &checkpoints, &contents, usize::MAX, 1, false);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;

    assert!(client.fetch(&checkpoints[1]).await);

    assert!(client.store.inner().has_full_checkpoint_contents(1));
}

/// A page whose transactions do not match the checkpoint contents is rejected before anything
/// is stored. A later download from an honest peer succeeds.
#[tokio::test]
async fn paginated_download_rejects_mismatched_page() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let bad_peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, usize::MAX, true);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&bad_peer, 1)]).await;

    assert!(!client.fetch(&checkpoints[1]).await);
    assert!(
        client
            .store
            .get_checkpoint_contents_by_digest(&checkpoints[1].content_digest)
            .is_none()
    );
    assert!(contents[1].iter().all(|data| {
        client
            .store
            .get_transaction(data.transaction.digest())
            .is_none()
    }));

    let good_peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, usize::MAX, false);
    client
        .network
        .connect(good_peer.local_addr())
        .await
        .unwrap();
    client
        .peer_heights
        .write()
        .unwrap()
        .peers
        .remove(&bad_peer.peer_id());
    client.announce(good_peer.peer_id(), 1);

    assert!(client.fetch(&checkpoints[1]).await);
    assert!(client.has_all_transactions(&contents[1]));
}

/// The server fills each page up to its byte budget, always returns at least one transaction,
/// and rejects invalid ranges.
#[tokio::test]
async fn checkpoint_transactions_server_pages() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().to_owned(),
    );
    store.insert_checkpoint(&checkpoints[1]).unwrap();
    store
        .insert_checkpoint_contents(&checkpoints[1], contents[1].clone())
        .unwrap();
    let (_state_sync, mut server) = Builder::new().store(store).build_internal();
    let request = |start, end| {
        Request::new(super::GetCheckpointTransactionsRequest {
            sequence_number: 1,
            start,
            end,
        })
    };
    let expected: Vec<_> = contents[1]
        .iter()
        .map(|data| data.clone().into_inner())
        .collect();

    let page = server
        .get_checkpoint_transactions(request(1, 5))
        .await
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(page, expected[1..]);

    server.checkpoint_transactions_response_budget = 1;
    let page = server
        .get_checkpoint_transactions(request(2, 5))
        .await
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(page, expected[2..3]);

    for (start, end) in [(3, 3), (4, 2), (0, 6)] {
        let status = server
            .get_checkpoint_transactions(request(start, end))
            .await
            .unwrap_err();
        assert_eq!(
            status.status(),
            anemo::types::response::StatusCode::BadRequest
        );
    }

    let missing = server
        .get_checkpoint_transactions(Request::new(super::GetCheckpointTransactionsRequest {
            sequence_number: 2,
            start: 0,
            end: 1,
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(missing.is_none());

    server.max_full_contents_response_size = 1;
    assert!(
        server
            .get_checkpoint_contents_v2(Request::new(checkpoints[1].content_digest))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn paginated_checkpoints_exceeding_transaction_budget_keep_syncing() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(3, None, 4);
    let source = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().clone(),
    );
    let config = StateSyncConfig {
        checkpoint_content_download_tx_concurrency: Some(1),
        ..Default::default()
    };
    let (builder, router) = Builder::new().store(store.clone()).config(config).build();
    let network = build_network(|r| r.merge(router));
    let handle = builder.start(network.clone());
    let mut synced = handle.subscribe_to_synced_checkpoints();
    network.connect(source.local_addr()).await.unwrap();

    for checkpoint in checkpoints.iter().skip(1) {
        let actual = timeout(Duration::from_secs(10), synced.recv())
            .await
            .expect("checkpoints exceeding the transaction budget must keep syncing")
            .unwrap();
        assert_eq!(actual.digest(), checkpoint.digest());
        assert!(
            !store
                .inner()
                .has_full_checkpoint_contents(checkpoint.sequence_number)
        );
        store
            .get_full_checkpoint_contents(
                Some(checkpoint.sequence_number),
                &checkpoint.content_digest,
            )
            .unwrap()
            .verify_digests(checkpoint.content_digest)
            .unwrap();
    }
    assert_eq!(
        store.get_highest_synced_checkpoint().unwrap().digest(),
        checkpoints[2].digest()
    );
}

/// Both peers answer after 3 s and the first request times out after 2 s. The timed-out
/// request doubles the timeout of the next one to 4 s, so the second peer's answer arrives in
/// time.
#[tokio::test]
async fn contents_request_timeout_doubles_after_failed_request() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(3);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 1), (&peer_b, 1)]).await;

    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(2),
        Duration::from_secs(20),
    );
    assert!(super::get_full_checkpoint_contents(fetch, &client.store, None).await);

    let requests = |outcome: super::metrics::ContentRequestOutcome| {
        client
            .metrics
            .checkpoint_content_peer_requests("other", outcome)
    };
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Failure), 1);
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Success), 1);
}

/// The test above runs here in hedged mode, with a hedge delay longer than the test. The first
/// request times out after 2 s, so the request to the other peer gets 4 s and succeeds.
#[tokio::test]
async fn hedged_contents_request_timeout_doubles_after_failed_request() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(3);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 1), (&peer_b, 1)]).await;
    let hedge = super::ContentHedge {
        delay: Duration::from_secs(30),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };

    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(2),
        Duration::from_secs(20),
    );
    let fetched = timeout(
        Duration::from_secs(30),
        super::get_full_checkpoint_contents(fetch, &client.store, Some(&hedge)),
    )
    .await
    .expect("the second request should succeed");
    assert!(fetched);

    let requests = |outcome: super::metrics::ContentRequestOutcome| {
        client
            .metrics
            .checkpoint_content_peer_requests("other", outcome)
    };
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Failure), 1);
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Success), 1);
    assert_eq!(
        client
            .metrics
            .checkpoint_content_hedges(super::metrics::HedgeEvent::Sent),
        0
    );
}

/// As above, but the maximum timeout of 2 s caps the second request's timeout below the
/// peers' 3 s delay. Both requests time out and the client falls back to the paginated
/// download, which the peers answer without delay.
#[tokio::test]
async fn contents_request_timeout_stops_at_max_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(3);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 1), (&peer_b, 1)]).await;

    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(2),
        Duration::from_secs(2),
    );
    assert!(super::get_full_checkpoint_contents(fetch, &client.store, None).await);

    let requests = |outcome: super::metrics::ContentRequestOutcome| {
        client
            .metrics
            .checkpoint_content_peer_requests("other", outcome)
    };
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Failure), 2);
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Success), 0);
    assert!(
        client
            .store
            .get_full_checkpoint_contents(Some(1), &checkpoints[1].content_digest)
            .is_some()
    );
}

fn test_congestion(initial: usize) -> super::ContentCongestion {
    super::ContentCongestion::new(initial, 2, 100, super::metrics::Metrics::disabled())
}

fn succeed(congestion: &super::ContentCongestion) {
    congestion.on_success(congestion.mark(100), 100, true);
}

fn test_running_downloads(limit: usize) -> std::sync::Arc<super::RunningDownloads> {
    std::sync::Arc::new(super::RunningDownloads::new(
        0,
        test_congestion(limit),
        super::metrics::Metrics::disabled(),
    ))
}

/// A download that finishes stops counting against the running limits and wakes the scheduler,
/// even while an earlier download is still running.
#[tokio::test]
async fn running_downloads_free_slot_when_download_finishes_out_of_order() {
    let running = test_running_downloads(16);
    let (first_done, first) = tokio::sync::oneshot::channel::<()>();
    let (second_done, second) = tokio::sync::oneshot::channel::<()>();
    let mut downloads = FuturesOrdered::new();
    running.reserve_transactions(10);
    downloads.push_back(running.track(1, 10, Duration::ZERO, first));
    running.reserve_transactions(20);
    downloads.push_back(running.track(2, 20, Duration::ZERO, second));
    assert_eq!(running.count(), 2);
    assert_eq!(running.tx_count(), 30);

    second_done.send(()).unwrap();
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = downloads.next() => panic!("the first download has not finished"),
            () = running.finished.notified() => {}
        }
    })
    .await
    .expect("the second download should finish");
    assert_eq!(running.count(), 1);
    assert_eq!(running.tx_count(), 10);

    first_done.send(()).unwrap();
    assert!(downloads.next().await.unwrap().is_ok());
    assert!(downloads.next().await.unwrap().is_ok());
    assert_eq!(running.count(), 0);
    assert_eq!(running.tx_count(), 0);
}

/// A peer without the contents answers at once. That failure does not escalate the timeout,
/// while a request that runs until its timeout does.
#[tokio::test]
async fn contents_request_timeout_escalates_only_after_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let empty_peer = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(3),
    );
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&empty_peer, 1), (&slow_peer, 1)],
    )
    .await;
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(1),
        Duration::from_secs(20),
    );
    let peer = |id: PeerId| {
        fetch
            .candidates()
            .find(|peer| peer.inner().peer_id() == id)
            .unwrap()
    };

    let response = fetch
        .request(peer(empty_peer.peer_id()), super::ContentRequestKind::First)
        .await;
    assert!(!response.timed_out);
    assert!(fetch.record_response(response).is_none());
    assert_eq!(
        *fetch.largest_expired_timeout.lock().unwrap(),
        Duration::ZERO
    );

    let response = fetch
        .request(
            peer(slow_peer.peer_id()),
            super::ContentRequestKind::Fallback,
        )
        .await;
    assert!(response.timed_out);
    assert_eq!(response.timeout, Duration::from_secs(1));
    assert!(fetch.record_response(response).is_none());
    assert_eq!(
        *fetch.largest_expired_timeout.lock().unwrap(),
        Duration::from_secs(1)
    );
}

/// The peer answers for checkpoint 1's contents after 5 s and for the others at once. Content
/// timeouts of 30 s keep the stalled request on the full-contents path. The
/// transaction limit allows two running downloads. Downloads of checkpoints 2 to 5 finish and free
/// their slots while checkpoint 1 is still downloading, and checkpoints are still released in
/// order.
#[tokio::test]
async fn finished_downloads_free_slots_behind_stalled_download() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(6, None, 4);
    let source = build_delayed_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        6,
        Duration::from_secs(5),
        Some(checkpoints[1].content_digest),
        None,
    );
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().clone(),
    );
    let config = StateSyncConfig {
        checkpoint_content_download_tx_concurrency: Some(8),
        checkpoint_content_timeout_min_ms: Some(30_000),
        checkpoint_content_timeout_max_ms: Some(60_000),
        ..Default::default()
    };
    let (builder, router) = Builder::new().store(store.clone()).config(config).build();
    let network = build_network(|r| r.merge(router));
    let handle = builder.start(network.clone());
    let mut synced = handle.subscribe_to_synced_checkpoints();
    network.connect(source.local_addr()).await.unwrap();

    timeout(Duration::from_secs(4), async {
        while !checkpoints[2..].iter().all(|checkpoint| {
            store
                .get_checkpoint_contents_by_digest(&checkpoint.content_digest)
                .is_some()
        }) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("checkpoints 2 to 5 should download while checkpoint 1 is stalled");
    assert_eq!(
        store
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number,
        0
    );

    for checkpoint in checkpoints.iter().skip(1) {
        let actual = timeout(Duration::from_secs(20), synced.recv())
            .await
            .expect("checkpoints should sync once checkpoint 1 arrives")
            .unwrap();
        assert_eq!(actual.digest(), checkpoint.digest());
    }
}

#[test]
fn content_congestion_grows_halves_and_respects_bounds() {
    let congestion = super::ContentCongestion::new(4, 2, 12, super::metrics::Metrics::disabled());

    // The limit does not grow while it does not keep downloads from starting.
    succeed(&congestion);
    assert_eq!(congestion.limit(), 4);
    congestion.set_limiting(true);

    // In slow start, each success adds one.
    for _ in 0..4 {
        succeed(&congestion);
    }
    assert_eq!(congestion.limit(), 8);

    // One timeout does not halve the limit or end slow start.
    congestion.on_timeout(congestion.mark(100), 8);
    assert_eq!(congestion.limit(), 8);
    succeed(&congestion);
    assert_eq!(congestion.limit(), 9);

    // Two timeouts under a quarter of the requests finished since they were sent do not either.
    let mark = congestion.mark(100);
    for _ in 0..7 {
        succeed(&congestion);
    }
    congestion.on_timeout(mark, 12);
    congestion.on_timeout(mark, 12);
    assert_eq!(congestion.limit(), 12);

    // A third one reaches a quarter.
    congestion.on_timeout(mark, 12);
    assert_eq!(congestion.limit(), 6);

    // Requests sent before the decrease do not count.
    congestion.on_timeout(mark, 12);
    congestion.on_timeout(mark, 12);
    assert_eq!(congestion.limit(), 6);

    // After a decrease the limit grows by about one per round of successes.
    for _ in 0..6 {
        succeed(&congestion);
    }
    assert_eq!(congestion.limit(), 6);
    for _ in 0..6 {
        succeed(&congestion);
    }
    assert_eq!(congestion.limit(), 7);
    for _ in 0..1000 {
        succeed(&congestion);
    }
    assert_eq!(congestion.limit(), 12);

    // Successes before a request was sent do not hide that the requests after it timed out.
    let mark = congestion.mark(100);
    congestion.on_timeout(mark, 12);
    congestion.on_timeout(mark, 12);
    assert_eq!(congestion.limit(), 6);
}

/// The limit halves from the running count if that is below the limit, does not change while the
/// running count is at the minimum, and reaching the minimum starts slow start again.
#[test]
fn content_congestion_halves_running_downloads() {
    let congestion = test_congestion(64);
    congestion.set_limiting(true);
    let mark = congestion.mark(100);
    for _ in 0..10 {
        congestion.on_timeout(mark, 2);
    }
    assert_eq!(congestion.limit(), 64);

    congestion.on_timeout(mark, 20);
    congestion.on_timeout(mark, 20);
    assert_eq!(congestion.limit(), 10);
    // The limit was not fully used, so slow start continues.
    assert!(congestion.state.lock().unwrap().slow_start);

    let mark = congestion.mark(100);
    congestion.on_timeout(mark, 10);
    congestion.on_timeout(mark, 10);
    assert_eq!(congestion.limit(), 5);
    assert!(!congestion.state.lock().unwrap().slow_start);

    // Halving 5 leaves 2.5, which is an effective limit of 2.
    let mark = congestion.mark(100);
    congestion.on_timeout(mark, 5);
    congestion.on_timeout(mark, 5);
    assert_eq!(congestion.limit(), 2);
    assert!(congestion.state.lock().unwrap().slow_start);
    for _ in 0..8 {
        succeed(&congestion);
    }
    assert_eq!(congestion.limit(), 10);

    let mark = congestion.mark(100);
    congestion.on_timeout(mark, 3);
    congestion.on_timeout(mark, 3);
    assert_eq!(congestion.limit(), 2);
    assert!(congestion.state.lock().unwrap().slow_start);
    succeed(&congestion);
    assert_eq!(congestion.limit(), 3);
}

/// A failed download frees its running slot at once, but completes only after the retry interval
/// and keeps its transactions reserved until its retry succeeds.
#[tokio::test(start_paused = true)]
async fn failed_download_frees_slot_and_keeps_transactions_reserved() {
    let running = test_running_downloads(16);
    let start = Instant::now();
    let retry_interval = Duration::from_secs(5);
    running.reserve_transactions(10);
    let failed = running.track(1, 10, retry_interval, async { Err::<(), ()>(()) });
    tokio::pin!(failed);
    tokio::select! {
        biased;
        _ = &mut failed => panic!("the failed download should wait for the retry interval"),
        () = running.finished.notified() => {}
    }
    assert_eq!(running.count(), 0);
    assert_eq!(running.tx_count(), 10);
    assert!(failed.await.is_err());
    assert!(start.elapsed() >= retry_interval);

    let retry = running.track(1, 10, retry_interval, async { Ok::<(), ()>(()) });
    assert_eq!(running.count(), 1);
    assert_eq!(running.tx_count(), 10);
    assert!(retry.await.is_ok());
    assert_eq!(running.count(), 0);
    assert_eq!(running.tx_count(), 0);
}

/// Two requests that ran at the same time with the same timeout double the next timeout once.
#[tokio::test]
async fn concurrent_timeouts_escalate_timeout_once() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let slow_peer = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        2,
        Duration::from_secs(60),
    );
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&slow_peer, 1)]).await;
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_millis(200),
        Duration::from_secs(10),
    );
    let request = || {
        let peer = fetch.candidates().next().unwrap();
        fetch.request(peer, super::ContentRequestKind::First)
    };

    let (first, second) = tokio::join!(request(), request());
    fetch.record_response(first);
    fetch.record_response(second);
    let third = request().await;
    assert!(third.timed_out);
    assert_eq!(third.timeout, Duration::from_millis(400));
}

/// The peer answers contents requests after 3 s and they time out after 1 s, so every download
/// falls back to the paginated download. At most the initial limit of 16 downloads run at once,
/// the timeouts lower the limit, and every checkpoint syncs.
#[tokio::test]
async fn running_downloads_stay_within_congestion_limit() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(40, None);
    let source = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        40,
        Duration::from_secs(3),
    );
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().clone(),
    );
    let registry = prometheus::Registry::new();
    let config = StateSyncConfig {
        checkpoint_content_timeout_min_ms: Some(1_000),
        checkpoint_content_timeout_max_ms: Some(1_000),
        ..Default::default()
    };
    let (builder, router) = Builder::new()
        .store(store.clone())
        .config(config)
        .with_metrics(&registry)
        .build();
    let network = build_network(|r| r.merge(router));
    let _handle = builder.start(network.clone());
    network.connect(source.local_addr()).await.unwrap();

    let gauge = |name: &str| gauge_value(&registry, name);
    let mut max_running = 0;
    timeout(Duration::from_secs(60), async {
        while store
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number
            < 39
        {
            max_running = max_running.max(gauge("state_sync_checkpoint_content_downloads_running"));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("every checkpoint should sync");
    assert_eq!(max_running, super::CONTENT_DOWNLOAD_INITIAL_LIMIT);
    assert!(
        gauge("state_sync_checkpoint_content_download_limit")
            < super::CONTENT_DOWNLOAD_INITIAL_LIMIT
    );
}

fn gauge_value(registry: &prometheus::Registry, name: &str) -> usize {
    registry
        .gather()
        .iter()
        .find(|family| family.name() == name)
        .unwrap()
        .get_metric()[0]
        .get_gauge()
        .value() as usize
}

/// The peer answers every contents request in time and more checkpoints wait than the initial limit
/// admits, so the limit grows and more downloads run at once.
#[tokio::test]
async fn congestion_limit_grows_while_checkpoints_wait() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(120, None);
    let source = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        120,
        Duration::from_millis(500),
    );
    let store = SharedInMemoryStore::default();
    store.inner_mut().insert_genesis_state(
        checkpoints[0].clone(),
        contents[0].clone(),
        committee.committee().clone(),
    );
    let registry = prometheus::Registry::new();
    let config = StateSyncConfig {
        checkpoint_content_timeout_min_ms: Some(30_000),
        checkpoint_content_timeout_max_ms: Some(60_000),
        ..Default::default()
    };
    let (builder, router) = Builder::new()
        .store(store.clone())
        .config(config)
        .with_metrics(&registry)
        .build();
    let network = build_network(|r| r.merge(router));
    let _handle = builder.start(network.clone());
    network.connect(source.local_addr()).await.unwrap();

    let mut max_running = 0;
    timeout(Duration::from_secs(60), async {
        while store
            .get_highest_synced_checkpoint()
            .unwrap()
            .sequence_number
            < 119
        {
            max_running = max_running.max(gauge_value(
                &registry,
                "state_sync_checkpoint_content_downloads_running",
            ));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("every checkpoint should sync");
    assert!(max_running > super::CONTENT_DOWNLOAD_INITIAL_LIMIT);
}

/// A request that fails before its timeout does not count as timed out, whatever status the
/// serving peer sends.
#[tokio::test]
async fn early_failure_status_does_not_count_as_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for status in [StatusCode::RequestTimeout, StatusCode::InternalServerError] {
        let peer = build_delayed_contents_peer(
            &committee,
            &checkpoints,
            &contents,
            2,
            Duration::ZERO,
            None,
            Some(status),
        );
        let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
        let fetch = client.content_fetch(&checkpoints[1]);
        let candidate = fetch.candidates().next().unwrap();
        let response = fetch
            .request(candidate, super::ContentRequestKind::First)
            .await;
        assert!(response.contents.is_none());
        assert!(!response.timed_out);
    }
}

/// While another peer delivers contents, peers without recent successes raise the timeout to at
/// most twice the start timeout. A peer with them raises it up to the maximum, and then the download
/// gives up on full contents.
#[tokio::test]
async fn expired_timeouts_of_unproven_peers_escalate_once() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let other = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1), (&other, 1)]).await;
    client
        .peer_heights
        .write()
        .unwrap()
        .record_content_success(other.peer_id());
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(10),
        Duration::from_secs(60),
    );
    let largest = || *fetch.largest_expired_timeout.lock().unwrap();
    for expired in [10, 20, 20, 60] {
        fetch.record_expired_timeout(peer.peer_id(), false, Duration::from_secs(expired));
        assert_eq!(largest(), Duration::from_secs(10));
    }
    let gave_up = || {
        fetch
            .too_slow_for_full_contents
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    assert!(!gave_up());

    client.peer_heights.write().unwrap().record_success(
        peer.peer_id(),
        1000,
        Duration::from_secs(1),
    );
    client
        .peer_heights
        .write()
        .unwrap()
        .record_content_success(peer.peer_id());
    fetch.record_expired_timeout(peer.peer_id(), false, Duration::from_secs(20));
    assert_eq!(largest(), Duration::from_secs(20));
    assert!(!gave_up());

    // A peer whose successes became too old while the request ran still counts.
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(10),
        Duration::from_secs(60),
    );
    client.peer_heights.write().unwrap().scores.clear();
    fetch.record_expired_timeout(peer.peer_id(), true, Duration::from_secs(20));
    assert_eq!(
        *fetch.largest_expired_timeout.lock().unwrap(),
        Duration::from_secs(20)
    );
}

/// Expiries of two proven peers at the maximum timeout make the download give up on full contents.
/// One peer that stops answering does not.
#[tokio::test]
async fn proven_peers_expiries_at_max_timeout_give_up_on_full_contents() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
    client.peer_heights.write().unwrap().record_success(
        peer.peer_id(),
        1000,
        Duration::from_secs(1),
    );
    client
        .peer_heights
        .write()
        .unwrap()
        .record_content_success(peer.peer_id());
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(10),
        Duration::from_secs(60),
    );
    let gave_up = || {
        fetch
            .too_slow_for_full_contents
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    fetch.record_expired_timeout(peer.peer_id(), false, Duration::from_secs(60));
    assert!(!gave_up());
    fetch.record_expired_timeout(peer.peer_id(), true, Duration::from_secs(60));
    assert!(!gave_up());
    fetch.record_expired_timeout(anemo::PeerId([1; 32]), true, Duration::from_secs(60));
    assert!(gave_up());
}

/// A checkpoint whose paginated download failed resumes its pages on the next attempt without
/// asking for full contents again.
#[tokio::test]
async fn failed_paginated_download_resumes_without_full_contents() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for hedged in [false, true] {
        let delay = Duration::from_secs(30);
        let peer = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
        let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
        let running = test_running_downloads(16);
        running.paginated.lock().unwrap().insert(
            1,
            super::PaginatedProgress {
                contents: None,
                next: 0,
                max_items: super::MIN_RESUMED_PAGE_ITEMS,
                last_page_len: None,
                elapsed: Duration::ZERO,
                resume_without_full_contents: true,
                full_contents_timed_out: true,
            },
        );
        let hedge = super::ContentHedge {
            delay: Duration::from_secs(60),
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let mut fetch = client.content_fetch_with_timeouts(
            &checkpoints[1],
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        fetch.running = Some(&running);
        let fetched = timeout(
            Duration::from_millis(500),
            super::get_full_checkpoint_contents(fetch, &client.store, hedged.then_some(&hedge)),
        )
        .await
        .expect("pages should arrive at once");
        assert!(fetched);
        assert_eq!(
            client.metrics.checkpoint_content_request_timeouts(
                super::metrics::ContentRequestType::FullContents
            ),
            0
        );
        assert!(running.paginated.lock().unwrap().is_empty());
        assert!(!running.start_timeout.responses.lock().unwrap().is_empty());
    }
}

/// A timeout that arrives after another download finished, but before the main loop refilled its
/// slot, sees the limit as fully used. The limit halves from the limit and leaves slow start.
#[tokio::test]
async fn halving_counts_downloads_that_finished_before_the_refill() {
    let running = test_running_downloads(16);
    for _ in 0..15 {
        running.increment_count();
    }
    let mark = running.mark();
    let finished = running.track(1, 0, Duration::ZERO, async { Ok::<(), ()>(()) });
    assert!(finished.await.is_ok());
    assert_eq!(running.count(), 15);
    running.on_timeout(mark);
    running.on_timeout(mark);
    assert_eq!(running.congestion.limit(), 8);
    assert!(!running.congestion.state.lock().unwrap().slow_start);
    running.refilled();
    assert_eq!(running.running_for_limit(), 15);
}

/// A download that gave up its slot and waits for room counts as running when the limit halves.
#[tokio::test]
async fn halving_counts_downloads_that_wait_for_room() {
    let running = test_running_downloads(16);
    for _ in 0..15 {
        running.increment_count();
    }
    running
        .waiting
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let mark = running.mark();
    running.on_timeout(mark);
    running.on_timeout(mark);
    assert_eq!(running.congestion.limit(), 8);
    assert!(!running.congestion.state.lock().unwrap().slow_start);
}

/// After paging fails, the peers that were never asked are tried for full contents until one of
/// them also expires at the maximum timeout.
#[tokio::test]
async fn remaining_peers_stop_after_one_expires_at_max_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(30);
    let first = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let second = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&first, 1), (&second, 1)]).await;
    let max_timeout = Duration::from_secs(1);
    let fetch = client.content_fetch_with_timeouts(&checkpoints[1], max_timeout, max_timeout);
    let contents = timeout(
        Duration::from_millis(1800),
        fetch.remaining_peers(&HashSet::new()),
    )
    .await
    .expect("only one peer should be asked");
    assert!(contents.is_none());
    assert_eq!(
        client
            .metrics
            .checkpoint_content_request_timeouts(super::metrics::ContentRequestType::FullContents),
        1
    );
}

/// While another peer has delivered recently, one remaining peer without recent deliveries that
/// expires at the maximum timeout does not end the search, and a second one does.
#[tokio::test]
async fn remaining_peers_stop_after_two_unproven_peers_expire() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(30);
    let proven = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let silent: Vec<_> = (0..3)
        .map(|_| build_contents_peer(&committee, &checkpoints, &contents, 2, delay))
        .collect();
    let peers: Vec<_> = std::iter::once(&proven)
        .chain(&silent)
        .map(|peer| (peer, 1))
        .collect();
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &peers).await;
    client
        .peer_heights
        .write()
        .unwrap()
        .record_content_success(proven.peer_id());
    let max_timeout = Duration::from_secs(1);
    let fetch = client.content_fetch_with_timeouts(&checkpoints[1], max_timeout, max_timeout);
    let contents = timeout(
        Duration::from_millis(2800),
        fetch.remaining_peers(&HashSet::from([proven.peer_id()])),
    )
    .await
    .expect("only two peers should be asked");
    assert!(contents.is_none());
    assert_eq!(
        client
            .metrics
            .checkpoint_content_request_timeouts(super::metrics::ContentRequestType::FullContents),
        2
    );
}

/// A paginated download that fetched the digests before it failed makes the next attempt resume
/// its pages without asking for full contents.
#[tokio::test]
async fn failed_paginated_download_with_progress_resumes_pages_next() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, usize::MAX, true);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
    let running = test_running_downloads(16);
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    assert!(
        super::get_paginated_checkpoint_contents(&fetch, &client.store)
            .await
            .is_none()
    );
    assert!(running.paginated.lock().unwrap()[&1].resume_without_full_contents);
}

/// A hedged download waits for room before its first request when more downloads run than the
/// limit allows and its checkpoint is not next to release.
#[tokio::test]
async fn hedged_download_waits_for_room_before_its_first_request() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    let peer = build_contents_peer(&committee, &checkpoints, &contents, 3, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 2)]).await;
    let running = test_running_downloads(2);
    for _ in 0..3 {
        running.increment_count();
    }
    let hedge = super::ContentHedge {
        delay: Duration::from_secs(60),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let download = super::get_full_checkpoint_contents(fetch, &client.store, Some(&hedge));
    assert!(timeout(Duration::from_millis(500), download).await.is_err());
    assert!(
        client
            .store
            .get_checkpoint_contents_by_digest(&checkpoints[2].content_digest)
            .is_none()
    );
}

/// A resumed paginated download that fails leaves the next attempt to ask for full contents.
#[tokio::test]
async fn failed_resumed_paginated_download_asks_for_full_contents_next() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let peer = build_paginated_peer(
        &committee,
        &checkpoints,
        &contents,
        usize::MAX,
        usize::MAX,
        true,
    );
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
    let running = test_running_downloads(16);
    running.paginated.lock().unwrap().insert(
        1,
        super::PaginatedProgress {
            contents: None,
            next: 0,
            max_items: super::MIN_RESUMED_PAGE_ITEMS,
            last_page_len: None,
            elapsed: Duration::ZERO,
            resume_without_full_contents: true,
            full_contents_timed_out: false,
        },
    );
    for downloads in [false, true] {
        let mut fetch = client.content_fetch(&checkpoints[1]);
        fetch.running = Some(&running);
        assert_eq!(
            super::get_full_checkpoint_contents(fetch, &client.store, None).await,
            downloads
        );
    }
    assert!(client.store.inner().has_full_checkpoint_contents(1));
}

/// A disconnected peer that delivered contents recently still counts as having delivered recently.
/// Disconnected peers without recent deliveries are forgotten.
#[tokio::test]
async fn disconnected_peer_keeps_its_recent_content_success() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let proven = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
    let stale = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
    let failing = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&proven, 1), (&stale, 1), (&failing, 1)],
    )
    .await;
    let mut peer_heights = client.peer_heights.write().unwrap();
    peer_heights.record_content_success(proven.peer_id());
    peer_heights.record_failure(proven.peer_id());
    peer_heights.record_content_success(stale.peer_id());
    peer_heights.record_failure(failing.peer_id());
    peer_heights.remove_peer(&stale.peer_id());
    let window = peer_heights.peer_scoring_window;
    peer_heights
        .scores
        .get_mut(&stale.peer_id())
        .unwrap()
        .last_content_success = StdInstant::now().checked_sub(window);
    peer_heights.remove_peer(&proven.peer_id());
    peer_heights.remove_peer(&failing.peer_id());

    assert!(peer_heights.has_recent_content_success(&proven.peer_id()));
    assert!(peer_heights.scores[&proven.peer_id()].failures.is_empty());
    assert!(!peer_heights.scores.contains_key(&stale.peer_id()));
    assert!(!peer_heights.scores.contains_key(&failing.peer_id()));
    assert!(!peer_heights.peers.contains_key(&proven.peer_id()));
    // Only connected peers count for whether any peer delivered recently.
    assert!(!peer_heights.any_recent_content_success());
}

/// Two peers with recent successes time out after the maximum timeout, so the download goes to
/// pages, which arrive fast enough that the start timeout stays.
#[tokio::test]
async fn download_goes_to_pages_after_proven_peers_expire_at_max_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for hedged in [false, true] {
        let delay = Duration::from_secs(30);
        let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
        let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
        let client =
            HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 1), (&peer_b, 1)]).await;
        for peer in [&peer_a, &peer_b] {
            client.peer_heights.write().unwrap().record_success(
                peer.peer_id(),
                1000,
                Duration::from_secs(1),
            );
            client
                .peer_heights
                .write()
                .unwrap()
                .record_content_success(peer.peer_id());
        }
        let running = test_running_downloads(16);
        for _ in 0..4 {
            running.increment_count();
        }
        let hedge = super::ContentHedge {
            delay: Duration::from_secs(60),
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let max_timeout = Duration::from_secs(1);
        let mut fetch =
            client.content_fetch_with_timeouts(&checkpoints[1], max_timeout, max_timeout);
        fetch.running = Some(&running);
        let fetched = timeout(
            Duration::from_secs(10),
            super::get_full_checkpoint_contents(fetch, &client.store, hedged.then_some(&hedge)),
        )
        .await
        .expect("pages should arrive at once");
        assert!(fetched);
        // Both peers expire at the maximum.
        assert_eq!(
            client.metrics.checkpoint_content_peer_requests(
                "other",
                super::metrics::ContentRequestOutcome::Failure
            ),
            2
        );
        assert_eq!(
            client.metrics.checkpoint_content_request_timeouts(
                super::metrics::ContentRequestType::FullContents
            ),
            2
        );
        // The pages arrived fast, so the start timeout stays.
        assert_eq!(
            running.start_timeout.get(Duration::from_secs(1)),
            Duration::ZERO
        );
        // The digests and the page count as successes.
        assert_eq!(running.congestion.state.lock().unwrap().successes, 2);
    }
}

/// With four peers, two proven peers' expiries at the maximum timeout end the full contents
/// download. A hedged download asks a third peer after the first expiry, and cancels that request
/// when the second expiry ends the download. If no peer delivered contents recently, every peer
/// counts as proven.
#[tokio::test]
async fn download_does_not_ask_more_peers_after_max_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for (hedged, proven) in [(false, true), (true, true), (false, false), (true, false)] {
        let delay = Duration::from_secs(30);
        let peers: Vec<_> = (0..4)
            .map(|_| build_contents_peer(&committee, &checkpoints, &contents, 2, delay))
            .collect();
        let announced: Vec<_> = peers.iter().map(|peer| (peer, 1)).collect();
        let client = HedgeTestClient::new(*checkpoints[0].digest(), &announced).await;
        for peer in peers.iter().filter(|_| proven) {
            client.peer_heights.write().unwrap().record_success(
                peer.peer_id(),
                1000,
                Duration::from_secs(1),
            );
            client
                .peer_heights
                .write()
                .unwrap()
                .record_content_success(peer.peer_id());
        }
        let hedge = super::ContentHedge {
            delay: Duration::from_millis(300),
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let fetch = client.content_fetch_with_timeouts(
            &checkpoints[1],
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert!(
            super::get_full_checkpoint_contents(fetch, &client.store, hedged.then_some(&hedge))
                .await
        );
        assert_eq!(
            client.metrics.checkpoint_content_peer_requests(
                "other",
                super::metrics::ContentRequestOutcome::Failure
            ),
            2
        );
        assert_eq!(
            client.metrics.checkpoint_content_peer_requests(
                "other",
                super::metrics::ContentRequestOutcome::Cancelled
            ),
            if hedged { 1 } else { 0 }
        );
    }
}

/// A hedged download that moves to pages leaves the peer of the request it cancelled unasked, so
/// that the peers never asked can include it if paging fails.
#[tokio::test]
async fn cancelled_hedge_peer_stays_unasked() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(30);
    let peers: Vec<_> = (0..4)
        .map(|_| build_contents_peer(&committee, &checkpoints, &contents, 2, delay))
        .collect();
    let announced: Vec<_> = peers.iter().map(|peer| (peer, 1)).collect();
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &announced).await;
    for peer in &peers {
        client
            .peer_heights
            .write()
            .unwrap()
            .record_content_success(peer.peer_id());
    }
    let hedge = super::ContentHedge {
        delay: Duration::from_millis(300),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(1),
        Duration::from_secs(1),
    );
    let mut asked = HashSet::new();
    let outcome = fetch.hedged(&hedge, &mut asked).await;
    assert!(matches!(outcome, super::FullContentsDownload::Failed));
    assert_eq!(asked.len(), 2);
    assert_eq!(
        client.metrics.checkpoint_content_peer_requests(
            "other",
            super::metrics::ContentRequestOutcome::Cancelled
        ),
        1
    );
}

/// A timeout that does not count, because its request was sent before the last decrease, does not
/// keep an overlapping timeout of the same download from counting.
#[tokio::test]
async fn dropped_timeout_does_not_hide_an_overlapping_one() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, _, _, _) = committee.make_random_checkpoints(2, None);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[]).await;
    let running = test_running_downloads(64);
    for _ in 0..64 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    let peer = PeerId([1; 32]);
    let timeouts = || running.congestion.state.lock().unwrap().timeouts;
    let mut old = running.mark();
    old.start -= Duration::from_millis(1);
    running.on_timeout(old);
    running.on_timeout(old);
    assert_eq!(running.congestion.limit(), 32);
    let before = timeouts();
    let hedge_mark = running.mark();
    std::thread::sleep(Duration::from_millis(2));
    fetch.report_timeout(&peer, true, Some(old));
    assert_eq!(timeouts(), before);
    fetch.report_timeout(&peer, true, Some(hedge_mark));
    assert_eq!(timeouts(), before + 1);
}

/// A download without hedging waits for room before its first request when more downloads run
/// than the limit allows and its checkpoint is not next to release.
#[tokio::test]
async fn download_waits_for_room_before_its_first_request() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    let peer = build_contents_peer(&committee, &checkpoints, &contents, 3, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 2)]).await;
    let running = test_running_downloads(2);
    for _ in 0..3 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let mut asked = HashSet::new();
    assert!(
        timeout(
            Duration::from_millis(500),
            fetch.one_peer_at_a_time(&mut asked)
        )
        .await
        .is_err()
    );
    assert!(asked.is_empty());
}

/// Requests of one download that time out together, such as a request and its hedge, count as one
/// timeout for the congestion limit. A request sent after that timeout counts again.
#[tokio::test]
async fn overlapping_timeouts_of_one_download_count_once() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, _, _, _) = committee.make_random_checkpoints(2, None);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[]).await;
    let running = test_running_downloads(64);
    for _ in 0..64 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    let peer = PeerId([1; 32]);
    let timeouts = || running.congestion.state.lock().unwrap().timeouts;
    // The mark is set clearly before the first timeout, so that the comparison does not depend on
    // the clock resolution.
    let mut mark = running.mark();
    mark.start -= Duration::from_millis(1);
    fetch.report_timeout(&peer, true, Some(mark));
    fetch.report_timeout(&peer, true, Some(mark));
    assert_eq!(timeouts(), 1);
    fetch.report_timeout(&peer, true, Some(running.mark()));
    assert_eq!(timeouts(), 2);
}

/// A response that needed an escalated timeout raises the start timeout of the next download, and
/// the start timeout is forgotten after a while.
#[tokio::test]
async fn slow_response_raises_start_timeout() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    let delay = Duration::from_secs(3);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 3, delay);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 3, delay);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 2), (&peer_b, 2)]).await;
    let running = test_running_downloads(16);
    for checkpoint in &checkpoints[1..] {
        let mut fetch = client.content_fetch_with_timeouts(
            checkpoint,
            Duration::from_secs(2),
            Duration::from_secs(20),
        );
        fetch.running = Some(&running);
        assert!(super::get_full_checkpoint_contents(fetch, &client.store, None).await);
        assert_eq!(
            running.start_timeout.get(Duration::from_secs(2)),
            Duration::from_secs(4)
        );
    }
    let requests = |outcome| {
        client
            .metrics
            .checkpoint_content_peer_requests("other", outcome)
    };
    // Only the first download timed out.
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Failure), 1);
    assert_eq!(requests(super::metrics::ContentRequestOutcome::Success), 2);
    // The start timeout scales with the size-based timeout of the next checkpoint.
    assert_eq!(
        running.start_timeout.get(Duration::from_secs(5)),
        Duration::from_secs(10)
    );

    // Fast responses outnumber the slow ones.
    for _ in 0..6 {
        running.start_timeout.record(Duration::from_secs(2), None);
    }
    assert_eq!(
        running.start_timeout.get(Duration::from_secs(2)),
        Duration::from_secs(4)
    );
    running.start_timeout.record(Duration::from_secs(2), None);
    assert_eq!(
        running.start_timeout.get(Duration::from_secs(2)),
        Duration::ZERO
    );

    for (at, _) in running.start_timeout.responses.lock().unwrap().iter_mut() {
        *at = StdInstant::now()
            .checked_sub(super::StartTimeout::WINDOW)
            .unwrap();
    }
    running
        .start_timeout
        .record(Duration::from_secs(2), Some(Duration::from_secs(1)));
    assert_eq!(
        running.start_timeout.get(Duration::from_secs(2)),
        Duration::from_secs(1)
    );
}

/// The start timeout is the timeout that a quarter of recent responses needed, so that one very
/// slow response does not raise it for every download.
#[tokio::test]
async fn start_timeout_ignores_single_outlier() {
    let start_timeout = super::StartTimeout::default();
    let size_timeout = Duration::from_secs(5);
    for _ in 0..6 {
        start_timeout.record(size_timeout, Some(Duration::from_secs(10)));
    }
    start_timeout.record(size_timeout, Some(Duration::from_secs(60)));
    for _ in 0..5 {
        start_timeout.record(size_timeout, None);
    }
    assert_eq!(start_timeout.get(size_timeout), Duration::from_secs(10));
    for _ in 0..3 {
        start_timeout.record(size_timeout, Some(Duration::from_secs(60)));
    }
    assert_eq!(start_timeout.get(size_timeout), Duration::from_secs(60));
}

/// A running download above a lowered limit gives up its slot until there is room. A waiting
/// download has priority over new ones, and the next checkpoint to release does not wait.
#[tokio::test]
async fn wait_for_room_holds_downloads_above_lowered_limit() {
    let running = test_running_downloads(2);
    for _ in 0..3 {
        running.increment_count();
    }
    running.wait_for_room(1).await;
    assert_eq!(running.count(), 3);

    let waiter = running.wait_for_room(5);
    tokio::pin!(waiter);
    assert!((&mut waiter).now_or_never().is_none());
    assert_eq!(running.count(), 2);
    running.decrement_count();
    assert!(!running.has_room_for_new_download());
    running.room.notify_waiters();
    waiter.await;
    assert_eq!(running.count(), 2);

    running.increment_count();
    let waiter = running.wait_for_room(5);
    tokio::pin!(waiter);
    assert!((&mut waiter).now_or_never().is_none());
    running.set_highest_synced(4);
    waiter.await;
    assert_eq!(running.count(), 3);
}

/// A lowered limit holds back the paginated fallback of a checkpoint that is not next to release.
#[tokio::test]
async fn paginated_fallback_waits_for_room() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(3, None, 5);
    let peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 2)]).await;
    let running = test_running_downloads(2);
    for _ in 0..3 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let download = super::get_full_checkpoint_contents(fetch, &client.store, None);
    tokio::pin!(download);
    assert!(
        timeout(Duration::from_secs(1), &mut download)
            .await
            .is_err()
    );
    assert!(!client.has_all_transactions(&contents[2]));

    running.decrement_count();
    running.room.notify_waiters();
    assert!(
        timeout(Duration::from_secs(20), download)
            .await
            .expect("the download should continue once there is room")
    );
}

/// A hedged download whose first request failed waits for room before it asks another peer. The
/// wait does not count against the time it waits for a peer to announce the checkpoint.
#[tokio::test]
async fn hedged_download_waits_for_peer_after_waiting_for_room() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    let empty_peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let good_peer = build_contents_peer(&committee, &checkpoints, &contents, 3, Duration::ZERO);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&empty_peer, 2), (&good_peer, 0)],
    )
    .await;
    client
        .peer_heights
        .write()
        .unwrap()
        .set_wait_interval_when_no_peer_to_sync_content(Duration::from_secs(1));
    let running = test_running_downloads(2);
    for _ in 0..2 {
        running.increment_count();
    }
    let hedge = super::ContentHedge {
        delay: Duration::from_secs(60),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let mut asked = HashSet::new();
    let download = fetch.hedged(&hedge, &mut asked);
    tokio::pin!(download);
    // The first request is sent within the limit and fails, and no other peer has the checkpoint.
    assert!(
        timeout(Duration::from_millis(200), &mut download)
            .await
            .is_err()
    );
    // The limit drops below the running count, so the download waits for room before its next
    // request, longer than the 1 s it would otherwise wait for a peer.
    running.increment_count();
    assert!(
        timeout(Duration::from_millis(1500), &mut download)
            .await
            .is_err()
    );

    running.decrement_count();
    running.room.notify_waiters();
    let announce = client.announce_after(good_peer.peer_id(), 2, Duration::from_millis(300));
    let outcome = timeout(Duration::from_secs(5), download)
        .await
        .expect("the download should end");
    announce.await.unwrap();
    assert!(matches!(outcome, super::FullContentsDownload::Done(_)));
}

/// While the congestion limit keeps downloads from starting, a request is not hedged. Once it no
/// longer does, the request is hedged.
#[tokio::test]
async fn hedging_pauses_while_limit_binds() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    let delay = Duration::from_secs(30);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 3, delay);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 3, delay);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 2), (&peer_b, 2)]).await;
    let running = test_running_downloads(16);
    running.congestion.set_limiting(true);
    let hedge = super::ContentHedge {
        delay: Duration::from_millis(200),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let download = super::get_full_checkpoint_contents(fetch, &client.store, Some(&hedge));
    tokio::pin!(download);
    let sent = || {
        client
            .metrics
            .checkpoint_content_hedges(super::metrics::HedgeEvent::Sent)
    };
    assert!(
        timeout(Duration::from_secs(1), &mut download)
            .await
            .is_err()
    );
    assert_eq!(sent(), 0);

    running.congestion.set_limiting(false);
    assert!(
        timeout(Duration::from_secs(1), &mut download)
            .await
            .is_err()
    );
    assert_eq!(sent(), 1);
}

/// While the congestion limit binds, an early hedge to a closer peer is not sent.
#[tokio::test]
async fn early_hedging_pauses_while_limit_binds() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    let slow = build_contents_peer(
        &committee,
        &checkpoints,
        &contents,
        3,
        Duration::from_secs(30),
    );
    let fast = build_contents_peer(&committee, &checkpoints, &contents, 3, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&slow, 2), (&fast, 0)]).await;
    client.record_answers(slow.peer_id(), Duration::from_secs(20));
    client.record_answers(fast.peer_id(), Duration::from_millis(10));
    let running = test_running_downloads(16);
    running.congestion.set_limiting(true);
    let hedge = super::ContentHedge {
        delay: Duration::from_secs(60),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let download = super::get_full_checkpoint_contents(fetch, &client.store, Some(&hedge));
    tokio::pin!(download);
    assert!(
        timeout(Duration::from_millis(500), &mut download)
            .await
            .is_err()
    );
    client.announce(fast.peer_id(), 2);
    assert!(
        timeout(Duration::from_secs(1), &mut download)
            .await
            .is_err()
    );

    running.congestion.set_limiting(false);
    assert!(
        timeout(Duration::from_secs(5), download)
            .await
            .expect("the early hedge should finish the download")
    );
}

/// A request of the paginated download that fails after its timeout is reported as a timeout, and
/// one that fails sooner is not. Page timeouts are capped.
#[tokio::test]
async fn paginated_request_reports_timeouts() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, _, _, _) = committee.make_random_checkpoints(2, None);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[]).await;
    let running = test_running_downloads(16);
    for _ in 0..4 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    let timeout = Duration::from_millis(50);
    let timeouts = || {
        client
            .metrics
            .checkpoint_content_request_timeouts(super::metrics::ContentRequestType::Page)
    };
    let peer_id = PeerId([7; 32]);
    let early = fetch.paginated_request(&peer_id, timeout, async { Err::<(), ()>(()) });
    assert!(early.await.is_err());
    assert_eq!(timeouts(), 0);

    let late = fetch.paginated_request(&peer_id, timeout, async {
        tokio::time::sleep(timeout * 2).await;
        Err::<(), ()>(())
    });
    assert!(late.await.is_err());
    assert_eq!(timeouts(), 1);
    assert_eq!(running.congestion.state.lock().unwrap().timeouts, 1);

    let success = fetch.paginated_request(&peer_id, timeout, async {
        tokio::time::sleep(timeout / 2).await;
        Ok::<(), ()>(())
    });
    let (_, _, elapsed) = success.await.unwrap();
    assert!(elapsed >= timeout / 2);

    client
        .peer_heights
        .write()
        .unwrap()
        .checkpoint_content_timeout_max = Duration::from_secs(60);
    assert_eq!(fetch.page_timeout(), Duration::from_secs(30));

    // A higher configured maximum raises the page timeout.
    client
        .peer_heights
        .write()
        .unwrap()
        .checkpoint_content_timeout_max = Duration::from_secs(300);
    assert_eq!(fetch.page_timeout(), Duration::from_secs(150));
}

/// While the congestion limit binds, the first request goes to the peer with the highest throughput
/// instead of the closest one.
#[tokio::test]
async fn first_request_uses_throughput_while_limit_binds() {
    for limiting in [false, true] {
        let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
        let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
        let stalled = Duration::from_secs(30);
        let (closest_delay, fastest_delay) = if limiting {
            (stalled, Duration::ZERO)
        } else {
            (Duration::ZERO, stalled)
        };
        let closest = build_contents_peer(&committee, &checkpoints, &contents, 3, closest_delay);
        let fastest = build_contents_peer(&committee, &checkpoints, &contents, 3, fastest_delay);
        let client =
            HedgeTestClient::new(*checkpoints[0].digest(), &[(&closest, 2), (&fastest, 2)]).await;
        client.record_answers(closest.peer_id(), Duration::from_millis(10));
        client.record_answers(fastest.peer_id(), Duration::from_secs(5));
        {
            let mut peer_heights = client.peer_heights.write().unwrap();
            peer_heights.record_success(closest.peer_id(), 1, Duration::from_secs(1000));
            peer_heights.record_success(fastest.peer_id(), 1_000_000_000, Duration::from_secs(1));
        }
        let running = test_running_downloads(16);
        running.congestion.set_limiting(limiting);
        let hedge = super::ContentHedge {
            delay: Duration::from_secs(60),
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let mut fetch = client.content_fetch(&checkpoints[2]);
        fetch.running = Some(&running);
        let fetched = timeout(
            Duration::from_secs(5),
            super::get_full_checkpoint_contents(fetch, &client.store, Some(&hedge)),
        )
        .await
        .expect("the peer asked first should answer at once");
        assert!(fetched);
    }
}

/// Successes grow the limit only if their requests were sent while the limit was fully used. Growth
/// wakes the scheduler.
#[tokio::test]
async fn limit_grows_only_for_requests_sent_while_it_was_in_use() {
    let running = test_running_downloads(4);
    running.congestion.set_limiting(true);
    for _ in 0..3 {
        running.increment_count();
    }
    for _ in 0..10 {
        running.on_success(running.mark(), true);
    }
    assert_eq!(running.congestion.limit(), 4);
    // Consumes the wakeup that the successes left behind.
    running.finished.notified().await;

    running.increment_count();
    let marks = [running.mark(), running.mark()];
    for mark in marks {
        running.on_success(mark, true);
    }
    assert_eq!(running.congestion.limit(), 6);
    assert!(running.finished.notified().now_or_never().is_some());

    // Waiting downloads use the limit too.
    running
        .waiting
        .store(2, std::sync::atomic::Ordering::Relaxed);
    running.on_success(running.mark(), true);
    assert_eq!(running.congestion.limit(), 7);
}

/// Successes of requests sent before a decrease, and successes at the minimum, do not count against
/// later timeouts.
#[test]
fn successes_count_on_the_same_basis_as_timeouts() {
    let congestion = test_congestion(32);
    congestion.set_limiting(true);
    // The mark is set clearly before the decrease, so that the comparison does not depend on the
    // clock resolution.
    let mut old = congestion.mark(100);
    old.start -= Duration::from_millis(1);
    congestion.on_timeout(old, 32);
    congestion.on_timeout(old, 32);
    assert_eq!(congestion.limit(), 16);
    let mark = congestion.mark(100);
    for _ in 0..100 {
        congestion.on_success(old, 16, true);
        congestion.on_success(mark, 2, true);
    }
    assert_eq!(congestion.state.lock().unwrap().successes, 0);
    // The old successes did not grow the limit, and the new ones did.
    let limit = congestion.limit();
    assert!((20..=24).contains(&limit));
    congestion.on_timeout(mark, limit);
    congestion.on_timeout(mark, limit);
    assert_eq!(congestion.limit(), limit / 2);
}

/// A timeout of a peer that has not answered does not count while another peer answers. It counts
/// if no peer answers, or if the peer had successes when the request was sent.
#[tokio::test]
async fn timeouts_of_unresponsive_peers_do_not_lower_the_limit() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, _, _, _) = committee.make_random_checkpoints(2, None);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[]).await;
    let running = test_running_downloads(16);
    for _ in 0..16 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    let silent = PeerId([1; 32]);
    let answering = PeerId([2; 32]);
    client.announce(answering, 1);
    let report = |peer_id, had_successes| {
        let mark = Some(running.mark());
        let before = running.congestion.state.lock().unwrap().timeouts;
        fetch.report_timeout(&peer_id, had_successes, mark);
        running.congestion.state.lock().unwrap().timeouts - before
    };

    assert_eq!(report(silent, false), 1);
    client
        .peer_heights
        .write()
        .unwrap()
        .record_success(answering, 1000, Duration::from_secs(1));
    // Success of another kind of request does not count.
    assert_eq!(report(silent, false), 1);
    client
        .peer_heights
        .write()
        .unwrap()
        .record_content_success(answering);
    assert_eq!(report(silent, false), 0);
    assert_eq!(report(silent, true), 1);
    assert_eq!(report(answering, false), 1);
}

/// When requests that were sent to a proven peer keep timing out, the limit falls to the minimum,
/// also after the peer's successes became too old.
#[tokio::test]
async fn limit_falls_to_minimum_in_a_long_collapse() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, _, _, _) = committee.make_random_checkpoints(2, None);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[]).await;
    let running = test_running_downloads(64);
    for _ in 0..64 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    let mut other = client.content_fetch(&checkpoints[1]);
    other.running = Some(&running);
    let peer = PeerId([1; 32]);
    client.announce(peer, 1);
    client
        .peer_heights
        .write()
        .unwrap()
        .record_content_success(peer);
    for round in 0..6 {
        let had_successes = fetch.has_recent_successes(&peer);
        assert_eq!(had_successes, round == 0);
        let mark = Some(running.mark());
        client.peer_heights.write().unwrap().scores.clear();
        fetch.report_timeout(&peer, had_successes, mark);
        other.report_timeout(&peer, had_successes, mark);
    }
    assert_eq!(
        running.congestion.limit(),
        super::CONTENT_DOWNLOAD_MIN_LIMIT
    );
}

/// The next checkpoint to release is hedged while the limit binds.
#[tokio::test]
async fn next_checkpoint_to_release_is_hedged_while_limit_binds() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let delay = Duration::from_secs(30);
    let peer_a = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let peer_b = build_contents_peer(&committee, &checkpoints, &contents, 2, delay);
    let client =
        HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer_a, 1), (&peer_b, 1)]).await;
    let running = test_running_downloads(16);
    running.congestion.set_limiting(true);
    let hedge = super::ContentHedge {
        delay: Duration::from_millis(200),
        highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    let download = super::get_full_checkpoint_contents(fetch, &client.store, Some(&hedge));
    assert!(timeout(Duration::from_secs(2), download).await.is_err());
    assert_eq!(
        client
            .metrics
            .checkpoint_content_hedges(super::metrics::HedgeEvent::Sent),
        1
    );
}

/// Time spent waiting for room does not count as transfer time of a paginated download.
#[tokio::test]
async fn waiting_for_room_does_not_lower_peer_throughput() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(3, None, 5);
    let peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 2)]).await;
    let running = test_running_downloads(2);
    for _ in 0..3 {
        running.increment_count();
    }
    let mut fetch = client.content_fetch(&checkpoints[2]);
    fetch.running = Some(&running);
    let download = super::get_paginated_checkpoint_contents(&fetch, &client.store);
    tokio::pin!(download);
    assert!(
        timeout(Duration::from_secs(3), &mut download)
            .await
            .is_err()
    );
    running.decrement_count();
    running.room.notify_waiters();
    let (elapsed, _) = timeout(Duration::from_secs(20), download)
        .await
        .expect("the download should continue once there is room")
        .expect("the download should succeed");
    assert!(elapsed < Duration::from_secs(3));
    let peer_heights = client.peer_heights.read().unwrap();
    let (_, _, scored) = *peer_heights.scores[&peer.peer_id()]
        .successes
        .back()
        .unwrap();
    assert_eq!(scored, elapsed);
}

/// Two proven peers expire at the maximum timeout and no peer serves pages, so the peer that was
/// not asked is asked for full contents.
#[tokio::test]
async fn remaining_peers_are_asked_after_paging_fails() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    for hedged in [false, true] {
        let peer = |delay| {
            build_contents_peer_with_options(
                &committee,
                &checkpoints,
                &contents,
                2,
                delay,
                None,
                None,
                true,
            )
        };
        let slow_a = peer(Duration::from_secs(30));
        let slow_b = peer(Duration::from_secs(30));
        let fast = peer(Duration::ZERO);
        let client = HedgeTestClient::new(
            *checkpoints[0].digest(),
            &[(&slow_a, 1), (&slow_b, 1), (&fast, 1)],
        )
        .await;
        {
            let mut peer_heights = client.peer_heights.write().unwrap();
            peer_heights.exploration_probability = 0.0;
            for slow in [&slow_a, &slow_b] {
                peer_heights.record_success(slow.peer_id(), 1_000_000_000, Duration::from_secs(1));
                peer_heights.record_content_success(slow.peer_id());
            }
        }
        let hedge = super::ContentHedge {
            delay: Duration::from_secs(60),
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let fetch = client.content_fetch_with_timeouts(
            &checkpoints[1],
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        if hedged {
            // The closest peers are asked first.
            client.record_answers(slow_a.peer_id(), Duration::from_millis(1));
            client.record_answers(slow_b.peer_id(), Duration::from_millis(2));
            client.record_answers(fast.peer_id(), Duration::from_secs(1));
        }
        let fetched = timeout(
            Duration::from_secs(10),
            super::get_full_checkpoint_contents(fetch, &client.store, hedged.then_some(&hedge)),
        )
        .await
        .expect("the third peer should answer at once");
        assert!(fetched);
        assert!(client.store.inner().has_full_checkpoint_contents(1));
        assert_eq!(
            client.metrics.checkpoint_content_request_timeouts(
                super::metrics::ContentRequestType::FullContents
            ),
            2
        );
    }
}

/// Peers whose full contents requests expired at the maximum timeout are asked for pages last.
#[tokio::test]
async fn expired_peers_are_asked_for_pages_last() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let peer = |pages_fail| {
        build_contents_peer_with_options(
            &committee,
            &checkpoints,
            &contents,
            2,
            Duration::from_secs(30),
            None,
            None,
            pages_fail,
        )
    };
    let slow_a = peer(true);
    let slow_b = peer(true);
    let pages = peer(false);
    let client = HedgeTestClient::new(
        *checkpoints[0].digest(),
        &[(&slow_a, 1), (&slow_b, 1), (&pages, 1)],
    )
    .await;
    {
        let mut peer_heights = client.peer_heights.write().unwrap();
        peer_heights.exploration_probability = 0.0;
        for slow in [&slow_a, &slow_b] {
            peer_heights.record_success(slow.peer_id(), 1_000_000_000, Duration::from_secs(1));
            peer_heights.record_content_success(slow.peer_id());
        }
    }
    let fetch = client.content_fetch_with_timeouts(
        &checkpoints[1],
        Duration::from_secs(1),
        Duration::from_secs(1),
    );
    assert!(
        timeout(
            Duration::from_secs(10),
            super::get_full_checkpoint_contents(fetch, &client.store, None),
        )
        .await
        .unwrap()
    );
    assert!(client.has_all_transactions(&contents[1]));
    let peer_heights = client.peer_heights.read().unwrap();
    for slow in [&slow_a, &slow_b] {
        // The only failure is the full contents request that expired.
        assert_eq!(peer_heights.scores[&slow.peer_id()].failures.len(), 1);
    }
}

/// While more downloads run than a lowered limit allows, hedging pauses even if the limit is not what
/// keeps new downloads from starting. The next checkpoint to release is exempt.
#[tokio::test]
async fn hedging_pauses_above_lowered_limit() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, _, _, _) = committee.make_random_checkpoints(3, None);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[]).await;
    let running = test_running_downloads(2);
    for _ in 0..3 {
        running.increment_count();
    }
    let mut head = client.content_fetch(&checkpoints[1]);
    head.running = Some(&running);
    let mut later = client.content_fetch(&checkpoints[2]);
    later.running = Some(&running);
    assert!(!head.hedging_paused());
    assert!(later.hedging_paused());
    running.decrement_count();
    assert!(!later.hedging_paused());
    // A download that gave up its slot and waits for room also pauses hedging.
    running
        .waiting
        .store(1, std::sync::atomic::Ordering::Relaxed);
    assert!(later.hedging_paused());
    assert!(!head.hedging_paused());
}

/// A full-contents request timed out, so the time the pages took raises the start timeout. With or
/// without that timeout, the digests and every page count as successes, and the download grows the
/// limit once.
#[tokio::test]
async fn pages_count_as_successes_and_grow_the_limit_once() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    for timed_out in [false, true] {
        let peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
        let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
        let running = test_running_downloads(4);
        running.congestion.set_limiting(true);
        for _ in 0..10 {
            running.increment_count();
        }
        // Without a timeout, the peer refuses full contents well within the size-based timeout.
        // With one, a zero size-based timeout makes the pages exceed it.
        let size_timeout = if timed_out {
            Duration::ZERO
        } else {
            Duration::from_secs(60)
        };
        let mut fetch = client.content_fetch_with_timeouts(
            &checkpoints[1],
            size_timeout,
            Duration::from_secs(60),
        );
        fetch.running = Some(&running);
        if timed_out {
            *fetch.largest_expired_timeout.lock().unwrap() = Duration::from_secs(1);
        }
        let has_recorded_response = || !running.start_timeout.responses.lock().unwrap().is_empty();
        assert!(super::get_full_checkpoint_contents(fetch, &client.store, None).await);
        if !timed_out {
            assert_eq!(running.congestion.state.lock().unwrap().timeouts, 0);
        }
        assert_eq!(running.congestion.state.lock().unwrap().successes, 6);
        assert_eq!(running.congestion.limit(), 5);
        assert_eq!(has_recorded_response(), timed_out);
        assert_eq!(
            !running.start_timeout.get(Duration::ZERO).is_zero(),
            timed_out
        );
        assert!(
            client
                .peer_heights
                .read()
                .unwrap()
                .has_recent_content_success(&peer.peer_id())
        );
    }
}

/// A failed paginated download leaves its progress to the next attempt, which requests the contents
/// again and resumes with the stored transactions, pages of at least the resumed minimum, and the
/// time of the earlier requests. The progress is forgotten when the download finishes.
#[tokio::test]
async fn paginated_progress_carries_over_to_the_next_attempt() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(2, None, 5);
    let bad = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, true);
    let good = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&bad, 1)]).await;
    let running = test_running_downloads(16);
    client
        .store
        .insert_transactions_and_effects(&contents[1].transactions()[..2])
        .unwrap();
    running.paginated.lock().unwrap().insert(
        1,
        super::PaginatedProgress {
            contents: None,
            next: 2,
            max_items: 1,
            last_page_len: Some(1),
            elapsed: Duration::from_secs(1),
            resume_without_full_contents: false,
            full_contents_timed_out: false,
        },
    );
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    bad.shutdown().await.unwrap();
    assert!(
        super::get_paginated_checkpoint_contents(&fetch, &client.store)
            .await
            .is_none()
    );
    {
        let paginated = running.paginated.lock().unwrap();
        let progress = paginated.get(&1).unwrap();
        assert_eq!(progress.next, 2);
        assert_eq!(progress.max_items, super::MIN_RESUMED_PAGE_ITEMS);
        assert!(progress.contents.is_none());
        assert!(progress.elapsed >= Duration::from_secs(1));
        // The attempt stored nothing, so the next attempt asks for full contents first.
        assert!(!progress.resume_without_full_contents);
    }

    client.network.connect(good.local_addr()).await.unwrap();
    client.announce(good.peer_id(), 1);
    for _ in 0..4 {
        running.increment_count();
    }
    let (elapsed, _) = super::get_paginated_checkpoint_contents(&fetch, &client.store)
        .await
        .unwrap();
    assert!(elapsed >= Duration::from_secs(1));
    // The peer sends one transaction per page, so the remaining 3 transactions take 3 pages, and
    // the digests count too.
    assert_eq!(running.congestion.state.lock().unwrap().successes, 4);
    assert!(running.paginated.lock().unwrap().get(&1).is_none());

    running.paginated.lock().unwrap().insert(
        1,
        super::PaginatedProgress {
            contents: None,
            next: 0,
            max_items: 1,
            last_page_len: None,
            elapsed: Duration::ZERO,
            resume_without_full_contents: false,
            full_contents_timed_out: false,
        },
    );
    let download = running.track(1, 0, Duration::ZERO, async { Ok::<(), ()>(()) });
    assert!(download.await.is_ok());
    assert!(running.paginated.lock().unwrap().is_empty());
}

/// A download that waits for room uses the peer's current connection afterwards. A peer that is gone
/// by then is not charged with a failure.
#[tokio::test]
async fn peer_is_resolved_again_after_waiting_for_room() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) =
        committee.make_random_checkpoints_with_transactions(3, None, 5);
    for reconnects in [true, false] {
        let peer = build_paginated_peer(&committee, &checkpoints, &contents, 1, 1, false);
        let peer_id = peer.peer_id();
        let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 2)]).await;
        let running = test_running_downloads(2);
        for _ in 0..3 {
            running.increment_count();
        }
        let mut fetch = client.content_fetch(&checkpoints[2]);
        fetch.running = Some(&running);
        let download = super::get_paginated_checkpoint_contents(&fetch, &client.store);
        tokio::pin!(download);
        assert!((&mut download).now_or_never().is_none());
        client.network.disconnect(peer_id).unwrap();
        if reconnects {
            client.network.connect(peer.local_addr()).await.unwrap();
        }
        running.decrement_count();
        running.room.notify_waiters();
        assert_eq!(download.await.is_some(), reconnects);
        let peer_heights = client.peer_heights.read().unwrap();
        assert!(
            peer_heights
                .scores
                .get(&peer_id)
                .is_none_or(|score| score.failures.is_empty())
        );
    }
}

/// The test above runs here for full contents.
#[tokio::test]
async fn full_contents_peer_is_resolved_again_after_waiting_for_room() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(3, None);
    for remaining in [false, true] {
        let first = build_contents_peer(&committee, &checkpoints, &contents, 1, Duration::ZERO);
        let second = build_contents_peer(&committee, &checkpoints, &contents, 3, Duration::ZERO);
        let client =
            HedgeTestClient::new(*checkpoints[0].digest(), &[(&first, 2), (&second, 2)]).await;
        {
            let mut peer_heights = client.peer_heights.write().unwrap();
            peer_heights.exploration_probability = 0.0;
            peer_heights.record_success(first.peer_id(), 1_000_000, Duration::from_secs(1));
        }
        let running = test_running_downloads(2);
        for _ in 0..3 {
            running.increment_count();
        }
        let mut fetch = client.content_fetch(&checkpoints[2]);
        fetch.running = Some(&running);
        let mut asked = HashSet::from([first.peer_id()]);
        let download = async {
            if remaining {
                fetch.remaining_peers(&asked).await.is_some()
            } else {
                asked.clear();
                matches!(
                    fetch.one_peer_at_a_time(&mut asked).await,
                    super::FullContentsDownload::Done(_)
                )
            }
        };
        tokio::pin!(download);
        assert!(
            timeout(Duration::from_millis(500), &mut download)
                .await
                .is_err()
        );
        client.network.disconnect(second.peer_id()).unwrap();
        client.network.connect(second.local_addr()).await.unwrap();
        running.decrement_count();
        running.room.notify_waiters();
        assert!(download.await);
        let peer_heights = client.peer_heights.read().unwrap();
        assert!(peer_heights.scores[&second.peer_id()].failures.is_empty());
    }
}

/// The default minimum timeout does not exceed a configured maximum.
#[tokio::test]
async fn default_minimum_timeout_respects_configured_maximum() {
    let config = StateSyncConfig {
        checkpoint_content_timeout_max_ms: Some(3_000),
        ..Default::default()
    };
    assert_eq!(
        config.checkpoint_content_timeout_min(),
        Duration::from_secs(3)
    );
    assert_eq!(
        StateSyncConfig::default().checkpoint_content_timeout_min(),
        Duration::from_secs(5)
    );
}

/// No early hedge goes out once full contents are too slow.
#[tokio::test]
async fn early_hedging_stops_when_full_contents_are_too_slow() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    for too_slow in [true, false] {
        let slow = build_contents_peer(
            &committee,
            &checkpoints,
            &contents,
            2,
            Duration::from_secs(30),
        );
        let fast = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
        let client =
            HedgeTestClient::new(*checkpoints[0].digest(), &[(&slow, 1), (&fast, 0)]).await;
        client.record_answers(slow.peer_id(), Duration::from_secs(20));
        client.record_answers(fast.peer_id(), Duration::from_millis(10));
        let hedge = super::ContentHedge {
            delay: Duration::from_secs(60),
            highest_synced: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let fetch = client.content_fetch(&checkpoints[1]);
        fetch
            .too_slow_for_full_contents
            .store(too_slow, std::sync::atomic::Ordering::Relaxed);
        let mut asked = HashSet::new();
        let download = fetch.hedged(&hedge, &mut asked);
        tokio::pin!(download);
        assert!(
            timeout(Duration::from_millis(500), &mut download)
                .await
                .is_err()
        );
        client.announce(fast.peer_id(), 1);
        let finished = timeout(Duration::from_secs(2), &mut download).await.is_ok();
        assert_eq!(finished, !too_slow);
    }
}

/// A response within its timeout counts as fast, and its peer has delivered contents recently.
#[tokio::test]
async fn fast_response_is_recorded() {
    let committee = CommitteeFixture::generate(rand::rngs::OsRng, 0, 4);
    let (checkpoints, contents, _, _) = committee.make_random_checkpoints(2, None);
    let peer = build_contents_peer(&committee, &checkpoints, &contents, 2, Duration::ZERO);
    let client = HedgeTestClient::new(*checkpoints[0].digest(), &[(&peer, 1)]).await;
    let running = test_running_downloads(16);
    let mut fetch = client.content_fetch(&checkpoints[1]);
    fetch.running = Some(&running);
    assert!(super::get_full_checkpoint_contents(fetch, &client.store, None).await);
    let responses = running.start_timeout.responses.lock().unwrap();
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].1, 0.0);
    let peer_heights = client.peer_heights.read().unwrap();
    assert!(peer_heights.has_recent_content_success(&peer.peer_id()));
}

#[tokio::test]
async fn content_success_ages_out() {
    let mut score = super::PeerScore::new(Duration::from_millis(50), 0.5);
    assert!(!score.has_recent_content_success());
    score.record_content_success();
    assert!(score.has_recent_content_success());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!score.has_recent_content_success());
}
