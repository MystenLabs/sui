// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::FileCompression;
use crate::RestoredObjects;
use crate::check_snapshot_protocol_version;
use crate::reader::{StateAccumulatorSender, StateSnapshotReaderV1};
use crate::uploader::StateSnapshotUploader;
use crate::writer::StateSnapshotWriterV1;
use fastcrypto::hash::MultisetHash;
use futures::StreamExt;
use futures::future::AbortHandle;
use indicatif::MultiProgress;
use prometheus::Registry;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use sui_config::object_storage_config::{ObjectStoreConfig, ObjectStoreType};
use sui_core::authority::authority_store_tables::AuthorityPerpetualTables;
use sui_core::checkpoints::CheckpointStore;
use sui_core::global_state_hasher::GlobalStateHasher;
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use sui_storage::object_store::ObjectStoreListExt;
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::global_state_hash::GlobalStateHash;
use sui_types::messages_checkpoint::ECMHLiveObjectSetDigest;
use sui_types::object::Object;
use sui_types::storage::RuntimeObjectResolver;
use tempfile::tempdir;
use tokio::sync::{mpsc, oneshot};

fn temp_dir() -> std::path::PathBuf {
    tempdir()
        .expect("Failed to open temporary directory")
        .keep()
}

pub fn insert_keys(
    db: &AuthorityPerpetualTables,
    total_unique_object_ids: u64,
) -> Result<(), anyhow::Error> {
    let ids = ObjectID::in_range(ObjectID::ZERO, total_unique_object_ids)?;
    for id in ids {
        let object = Object::immutable_with_id_for_testing(id);
        db.insert_object_test_only(object)?;
    }
    Ok(())
}

fn compare_live_objects(
    db1: &AuthorityPerpetualTables,
    db2: &AuthorityPerpetualTables,
    include_wrapped_tombstone: bool,
) -> Result<(), anyhow::Error> {
    let mut object_set_1 = HashSet::new();
    let mut object_set_2 = HashSet::new();
    for live_object in db1.iter_live_object_set(include_wrapped_tombstone) {
        object_set_1.insert(live_object.object_reference());
    }
    for live_object in db2.iter_live_object_set(include_wrapped_tombstone) {
        object_set_2.insert(live_object.object_reference());
    }
    assert_eq!(object_set_1, object_set_2);
    Ok(())
}

fn accumulate_live_object_set(
    perpetual_db: &AuthorityPerpetualTables,
    include_wrapped_tombstone: bool,
) -> GlobalStateHash {
    let mut acc = GlobalStateHash::default();
    perpetual_db
        .iter_live_object_set(include_wrapped_tombstone)
        .for_each(|live_object| {
            GlobalStateHasher::accumulate_live_object(&mut acc, &live_object);
        });
    acc
}

#[tokio::test]
async fn test_snapshot_basic() -> Result<(), anyhow::Error> {
    let db_path = temp_dir();
    let restored_db_path = temp_dir();
    let local = temp_dir().join("local_dir");
    let remote = temp_dir().join("remote_dir");
    let restored_local = temp_dir().join("local_dir_restore");
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(local),
        ..Default::default()
    };
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote),
        ..Default::default()
    };

    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        FileCompression::Zstd,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&db_path, None, None));
    insert_keys(&perpetual_db, 1000)?;
    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db, true).digest());
    snapshot_writer
        .write_internal(0, true, perpetual_db.clone(), root_accumulator)
        .await?;
    let local_store_restore_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(restored_local),
        ..Default::default()
    };
    let mut snapshot_reader = StateSnapshotReaderV1::new(
        0,
        &remote_store_config,
        &local_store_restore_config,
        NonZeroUsize::new(1).unwrap(),
        MultiProgress::new(),
        false, // skip_reset_local_store
        3,     // max_retries
        8,     // num_parallel_chunks
    )
    .await?;
    let restored_perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &restored_db_path,
        None,
        None,
    ));
    let (_abort_handle, abort_registration) = AbortHandle::new_pair();
    let (partials_sender, mut partials_receiver) = mpsc::channel(1);
    let (completion_sender, completion_receiver) = oneshot::channel();
    let accumulator = tokio::spawn(async move {
        let mut num_objects = 0;
        while let Some((_, partial_num_objects)) = partials_receiver.recv().await {
            num_objects += partial_num_objects;
        }
        num_objects
    });
    snapshot_reader
        .read(
            restored_perpetual_db.clone(),
            abort_registration,
            Some(StateAccumulatorSender {
                partials: partials_sender,
                completion: completion_sender,
            }),
        )
        .await?;
    completion_receiver.await?;
    assert_eq!(accumulator.await?, 1000);
    compare_live_objects(&perpetual_db, &restored_perpetual_db, true)?;
    Ok(())
}

#[tokio::test]
async fn test_snapshot_empty_db() -> Result<(), anyhow::Error> {
    let db_path = temp_dir();
    let restored_db_path = temp_dir();
    let local = temp_dir().join("local_dir");
    let remote = temp_dir().join("remote_dir");
    let restored_local = temp_dir().join("local_dir_restore");
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(local),
        ..Default::default()
    };
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote),
        ..Default::default()
    };
    let include_wrapped_tombstone =
        !ProtocolConfig::get_for_max_version_UNSAFE().simplified_unwrap_then_delete();
    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        FileCompression::Zstd,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&db_path, None, None));
    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db, true).digest());
    snapshot_writer
        .write_internal(0, true, perpetual_db.clone(), root_accumulator)
        .await?;
    let local_store_restore_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(restored_local),
        ..Default::default()
    };
    let mut snapshot_reader = StateSnapshotReaderV1::new(
        0,
        &remote_store_config,
        &local_store_restore_config,
        NonZeroUsize::new(1).unwrap(),
        MultiProgress::new(),
        false, // skip_reset_local_store
        3,     // max_retries
        8,     // num_parallel_chunks
    )
    .await?;
    let restored_perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &restored_db_path,
        None,
        None,
    ));
    let (_abort_handle, abort_registration) = AbortHandle::new_pair();
    snapshot_reader
        .read(restored_perpetual_db.clone(), abort_registration, None)
        .await?;
    compare_live_objects(
        &perpetual_db,
        &restored_perpetual_db,
        include_wrapped_tombstone,
    )?;
    Ok(())
}

#[tokio::test]
async fn test_archive_epoch_if_needed() -> Result<(), anyhow::Error> {
    let db_checkpoint_path = temp_dir().join("db_checkpoints");
    let staging_path = temp_dir().join("staging");
    let snapshot_store_path = temp_dir().join("snapshots");

    let snapshot_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(snapshot_store_path.clone()),
        ..Default::default()
    };

    let checkpoint_store = CheckpointStore::new_for_tests();
    let registry = Registry::new();
    let chain_identifier = sui_types::digests::get_testnet_chain_identifier();

    let uploader = StateSnapshotUploader::new(
        &db_checkpoint_path,
        &staging_path,
        snapshot_store_config.clone(),
        60,
        &registry,
        checkpoint_store,
        chain_identifier,
        30, // archive every 30 epochs
    )?;

    let store = snapshot_store_config.make()?;

    // Create test files for epoch 60 (divisible by 30)
    let epoch: u64 = 60;
    std::fs::create_dir_all(snapshot_store_path.join(format!("epoch_{}", epoch)))?;
    let test_files = vec![("1_1.obj", "object data"), ("MANIFEST", "manifest")];
    for (filename, content) in &test_files {
        let file_path = object_store::path::Path::from(format!("epoch_{}/{}", epoch, filename));
        sui_storage::object_store::util::put(&store, &file_path, bytes::Bytes::from(*content))
            .await?;
    }

    // Should archive epoch 60 (60 % 30 == 0)
    uploader.archive_epoch_if_needed(epoch).await?;
    for (filename, expected_content) in &test_files {
        let archive_path =
            object_store::path::Path::from(format!("archive/epoch_{}/{}", epoch, filename));
        let archived_content = sui_storage::object_store::util::get(&store, &archive_path).await?;
        assert_eq!(bytes::Bytes::from(*expected_content), archived_content);
    }

    // Should not archive epoch 61 (61 % 30 != 0)
    uploader.archive_epoch_if_needed(61).await?;
    let archive_path = object_store::path::Path::from("archive/epoch_61/");
    let mut objects = store.list_objects(Some(&archive_path)).await;
    assert!(
        objects.next().await.is_none(),
        "Should not archive epoch 61"
    );

    Ok(())
}

#[tokio::test]
async fn test_snapshot_restore_from_archive() -> Result<(), anyhow::Error> {
    let db_path = temp_dir();
    let restored_db_path = temp_dir();
    let local = temp_dir().join("local_dir");
    let remote = temp_dir().join("remote_dir");
    let restored_local = temp_dir().join("local_dir_restore");
    let local_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(local),
        ..Default::default()
    };
    let remote_store_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(remote.clone()),
        ..Default::default()
    };

    let snapshot_writer = StateSnapshotWriterV1::new(
        &local_store_config,
        &remote_store_config,
        FileCompression::Zstd,
        NonZeroUsize::new(1).unwrap(),
    )
    .await?;
    let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&db_path, None, None));
    insert_keys(&perpetual_db, 1000)?;
    let root_accumulator =
        ECMHLiveObjectSetDigest::from(accumulate_live_object_set(&perpetual_db, true).digest());
    snapshot_writer
        .write_internal(0, true, perpetual_db.clone(), root_accumulator)
        .await?;

    // Move snapshot to archive
    let remote_path = remote.join("epoch_0");
    let archive_path = remote.join("archive").join("epoch_0");
    std::fs::create_dir_all(archive_path.parent().unwrap())?;
    std::fs::rename(&remote_path, &archive_path)?;

    let local_store_restore_config = ObjectStoreConfig {
        object_store: Some(ObjectStoreType::File),
        directory: Some(restored_local),
        ..Default::default()
    };
    let mut snapshot_reader = StateSnapshotReaderV1::new(
        0,
        &remote_store_config,
        &local_store_restore_config,
        NonZeroUsize::new(1).unwrap(),
        MultiProgress::new(),
        false, // skip_reset_local_store
        3,     // max_retries
        8,     // num_parallel_chunks
    )
    .await?;
    let restored_perpetual_db = Arc::new(AuthorityPerpetualTables::open(
        &restored_db_path,
        None,
        None,
    ));
    let (_abort_handle, abort_registration) = AbortHandle::new_pair();
    snapshot_reader
        .read(restored_perpetual_db.clone(), abort_registration, None)
        .await?;
    compare_live_objects(&perpetual_db, &restored_perpetual_db, true)?;
    Ok(())
}

#[tokio::test]
async fn test_restored_objects_read_child_object() -> Result<(), anyhow::Error> {
    let db = AuthorityPerpetualTables::open(&temp_dir(), None, None);
    let parent = ObjectID::random();
    let child = ObjectID::random();
    let object = Object::with_object_owner_for_testing(child, parent);
    let version = object.version();
    db.insert_object_test_only(object.clone())?;
    let objects = RestoredObjects(&db);

    assert_eq!(
        objects.read_child_object(&parent, &child, version)?,
        Some(object.clone())
    );
    assert_eq!(
        objects.read_child_object(&parent, &child, SequenceNumber::MAX)?,
        Some(object)
    );
    assert_eq!(
        objects.read_child_object(
            &parent,
            &child,
            SequenceNumber::from_u64(version.value() - 1)
        )?,
        None
    );
    assert_eq!(
        objects.read_child_object(&parent, &ObjectID::random(), version)?,
        None
    );
    assert!(
        objects
            .read_child_object(&ObjectID::random(), &child, version)
            .is_err()
    );
    Ok(())
}

#[test]
fn test_check_snapshot_protocol_version() {
    for chain in [Chain::Mainnet, Chain::Testnet, Chain::Unknown] {
        check_snapshot_protocol_version(ProtocolVersion::MIN, chain).unwrap();
        check_snapshot_protocol_version(ProtocolVersion::MAX, chain).unwrap();
        let unsupported = ProtocolVersion::new(ProtocolVersion::MAX_ALLOWED.as_u64() + 1);
        let err = check_snapshot_protocol_version(unsupported, chain).unwrap_err();
        assert!(err.to_string().contains("does not support"));
    }
}
