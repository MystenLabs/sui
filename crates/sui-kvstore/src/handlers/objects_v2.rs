// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use sui_indexer_alt_framework::pipeline::Processor;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::full_checkpoint_content::Checkpoint;
use sui_types::storage::ObjectKey;

use crate::bigtable::proto::bigtable::v2::mutate_rows_request::Entry;
use crate::handlers::BigTableProcessor;
use crate::object_status::removed_objects;
use crate::tables;

/// Pipeline that writes the `objects_v2` table: a row for every object version a transaction
/// outputs, and a tombstone for every object it deletes or wraps, each timestamped with
/// [`tables::checkpoint_cell_timestamp_ms`] of the checkpoint.
pub struct ObjectsV2Pipeline;

#[async_trait::async_trait]
impl Processor for ObjectsV2Pipeline {
    const NAME: &'static str = "kvstore_objects_v2";
    type Value = Entry;

    async fn process(&self, checkpoint: &Arc<Checkpoint>) -> anyhow::Result<Vec<Self::Value>> {
        let timestamp_ms = tables::checkpoint_cell_timestamp_ms(checkpoint.summary.sequence_number);
        let mut entries = vec![];
        for txn in &checkpoint.transactions {
            for object in txn.output_objects(&checkpoint.object_set) {
                entries.push(tables::make_entry(
                    tables::objects_v2::encode_key(&ObjectKey(object.id(), object.version())),
                    tables::objects::encode(object)?,
                    Some(timestamp_ms),
                ));
            }
            let transaction = txn.effects.transaction_digest();
            for (id, version, status) in removed_objects(&txn.effects) {
                entries.push(tables::make_entry(
                    tables::objects_v2::encode_key(&ObjectKey(id, version)),
                    tables::objects::encode_tombstone(status, transaction)?,
                    Some(timestamp_ms),
                ));
            }
        }
        Ok(entries)
    }
}

impl BigTableProcessor for ObjectsV2Pipeline {
    const TABLE: &'static str = tables::objects_v2::NAME;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bytes::Bytes;
    use futures::TryStreamExt;
    use sui_types::base_types::SequenceNumber;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use super::*;
    use crate::CheckpointSpan;
    use crate::ObjectStatus;
    use crate::bigtable::client::BigTableClient;
    use crate::bigtable::mock_server::MockBigtableServer;
    use crate::bigtable::proto::bigtable::v2::RowRange;
    use crate::bigtable::proto::bigtable::v2::row_range::EndKey;
    use crate::bigtable::proto::bigtable::v2::row_range::StartKey;
    use crate::tables::objects::ObjectVersionRow;
    use crate::tables::objects_v2::ObjectsV2Row;

    /// Checkpoints 0 to 3 of object 1's life: created in 0; transferred, wrapped and unwrapped
    /// in 1; transferred in 2; deleted in 3. The builder gives every checkpoint the same
    /// timestamp, as checkpoints split from one consensus commit have.
    fn history() -> Vec<Arc<Checkpoint>> {
        let mut builder = TestCheckpointBuilder::new(0)
            .start_transaction(0)
            .create_owned_object(1)
            .finish_transaction();
        let mut checkpoints = vec![builder.build_checkpoint()];
        builder = builder
            .start_transaction(0)
            .transfer_object(1, 1)
            .finish_transaction()
            .start_transaction(0)
            .wrap_object(1)
            .finish_transaction()
            .start_transaction(0)
            .unwrap_object(1)
            .finish_transaction();
        checkpoints.push(builder.build_checkpoint());
        builder = builder
            .start_transaction(1)
            .transfer_object(1, 0)
            .finish_transaction();
        checkpoints.push(builder.build_checkpoint());
        builder = builder
            .start_transaction(0)
            .delete_object(1)
            .finish_transaction();
        checkpoints.push(builder.build_checkpoint());
        checkpoints.into_iter().map(Arc::new).collect()
    }

    /// Each version of object 1 in [`history`], with the checkpoint that wrote it and its status.
    fn changes(checkpoints: &[Arc<Checkpoint>]) -> BTreeMap<u64, (u64, ObjectStatus)> {
        let id = TestCheckpointBuilder::derive_object_id(1);
        let mut changes = BTreeMap::new();
        for checkpoint in checkpoints {
            let sequence_number = checkpoint.summary.sequence_number;
            for txn in &checkpoint.transactions {
                for object in txn.output_objects(&checkpoint.object_set) {
                    if object.id() == id {
                        changes.insert(
                            object.version().value(),
                            (sequence_number, ObjectStatus::Live),
                        );
                    }
                }
                for (removed, version, status) in removed_objects(&txn.effects) {
                    if removed == id {
                        changes.insert(version.value(), (sequence_number, status));
                    }
                }
            }
        }
        changes
    }

    /// A read row as `(version, checkpoint, status)`.
    fn summary(version: SequenceNumber, row: &ObjectsV2Row) -> (u64, u64, ObjectStatus) {
        let status = match &row.row {
            ObjectVersionRow::Live(_) => ObjectStatus::Live,
            ObjectVersionRow::Tombstone(tombstone) => tombstone.status,
        };
        (version.value(), row.checkpoint, status)
    }

    /// Every row the pipeline writes carries the checkpoint that wrote it, so rewriting it, in any
    /// order and from any checkpoint's batch, leaves it as it was, although every checkpoint shares
    /// one timestamp. Reads bounded by a checkpoint see exactly the versions written by then: the
    /// newest at or below a version, from one forward single-row scan of the object's rows, and an
    /// exact version, from one multi-get, each with the server-side timestamp filter.
    #[tokio::test]
    async fn reads_see_the_versions_written_by_a_checkpoint() {
        let checkpoints = history();
        let changes = changes(&checkpoints);
        assert_eq!(changes.len(), 6, "{changes:?}");
        let id = TestCheckpointBuilder::derive_object_id(1);

        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();
        // Newest checkpoint first, then every checkpoint again, as overlapping indexers would.
        for checkpoint in checkpoints.iter().rev().chain(&checkpoints) {
            let entries = ObjectsV2Pipeline.process(checkpoint).await.unwrap();
            client
                .write_entries(
                    tables::objects_v2::NAME,
                    entries,
                    CheckpointSpan::single(checkpoint.summary.sequence_number),
                )
                .await
                .unwrap();
        }
        // Rows of the objects on both sides of `id`, so a read that ran past `id`'s rows would
        // find one.
        let neighbour_cells = tables::objects::encode_tombstone(
            ObjectStatus::Deleted,
            &sui_types::digests::TransactionDigest::random(),
        )
        .unwrap();
        for neighbour in [0, 2].map(TestCheckpointBuilder::derive_object_id) {
            assert!((neighbour < id) == (neighbour == TestCheckpointBuilder::derive_object_id(0)));
            for version in [SequenceNumber::MIN, SequenceNumber::MAX] {
                mock.insert_row_at(
                    tables::objects_v2::NAME,
                    tables::objects_v2::encode_key(&ObjectKey(neighbour, version)),
                    neighbour_cells.clone(),
                    0,
                )
                .await;
            }
        }
        mock.clear_read_rows_calls().await;

        let last_version = *changes.keys().last().unwrap();
        let checkpoint_bounds = std::iter::once(None).chain((0..=4).chain([u64::MAX]).map(Some));
        for written_by in checkpoint_bounds {
            let visible = |&(checkpoint, _): &(u64, ObjectStatus)| {
                written_by.is_none_or(|bound| checkpoint <= bound)
            };
            for version in 0..=last_version + 1 {
                let expected_newest = changes
                    .range(..=version)
                    .rev()
                    .find(|(_, change)| visible(change))
                    .map(|(version, (checkpoint, status))| (*version, *checkpoint, *status));
                for with_contents in [true, false] {
                    let newest = client
                        .get_newest_object_v2(id, version.into(), written_by, with_contents)
                        .await
                        .unwrap();
                    assert_eq!(
                        newest.as_ref().map(|(version, row)| summary(*version, row)),
                        expected_newest,
                        "newest at or below {version}, written by {written_by:?}",
                    );
                    if let Some((_, row)) = &newest {
                        assert_eq!(
                            matches!(row.row, ObjectVersionRow::Live(Some(_))),
                            with_contents && expected_newest.unwrap().2 == ObjectStatus::Live,
                        );
                    }
                }

                let expected_exact = changes
                    .get(&version)
                    .filter(|change| visible(change))
                    .map(|(checkpoint, status)| (version, *checkpoint, *status));
                let exact: Vec<_> = client
                    .get_objects_v2_rows_stream(
                        vec![ObjectKey(id, version.into())],
                        written_by,
                        true,
                    )
                    .await
                    .unwrap()
                    .try_collect()
                    .await
                    .unwrap();
                assert_eq!(
                    exact
                        .iter()
                        .map(|(key, row)| summary(key.1, row))
                        .collect::<Vec<_>>(),
                    Vec::from_iter(expected_exact),
                    "exactly {version}, written by {written_by:?}",
                );

                // One read each: two single-row forward scans (with and without contents) and
                // one multi-get, filtered by the bounding checkpoint's cell timestamps.
                let calls = mock.read_rows_calls().await;
                mock.clear_read_rows_calls().await;
                assert_eq!(calls.len(), 3, "{calls:?}");
                let filter = written_by
                    .map(|bound| (0, tables::checkpoint_cell_timestamps_end_micros(bound)));
                let key = |version: u64| {
                    Bytes::from(tables::objects_v2::encode_key(&ObjectKey(
                        id,
                        version.into(),
                    )))
                };
                for scan in &calls[..2] {
                    assert_eq!(scan.table, tables::objects_v2::NAME);
                    assert_eq!(scan.timestamp_range_micros, filter);
                    assert_eq!(scan.rows_limit, 1);
                    assert!(!scan.reversed);
                    assert_eq!(
                        scan.row_ranges,
                        vec![RowRange {
                            start_key: Some(StartKey::StartKeyClosed(key(version))),
                            end_key: Some(EndKey::EndKeyClosed(key(0))),
                        }],
                    );
                }
                assert_eq!(calls[2].table, tables::objects_v2::NAME);
                assert_eq!(calls[2].timestamp_range_micros, filter);
                assert!(calls[2].row_ranges.is_empty());
            }
        }
    }
}
