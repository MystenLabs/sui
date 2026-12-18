// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};
use sui_kvstore::CheckpointSpan;
use sui_kvstore::ObjectStatus;
use sui_kvstore::testing::{
    BigTableEmulator, INSTANCE_ID, create_tables, require_bigtable_emulator,
};
use sui_kvstore::{BigTableClient, KeyValueStoreReader, tables};
use sui_types::base_types::{ObjectID, SequenceNumber};
use sui_types::object::Object;
use sui_types::storage::ObjectKey;

#[tokio::test]
async fn test_get_latest_object_bounds_scan() -> Result<()> {
    require_bigtable_emulator();
    let emulator = tokio::task::spawn_blocking(BigTableEmulator::start)
        .await
        .context("spawn_blocking panicked")??;
    create_tables(emulator.host(), INSTANCE_ID).await?;

    let mut client =
        BigTableClient::new_local(emulator.host().to_string(), INSTANCE_ID.to_string())
            .await
            .context("Failed to create BigTable client")?;

    // Create two random object IDs and ensure B < A lexicographically.
    let mut id_a = ObjectID::random();
    let mut id_b = ObjectID::random();
    if id_a < id_b {
        std::mem::swap(&mut id_a, &mut id_b);
    }
    assert!(id_b < id_a);

    let obj_b = Object::immutable_with_id_for_testing(id_b);
    let key_b = ObjectKey(id_b, obj_b.version());

    // Write object B to the objects table, but do NOT write A.
    let cells = tables::objects::encode(&obj_b)?;
    let entry = tables::make_entry(tables::objects::encode_key(&key_b), cells, None);
    client
        .write_entries(
            tables::objects::NAME,
            vec![entry],
            CheckpointSpan::single(0),
        )
        .await?;

    // Query for the latest version of A (which does not exist).
    // The prefix boundary of our fix should prevent the scan from bleeding backward into B's keys!
    let latest_a = client.get_latest_object(&id_a).await?;
    assert!(
        latest_a.is_none(),
        "Querying missing object A returned a value! (likely bled into B)"
    );

    // Query for the latest version of B (which does exist).
    let latest_b = client.get_latest_object(&id_b).await?;
    assert!(
        latest_b.is_some(),
        "Querying existing object B returned None!"
    );
    let found_obj = latest_b.unwrap();
    assert_eq!(found_obj.id(), id_b);

    Ok(())
}

/// A checkpoint-index lookup reads only its own object's rows: a missing object resolves to
/// nothing at every checkpoint, though its neighbours on both sides have rows at the first and
/// last checkpoints, and an object with rows resolves to its newest row at or below the
/// checkpoint.
#[tokio::test]
async fn object_version_at_checkpoint_stays_within_its_object() -> Result<()> {
    require_bigtable_emulator();
    let emulator = tokio::task::spawn_blocking(BigTableEmulator::start)
        .await
        .context("spawn_blocking panicked")??;
    create_tables(emulator.host(), INSTANCE_ID).await?;

    let mut client =
        BigTableClient::new_local(emulator.host().to_string(), INSTANCE_ID.to_string())
            .await
            .context("Failed to create BigTable client")?;

    let missing = ObjectID::from_single_byte(0x42);
    let neighbours = [
        ObjectID::from_single_byte(0x41),
        ObjectID::from_single_byte(0x43),
    ];
    // Each neighbour's version at each checkpoint is the checkpoint plus one, so a result names
    // the row it came from.
    let checkpoints = [0, 10, u64::MAX];
    let mut entries = vec![];
    for id in neighbours {
        for checkpoint in checkpoints {
            entries.push(tables::make_entry(
                tables::object_versions_by_checkpoint::encode_key(&id, checkpoint),
                tables::object_versions_by_checkpoint::encode(
                    SequenceNumber::from_u64(checkpoint.saturating_add(1)),
                    ObjectStatus::Live,
                ),
                None,
            ));
        }
    }
    client
        .write_entries(
            tables::object_versions_by_checkpoint::NAME,
            entries,
            CheckpointSpan::single(0),
        )
        .await?;

    for checkpoint in [0, 1, 10, 11, u64::MAX - 1, u64::MAX] {
        assert_eq!(
            client
                .get_object_version_at_checkpoint(missing, checkpoint)
                .await?,
            None,
            "index read at checkpoint {checkpoint} bled into a neighbour",
        );
        let newest = checkpoints
            .into_iter()
            .filter(|&c| c <= checkpoint)
            .max()
            .expect("a neighbour row at checkpoint 0");
        for id in neighbours {
            assert_eq!(
                client
                    .get_object_version_at_checkpoint(id, checkpoint)
                    .await?,
                Some((
                    SequenceNumber::from_u64(newest.saturating_add(1)),
                    ObjectStatus::Live,
                )),
                "{id} at checkpoint {checkpoint}",
            );
        }
    }

    Ok(())
}

/// Against BigTable's own filter semantics, `objects_v2` reads see only the rows written by
/// their checkpoint: the timestamp-range filter drops the rows written later before `rows_limit`
/// counts, so a single-row scan from a version down lands on the newest version written by then,
/// and a multi-get leaves out a version written later. Listings of the object's versions in a
/// range, forward scans for descending order and reversed scans for ascending order, return the
/// versions in the range in order, up to the limit. The scans stay within the object, whose
/// neighbours on both sides have rows at the first and last versions.
#[tokio::test]
async fn objects_v2_reads_are_bounded_by_the_writing_checkpoint() -> Result<()> {
    require_bigtable_emulator();
    let emulator = tokio::task::spawn_blocking(BigTableEmulator::start)
        .await
        .context("spawn_blocking panicked")??;
    create_tables(emulator.host(), INSTANCE_ID).await?;
    let mut client =
        BigTableClient::new_local(emulator.host().to_string(), INSTANCE_ID.to_string())
            .await
            .context("Failed to create BigTable client")?;

    let id = ObjectID::from_single_byte(0x42);
    let neighbours = [
        ObjectID::from_single_byte(0x41),
        ObjectID::from_single_byte(0x43),
    ];
    // (version, checkpoint, live): a version per checkpoint, the last a deletion.
    let history = [
        (2, 1, true),
        (4, 3, true),
        (5, 3, true),
        (7, 6, true),
        (9, 8, false),
    ];
    let entry = |id: ObjectID, version: u64, checkpoint: u64, live: bool| -> Result<_> {
        let key = ObjectKey(id, SequenceNumber::from_u64(version));
        let cells = if live {
            tables::objects::encode(&Object::with_id_owner_version_for_testing(
                id,
                key.1,
                sui_types::object::Owner::AddressOwner(sui_types::base_types::SuiAddress::ZERO),
            ))?
            .to_vec()
        } else {
            tables::objects::encode_tombstone(
                ObjectStatus::Deleted,
                &sui_types::digests::TransactionDigest::random(),
            )?
            .to_vec()
        };
        Ok(tables::make_entry(
            tables::objects_v2::encode_key(&key),
            cells,
            Some(tables::checkpoint_cell_timestamp_ms(checkpoint)),
        ))
    };
    let mut entries = vec![];
    for (version, checkpoint, live) in history {
        entries.push(entry(id, version, checkpoint, live)?);
    }
    for neighbour in neighbours {
        for version in [0, u64::MAX] {
            entries.push(entry(neighbour, version, 0, true)?);
        }
    }
    // Written twice: a rewrite of a row carries the same cells at the same timestamp.
    for _ in 0..2 {
        client
            .write_entries(
                tables::objects_v2::NAME,
                entries.clone(),
                CheckpointSpan::single(0),
            )
            .await?;
    }

    // What a read returned for a row: its version, writing checkpoint, and whether it is a live
    // object with contents, a live object read as its key alone, or a tombstone.
    let summary = |version: SequenceNumber, row: &tables::objects_v2::ObjectsV2Row| {
        let kind = match &row.row {
            tables::objects::ObjectVersionRow::Live(Some(_)) => "live",
            tables::objects::ObjectVersionRow::Live(None) => "live key",
            tables::objects::ObjectVersionRow::Tombstone(_) => "tombstone",
        };
        (version.value(), row.checkpoint, kind)
    };
    let checkpoint_bounds = std::iter::once(None).chain((0..=9).chain([u64::MAX]).map(Some));
    for written_by in checkpoint_bounds {
        let visible = |checkpoint: u64| written_by.is_none_or(|bound| checkpoint <= bound);
        for version in 0..=10 {
            for with_contents in [true, false] {
                let expected = |&(changed, checkpoint, live): &(u64, u64, bool)| {
                    let kind = match (live, with_contents) {
                        (true, true) => "live",
                        (true, false) => "live key",
                        (false, _) => "tombstone",
                    };
                    (changed, checkpoint, kind)
                };
                let expected_newest = history
                    .iter()
                    .rev()
                    .find(|(changed, checkpoint, _)| *changed <= version && visible(*checkpoint))
                    .map(expected);
                let newest = client
                    .get_newest_object_v2(
                        id,
                        SequenceNumber::from_u64(version),
                        written_by,
                        with_contents,
                    )
                    .await?
                    .map(|(found, row)| summary(found, &row));
                assert_eq!(
                    newest, expected_newest,
                    "newest at or below {version}, written by {written_by:?}, \
                     contents {with_contents}"
                );

                let expected_exact = history
                    .iter()
                    .find(|(changed, checkpoint, _)| *changed == version && visible(*checkpoint))
                    .map(|entry| {
                        (
                            ObjectKey(id, SequenceNumber::from_u64(version)),
                            expected(entry),
                        )
                    });
                let exact: Vec<_> = futures::TryStreamExt::try_collect(
                    client
                        .get_objects_v2_rows_stream(
                            vec![ObjectKey(id, SequenceNumber::from_u64(version))],
                            written_by,
                            with_contents,
                        )
                        .await?,
                )
                .await?;
                assert_eq!(
                    exact
                        .iter()
                        .map(|(key, row)| (*key, summary(key.1, row)))
                        .collect::<Vec<_>>(),
                    Vec::from_iter(expected_exact),
                    "exactly {version}, written by {written_by:?}, contents {with_contents}"
                );
            }
        }
    }

    let bounds = [0, 2, 3, 5, 6, 9, 10, u64::MAX];
    for start in bounds {
        for end in bounds.into_iter().filter(|end| *end >= start) {
            for limit in [1, 2, 10] {
                for descending in [false, true] {
                    let mut expected: Vec<_> = history
                        .iter()
                        .filter(|(version, _, _)| (start..=end).contains(version))
                        .map(|(version, _, live)| (*version, *live))
                        .collect();
                    if descending {
                        expected.reverse();
                    }
                    expected.truncate(limit);
                    for with_contents in [true, false] {
                        let context = format!(
                            "{start}..={end}, limit {limit}, descending {descending}, \
                             with contents {with_contents}"
                        );
                        let listed: Vec<_> = futures::TryStreamExt::try_collect(
                            client
                                .object_versions_v2_stream(
                                    id,
                                    SequenceNumber::from_u64(start)..=SequenceNumber::from_u64(end),
                                    limit,
                                    descending,
                                    with_contents,
                                )
                                .await?,
                        )
                        .await?;
                        let listed: Vec<_> = listed
                            .into_iter()
                            .map(|(version, row)| {
                                let live = match row {
                                    tables::objects::ObjectVersionRow::Live(object) => {
                                        assert_eq!(object.is_some(), with_contents, "{context}");
                                        true
                                    }
                                    tables::objects::ObjectVersionRow::Tombstone(_) => false,
                                };
                                (version.value(), live)
                            })
                            .collect();
                        assert_eq!(listed, expected, "{context}");
                    }
                }
            }
        }
    }

    Ok(())
}
