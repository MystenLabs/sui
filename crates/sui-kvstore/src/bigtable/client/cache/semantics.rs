// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::fmt::Debug;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_types::base_types::{ObjectID, SequenceNumber, TransactionDigest};
use sui_types::object::{Object, Owner};
use sui_types::storage::{ObjectKey, PackagePublishKey};

use crate::bigtable::client::u64_be;
use crate::bigtable::mock_server::MockBigtableServer;
use crate::tables::objects::{ObjectTombstone, ObjectVersionRow};
use crate::tables::{
    self, checkpoints, epochs, objects, objects_v2, packages, packages_by_checkpoint,
    system_packages, transactions,
};
use crate::testing::{checkpoints_with_user_signatures, insert_checkpoint_rows};
use crate::{BigTableClient, KeyValueStoreReader, ObjectStatus, ScanDirection};

#[tokio::test]
async fn scans_without_a_single_certified_partition_bypass_the_cache() {
    use crate::bigtable::client::Read;

    let mut readers = Readers::new().await;
    let metrics = super::KvMetrics::new(&prometheus::Registry::new());
    readers.cached.metrics = Some(metrics.clone());
    readers.advance(crate::OBJECTS_V2_PIPELINE, 1, 10);
    readers.advance(crate::TRANSACTIONS_PIPELINE, 1, 10);
    let start = || Included(Bytes::from_static(&[1; 32]));
    let end = || Included(Bytes::from_static(&[2; 32]));
    let short = || Included(Bytes::from_static(&[1; 8]));
    for (table, lo, hi, multiple) in [
        (transactions::NAME, start(), end(), false),
        (objects_v2::NAME, start(), end(), false),
        (objects_v2::NAME, Unbounded, end(), false),
        (objects_v2::NAME, start(), Unbounded, false),
        (objects_v2::NAME, short(), start(), false),
        (objects_v2::NAME, start(), start(), true),
        (checkpoints::NAME, start(), end(), true),
    ] {
        let mut request = readers
            .cached
            .range_scan_request(table, lo, hi, 0, false, None);
        if multiple {
            let ranges = &mut request.rows.as_mut().unwrap().row_ranges;
            ranges.push(ranges[0].clone());
        }
        let bypass =
            metrics
                .cache_events
                .with_label_values(&[table, "scan", "uncertified", "bypass"]);
        let before = bypass.get();
        let attempts =
            metrics
                .cache_events
                .with_label_values(&[table, "scan", "uncertified", "physical"]);
        let bytes =
            metrics
                .cache_wire_bytes
                .with_label_values(&[table, "scan", "uncertified", "request"]);
        let previous_bytes = bytes.get();
        let latency = metrics
            .cache_latency
            .with_label_values(&[table, "scan", "uncertified"]);
        let previous_count = latency.get_sample_count();
        readers.mock.clear_read_rows_calls().await;
        for _ in 0..2 {
            let rows = readers
                .cached
                .typed_read(table, request.clone(), Read::Scan(Some(10)))
                .await
                .unwrap();
            assert!(rows.try_collect::<Vec<_>>().await.unwrap().is_empty());
        }
        assert_eq!(
            readers.mock.read_rows_requests().await.len(),
            2,
            "{request:?}"
        );
        assert_eq!(bypass.get() - before, 2);
        assert_eq!(attempts.get(), bypass.get());
        assert!(bytes.get() > previous_bytes);
        assert_eq!(latency.get_sample_count() - previous_count, 2);
    }
}

#[tokio::test]
async fn legacy_objects_and_protocol_configs_observe_rewrites() {
    let mut readers = Readers::new().await;
    for table in [objects::NAME, tables::protocol_configs::NAME] {
        let key = Bytes::from_static(b"key");
        readers.mock.clear_read_rows_calls().await;
        for value in [b"first".as_slice(), b"second"] {
            let value = Bytes::from_static(value);
            readers
                .mock
                .insert_row(table, key.clone(), [("v", value.clone())])
                .await;
            let rows = readers
                .cached
                .multi_get(table, vec![key.to_vec()], None)
                .await
                .unwrap();
            assert_eq!(
                rows,
                [(key.clone(), vec![(Bytes::from_static(b"v"), value)])]
            );
        }
        assert_eq!(readers.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn sequence_scans_join_using_transaction_progress() {
    use crate::bigtable::client::Read;
    use crate::tables::tx_seq_digest::{NAME, encode_key};

    let mut readers = Readers::new().await;
    // Checkpoint 100 certifies the first 200 transactions.
    readers.advance(crate::TX_SEQ_DIGEST_PIPELINE, 1, 100);
    let keys = [150, 151].map(encode_key);
    for key in &keys {
        readers
            .mock
            .insert_row(NAME, key.clone(), [("v", Bytes::from_static(b"x"))])
            .await;
    }
    let client = &mut readers.cached;
    let request = client.range_scan_request(
        NAME,
        Included(keys[0].clone().into()),
        Included(keys[1].clone().into()),
        2,
        false,
        None,
    );
    let gate = readers.mock.pause_next_read_rows(None).await;
    let first = client
        .typed_read(NAME, request.clone(), Read::Scan(Some(152)))
        .await
        .unwrap();
    gate.wait_for_arrival().await;
    let second = client
        .typed_read(NAME, request, Read::Scan(Some(152)))
        .await
        .unwrap();
    gate.release();
    for scan in [second, first] {
        let actual = scan
            .map_ok(|(key, _, _)| key.to_vec())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(actual, keys);
    }
    assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn tx_sequence_points_join_at_the_served_checkpoint_as_the_writer_advances() {
    use crate::tables::tx_seq_digest;
    let readers = Readers::new().await;
    let digest = TransactionDigest::new([7; 32]);
    readers
        .mock
        .insert_row(
            tx_seq_digest::NAME,
            tx_seq_digest::encode_key(42),
            tx_seq_digest::encode(&digest, 0, 0, 42),
        )
        .await;
    let mut client = readers.cached.clone().with_point_read_bound(90);
    readers.advance(crate::TX_SEQ_DIGEST_PIPELINE, 1, 100);
    let a = client.resolve_tx_digests_stream(vec![42]).await.unwrap();
    readers.advance(crate::TX_SEQ_DIGEST_PIPELINE, 1, 101);
    let b = client.resolve_tx_digests_stream(vec![42]).await.unwrap();
    for stream in [b, a] {
        assert_eq!(
            stream
                .map_ok(|row| row.digest)
                .try_collect::<Vec<_>>()
                .await
                .unwrap(),
            [digest]
        );
    }
    assert_eq!(readers.mock.read_rows_requests().await.len(), 1);
}

#[tokio::test]
async fn batch_identity_uses_the_admitted_bound_not_the_latest_writer_sample() {
    let readers = Readers::new().await;
    let keys = [90, 95].map(checkpoints::encode_key);
    let mut client = readers.cached.clone().with_point_read_bound(90);
    readers.advance(crate::CHECKPOINTS_PIPELINE, 1, 90);
    let gate = readers.mock.pause_next_read_rows(None).await;
    let first = client
        .multi_get_stream(checkpoints::NAME, keys.to_vec(), None)
        .await
        .unwrap();
    gate.wait_for_arrival().await;
    readers
        .mock
        .insert_row(
            checkpoints::NAME,
            keys[1].clone(),
            [("v", Bytes::from_static(b"95"))],
        )
        .await;
    readers.advance(crate::CHECKPOINTS_PIPELINE, 1, 100);
    let peer = client
        .multi_get_stream(checkpoints::NAME, keys.to_vec(), None)
        .await
        .unwrap();

    let mut fresh = client.with_point_read_bound(100);
    let rows = tokio::time::timeout(
        Duration::from_secs(5),
        fresh.multi_get(checkpoints::NAME, keys.to_vec(), None),
    )
    .await
    .expect("fresh batch waited for an uncertified absence")
    .unwrap();
    assert_eq!(
        rows,
        [(
            Bytes::from(keys[1].clone()),
            vec![(Bytes::from_static(b"v"), Bytes::from_static(b"95"))]
        )]
    );
    gate.release();
    for reader in [peer, first] {
        assert!(reader.try_collect::<Vec<_>>().await.unwrap().is_empty());
    }
    let calls = readers.mock.read_rows_requests().await;
    assert_eq!(calls.len(), 2);
    for request in calls {
        assert_eq!(request.rows.unwrap().row_keys, keys);
    }
}

#[tokio::test]
async fn dense_scans_skip_empty_intervals_between_point_hits() {
    use crate::bigtable::client::Read;
    use crate::tables::tx_seq_digest;

    let mut readers = Readers::new().await;
    for (table, encode) in [
        (
            checkpoints::NAME,
            checkpoints::encode_key as fn(u64) -> Vec<u8>,
        ),
        (tx_seq_digest::NAME, tx_seq_digest::encode_key),
    ] {
        let keys = [98, 99, 100, 101].map(encode);
        for key in &keys {
            readers
                .mock
                .insert_row(table, key.clone(), [("v", Bytes::from_static(b"x"))])
                .await;
        }
        let client = &mut readers.cached;
        client
            .multi_get(
                table,
                vec![keys[0].clone(), keys[1].clone(), keys[3].clone()],
                None,
            )
            .await
            .unwrap();
        readers.mock.clear_read_rows_calls().await;
        for reverse in [false, true] {
            let request = client.range_scan_request(
                table,
                Included(keys[0].clone().into()),
                Included(keys[3].clone().into()),
                4,
                reverse,
                None,
            );
            let actual = client
                .typed_read(table, request, Read::Scan(Some(101)))
                .await
                .unwrap()
                .map_ok(|(key, _, _)| key.to_vec())
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            let mut expected = keys.clone();
            if reverse {
                expected.reverse();
            }
            assert_eq!(actual, expected);
        }
        let calls = readers.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1, "{table}");
        assert_eq!(
            calls[0].row_ranges,
            [crate::bigtable::client::row_range(
                Excluded(keys[1].clone().into()),
                Excluded(keys[3].clone().into()),
            )]
        );
    }
}

#[tokio::test]
async fn points_reuse_bucket_scans_across_a_physical_order_reversal() {
    use crate::tables::tx_seq_digest;

    let mut readers = Readers::new().await;
    // Bucket 2 precedes bucket 1 in physical key order.
    let boundary = 2 * tx_seq_digest::FORWARD_BUCKET_SIZE;
    let range = boundary - 2..boundary + 2;
    for seq in range.clone() {
        let digest = TransactionDigest::new([seq as u8; 32]);
        readers
            .mock
            .insert_row(
                tx_seq_digest::NAME,
                tx_seq_digest::encode_key(seq),
                tx_seq_digest::encode(&digest, 0, 0, seq),
            )
            .await;
    }
    let client = &mut readers.cached;
    let checkpoints: Vec<_> = client
        .scan_tx_seq_digests_stream(range.clone(), ScanDirection::Descending, 4)
        .await
        .unwrap()
        .map_ok(|row| row.checkpoint_number)
        .try_collect()
        .await
        .unwrap();
    assert_eq!(checkpoints, range.clone().rev().collect::<Vec<_>>());
    readers.mock.clear_read_rows_calls().await;

    // The public multi-get also accepts keys shorter than a bucket prefix.
    let mut keys: Vec<_> = range.map(tx_seq_digest::encode_key).collect();
    keys.push(b"short".to_vec());
    let hits: Vec<_> = client
        .multi_get_stream(tx_seq_digest::NAME, keys, None)
        .await
        .unwrap()
        .and_then(|(key, _)| async move { tx_seq_digest::decode_key(&key) })
        .try_collect()
        .await
        .unwrap();
    assert_eq!(hits, [boundary, boundary + 1, boundary - 2, boundary - 1]);
    let requests = readers.mock.read_rows_requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].rows.as_ref().unwrap().row_keys,
        [Bytes::from_static(b"short")]
    );
}
struct Readers {
    mock: MockBigtableServer,
    server: tokio::task::JoinHandle<()>,
    uncached: BigTableClient,
    cached: BigTableClient,
    progress: Arc<Mutex<HashMap<&'static str, CommitterWatermark>>>,
}

impl Readers {
    async fn new() -> Self {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.unwrap();
        let uncached = BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .unwrap();
        let progress = Arc::new(Mutex::new(HashMap::new()));
        let samples = progress.clone();
        let cached = uncached
            .clone()
            .with_read_cache(256 << 20)
            .with_cache_progress(move |pipeline| samples.lock().unwrap().get(pipeline).copied());
        Self {
            mock,
            server,
            uncached,
            cached,
            progress,
        }
    }

    async fn insert_live_object(&self, id: ObjectID, version: SequenceNumber, checkpoint: u64) {
        let object = Object::with_id_owner_version_for_testing(
            id,
            version,
            Owner::AddressOwner(Default::default()),
        );
        self.mock
            .insert_row_at(
                objects_v2::NAME,
                objects_v2::encode_key(&ObjectKey(id, version)),
                objects::encode(&object).unwrap(),
                tables::checkpoint_cell_timestamp_micros(checkpoint).unwrap(),
            )
            .await;
    }

    fn advance(&self, pipeline: &'static str, epoch: u64, checkpoint: u64) {
        self.progress.lock().unwrap().insert(
            pipeline,
            CommitterWatermark {
                epoch_hi_inclusive: epoch,
                checkpoint_hi_inclusive: checkpoint,
                tx_hi: checkpoint * 2,
                timestamp_ms_hi_inclusive: checkpoint * 1000,
            },
        );
    }

    /// Leave only the cached client's physical reads in the mock's call log.
    async fn compare<T: Debug + PartialEq>(
        &mut self,
        read: impl AsyncFn(&mut BigTableClient) -> T,
    ) -> T {
        let expected = read(&mut self.uncached).await;
        self.mock.clear_read_rows_calls().await;
        let actual = read(&mut self.cached).await;
        assert_eq!(actual, expected);
        actual
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn epoch(client: &mut BigTableClient) -> (Option<u64>, Option<u64>) {
    let row = client.get_epoch(7).await.unwrap().unwrap();
    (row.start_checkpoint, row.end_checkpoint)
}

#[tokio::test]
async fn either_epoch_writer_can_lag_and_a_late_read_cannot_replace_the_sealed_row() {
    let start = (
        crate::EPOCH_START_PIPELINE,
        epochs::col::START_CHECKPOINT,
        81u64,
    );
    let end = (
        crate::EPOCH_END_PIPELINE,
        epochs::col::END_CHECKPOINT,
        99u64,
    );
    for (fast, slow, old_first) in [(start, end, false), (end, start, false), (start, end, true)] {
        let mut readers = Readers::new().await;
        let write = async |column, checkpoint: u64| {
            readers
                .mock
                .insert_row(
                    epochs::NAME,
                    epochs::encode_key(7),
                    [(column, u64_be(checkpoint))],
                )
                .await;
        };
        write(fast.1, fast.2).await;
        readers.advance(slow.0, 6, 80);
        readers.advance(fast.0, 8, 100);
        let partial = epoch(&mut readers.uncached).await;
        assert_eq!(epoch(&mut readers.cached).await, partial);
        readers.mock.clear_read_rows_calls().await;
        assert_eq!(epoch(&mut readers.cached).await, partial);
        assert!(readers.mock.read_rows_calls().await.is_empty());

        // The minimum stays at 80. Even so, the faster writer's progress requires a fresh read.
        readers.advance(fast.0, 8, 101);
        let gate = readers.mock.pause_next_read_rows(None).await;
        let mut clone = readers.cached.clone();
        let mut old = std::pin::pin!(epoch(&mut clone));
        tokio::select! {
            _ = gate.wait_for_arrival() => (),
            result = &mut old => panic!("reused a row before both writers sealed it: {result:?}"),
        }
        write(slow.1, slow.2).await;
        readers.advance(slow.0, 8, 102);
        let sealed = epoch(&mut readers.uncached).await;
        assert_eq!(sealed, (Some(81), Some(99)));
        readers.mock.clear_read_rows_calls().await;
        if !old_first {
            let fresh = tokio::time::timeout(Duration::from_secs(5), epoch(&mut readers.cached))
                .await
                .expect("sealed read joined an earlier mutable read");
            assert_eq!(fresh, sealed);
        }
        gate.release();
        assert_eq!(old.await, partial);
        assert_eq!(epoch(&mut readers.cached).await, sealed);
        assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
    }
}

#[tokio::test]
async fn transaction_protocol_version_does_not_join_an_uncertified_epoch_read() {
    use epochs::col::*;
    for partial in [false, true] {
        let readers = Readers::new().await;
        readers.advance(crate::EPOCH_START_PIPELINE, 6, 90);
        readers.advance(crate::EPOCH_END_PIPELINE, 7, 100);
        let key = epochs::encode_key(7);
        if partial {
            readers
                .mock
                .insert_row(epochs::NAME, key.clone(), [(EPOCH, u64_be(7))])
                .await;
        }
        let read = async || {
            readers
                .cached
                .clone()
                .with_point_read_bound(100)
                .get_epochs_filtered(&[7], Some(&[EPOCH, PROTOCOL_VERSION]))
                .await
                .unwrap()
                .pop()
                .and_then(|row| row.protocol_version)
        };
        let headers = readers.mock.pause_next_read_rows(None).await;
        let mut old = Box::pin(read());
        tokio::select! {
            _ = headers.wait_for_arrival() => (),
            _ = &mut old => panic!("expected held epoch read"),
        }
        readers
            .mock
            .insert_row(
                epochs::NAME,
                key,
                [(EPOCH, u64_be(7)), (PROTOCOL_VERSION, u64_be(48))],
            )
            .await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), read())
                .await
                .expect("joined the old epoch read"),
            Some(48)
        );
        headers.release();
        assert_eq!(old.await, None);
        assert_eq!(read().await, Some(48));
    }
}

#[tokio::test]
async fn an_unstarted_epoch_does_not_consume_registration_capacity() {
    let readers = Readers::new().await;
    readers.advance(crate::EPOCH_START_PIPELINE, 6, 90);
    readers.advance(crate::EPOCH_END_PIPELINE, 6, 90);
    let mut client = readers.cached.clone().with_point_read_bound(90);
    let gate = readers.mock.pause_next_read_rows(None).await;
    let mut pending = Box::pin(client.get_epochs_filtered(&[7], None));
    tokio::select! {
        _ = gate.wait_for_arrival() => (),
        _ = &mut pending => panic!("expected held epoch read"),
    }
    assert_eq!(
        readers.cached.cache.as_ref().unwrap().registrations(),
        (0, 0)
    );
    gate.release();
    assert!(pending.await.unwrap().is_empty());
}

#[tokio::test]
async fn a_mixed_epoch_batch_counts_each_epoch_by_its_certificate() {
    let mut readers = Readers::new().await;
    let metrics = super::KvMetrics::new(&prometheus::Registry::new());
    readers.cached.metrics = Some(metrics.clone());
    for pipeline in [crate::EPOCH_START_PIPELINE, crate::EPOCH_END_PIPELINE] {
        readers.advance(pipeline, 7, 100);
    }
    for epoch in [6, 7] {
        readers
            .mock
            .insert_row(
                epochs::NAME,
                epochs::encode_key(epoch),
                [(epochs::col::EPOCH, u64_be(epoch))],
            )
            .await;
    }
    for _ in 0..2 {
        let rows = readers
            .cached
            .get_epochs_filtered(&[6, 7], None)
            .await
            .unwrap();
        assert_eq!(
            rows.iter().map(|r| r.epoch).collect::<Vec<_>>(),
            [Some(6), Some(7)]
        );
    }
    for freshness in ["sealed", "active"] {
        for event in ["hit", "miss"] {
            assert_eq!(
                metrics
                    .cache_events
                    .with_label_values(&[epochs::NAME, "batch", freshness, event])
                    .get(),
                1,
                "{freshness} {event}"
            );
        }
    }
}

#[tokio::test]
async fn an_oversized_filter_reaches_bigtable_even_on_a_warm_row() {
    let mut readers = Readers::new().await;
    let key = transactions::encode_key(&TransactionDigest::new([9; 32]));
    readers
        .mock
        .insert_row(
            transactions::NAME,
            key.clone(),
            [("td", Bytes::from_static(b"data"))],
        )
        .await;
    let keys = vec![key.to_vec()];
    readers
        .cached
        .multi_get(transactions::NAME, keys.clone(), None)
        .await
        .unwrap();
    readers.mock.clear_read_rows_calls().await;
    let filter = BigTableClient::column_filter(&vec!["td"; 7000]);
    let _ = readers
        .cached
        .multi_get(transactions::NAME, keys, Some(filter))
        .await;
    assert_eq!(readers.mock.read_rows_requests().await.len(), 1);
}

#[tokio::test]
async fn epoch_projections_from_separate_mutable_reads_are_not_a_snapshot() {
    use epochs::col::*;
    let mut readers = Readers::new().await;
    readers.advance(crate::EPOCH_START_PIPELINE, 7, 90);
    readers.advance(crate::EPOCH_END_PIPELINE, 7, 90);
    let key = epochs::encode_key(7);
    readers
        .mock
        .insert_row(
            epochs::NAME,
            key.clone(),
            [(EPOCH, u64_be(7)), (START_CHECKPOINT, u64_be(81))],
        )
        .await;
    async fn projected(
        client: &mut BigTableClient,
        columns: &[&str],
    ) -> Vec<(Option<u64>, Option<u64>, Option<u64>, Option<Vec<u8>>)> {
        client
            .get_epochs_filtered(&[7], Some(columns))
            .await
            .unwrap()
            .into_iter()
            .map(|r| {
                (
                    r.epoch,
                    r.start_checkpoint,
                    r.end_checkpoint,
                    r.epoch_commitments,
                )
            })
            .collect()
    }
    readers
        .compare(async |client| projected(client, &[EPOCH, END_CHECKPOINT]).await)
        .await;
    // A write can be visible before its watermark advances.
    readers
        .mock
        .insert_row(
            epochs::NAME,
            key,
            [
                (END_CHECKPOINT, u64_be(99)),
                (EPOCH_COMMITMENTS, Bytes::new()),
            ],
        )
        .await;
    readers
        .compare(async |client| projected(client, &[START_CHECKPOINT]).await)
        .await;
    let all = readers
        .compare(async |client| projected(client, &[EPOCH, START_CHECKPOINT, END_CHECKPOINT]).await)
        .await;
    assert_eq!(all, [(Some(7), Some(81), Some(99), None)]);
    assert_eq!(readers.mock.read_rows_calls().await.len(), 1);

    readers.advance(crate::EPOCH_START_PIPELINE, 8, 100);
    readers.advance(crate::EPOCH_END_PIPELINE, 8, 100);
    readers
        .compare(async |client| projected(client, &[EPOCH_COMMITMENTS, TOTAL_STAKE]).await)
        .await;
    let empty = readers
        .compare(async |client| projected(client, &[EPOCH_COMMITMENTS]).await)
        .await;
    assert_eq!(empty, [(None, None, None, Some(vec![]))]);
    assert!(readers.mock.read_rows_calls().await.is_empty());
    let absent = readers
        .compare(async |client| projected(client, &[TOTAL_STAKE]).await)
        .await;
    assert!(absent.is_empty());
    assert!(readers.mock.read_rows_calls().await.is_empty());
}

#[tokio::test]
async fn immutable_projections_merge_and_misses_keep_the_requested_qualifiers() {
    use transactions::col::*;
    let mut readers = Readers::new().await;
    let digest = TransactionDigest::new([7; 32]);
    readers
        .mock
        .insert_row(
            transactions::NAME,
            transactions::encode_key(&digest),
            [
                (
                    CHECKPOINT_NUMBER,
                    Bytes::from(bcs::to_bytes(&95u64).unwrap()),
                ),
                (TIMESTAMP, Bytes::from(bcs::to_bytes(&1234u64).unwrap())),
            ],
        )
        .await;
    for (columns, miss) in [
        (&[CHECKPOINT_NUMBER, SIGNATURES][..], true),
        (&[TIMESTAMP, CHECKPOINT_NUMBER], true),
        (&[SIGNATURES, TIMESTAMP, CHECKPOINT_NUMBER], false),
        (&[SIGNATURES], false),
        (&[TIMESTAMP], false),
    ] {
        let rows = readers
            .compare(async |client| {
                client
                    .get_transactions_filtered(&[digest], Some(columns))
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|row| {
                        (
                            row.digest,
                            row.checkpoint_number,
                            row.timestamp,
                            row.signatures,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let calls = readers.mock.read_rows_calls().await;
        assert_eq!(calls.len(), usize::from(miss), "{columns:?}");
        if miss {
            let mut expected: Vec<_> = columns
                .iter()
                .map(|c| Bytes::copy_from_slice(c.as_bytes()))
                .collect();
            expected.sort();
            assert_eq!(calls[0].column_qualifiers.as_ref(), Some(&expected));
        }
        if columns == [SIGNATURES] {
            assert!(rows.is_empty());
        }
    }
}

#[tokio::test]
async fn pending_projection_proves_omissions_but_cannot_answer_unrequested_columns() {
    use transactions::col::*;
    let mut readers = Readers::new().await;
    readers.advance(crate::TRANSACTIONS_PIPELINE, 1, 10);
    readers.cached = readers.cached.clone().with_point_read_bound(10);
    let digest = TransactionDigest::new([7; 32]);
    readers
        .mock
        .insert_row(
            transactions::NAME,
            transactions::encode_key(&digest),
            [
                (TIMESTAMP, Bytes::from(bcs::to_bytes(&1234u64).unwrap())),
                (
                    CHECKPOINT_NUMBER,
                    Bytes::from(bcs::to_bytes(&7u64).unwrap()),
                ),
            ],
        )
        .await;
    let gate = readers.mock.pause_next_read_rows(None).await;
    let broad = readers
        .cached
        .multi_get_stream(
            transactions::NAME,
            vec![transactions::encode_key(&digest)],
            Some(BigTableClient::column_filter(&[SIGNATURES, TIMESTAMP])),
        )
        .await
        .unwrap();
    gate.wait_for_arrival().await;
    let independent = tokio::time::timeout(
        Duration::from_secs(5),
        readers
            .cached
            .get_transactions_filtered(&[digest], Some(&[CHECKPOINT_NUMBER])),
    )
    .await
    .expect("checkpoint joined a projection without it")
    .unwrap();
    assert_eq!(independent[0].checkpoint_number, 7);
    gate.release();
    let missing = readers
        .cached
        .get_transactions_filtered(&[digest], Some(&[SIGNATURES]))
        .await
        .unwrap();
    assert!(missing.is_empty());
    let rows = broad.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(
        rows[0].1,
        [(
            Bytes::from_static(TIMESTAMP.as_bytes()),
            Bytes::from(bcs::to_bytes(&1234u64).unwrap())
        )]
    );
    assert_eq!(readers.mock.read_rows_calls().await.len(), 2);
}

#[tokio::test]
async fn a_single_version_listing_and_point_share_a_pending_object_in_either_order() {
    for point_first in [true, false] {
        let readers = Readers::new().await;
        let id = ObjectID::from_single_byte(42);
        let version = SequenceNumber::from_u64(1);
        readers.insert_live_object(id, version, 1).await;
        readers.advance(crate::OBJECTS_V2_PIPELINE, 1, 90);
        let mut client = readers.cached.clone().with_point_read_bound(90);
        let mut peer = client.clone();
        let point = client.get_objects_v2_rows_stream(vec![ObjectKey(id, version)], None, true);
        let listing =
            peer.object_versions_v2_stream_at_checkpoint(id, version..=version, 1, false, true, 90);
        let (point, listing) = if point_first {
            (point.await.unwrap(), listing.await.unwrap())
        } else {
            let rows = listing.await.unwrap();
            (point.await.unwrap(), rows)
        };
        assert_eq!(
            listing
                .map_ok(|(v, _)| v)
                .try_collect::<Vec<_>>()
                .await
                .unwrap(),
            [version]
        );
        assert_eq!(
            point
                .map_ok(|(key, _)| key.1)
                .try_collect::<Vec<_>>()
                .await
                .unwrap(),
            [version]
        );
        assert_eq!(
            readers.mock.read_rows_requests().await.len(),
            1,
            "point_first={point_first}"
        );
    }
}

#[tokio::test]
async fn point_warmed_object_listings_seek_only_missing_versions() {
    let id = ObjectID::from_single_byte(42);
    let v = SequenceNumber::from_u64;
    for descending in [false, true] {
        let mut readers = Readers::new().await;
        for n in 254..=258 {
            readers.insert_live_object(id, v(n), n).await;
        }
        readers.advance(crate::OBJECTS_V2_PIPELINE, 1, 258);
        let keys = [254, 255, 257, 258]
            .into_iter()
            .map(|n| ObjectKey(id, v(n)))
            .collect();
        readers
            .cached
            .get_objects_v2_rows_stream(keys, None, true)
            .await
            .unwrap()
            .try_for_each(|_| async { Ok(()) })
            .await
            .unwrap();

        // A dense prefix, then a single hole, then a fully resident page.
        for (end, expected_reads) in [(255, 0), (258, 1), (258, 0)] {
            readers
                .compare(async |client| {
                    client
                        .object_versions_v2_stream_at_checkpoint(
                            id,
                            v(254)..=v(end),
                            5,
                            descending,
                            true,
                            258,
                        )
                        .await
                        .unwrap()
                        .map_ok(|(version, _)| version)
                        .try_collect::<Vec<_>>()
                        .await
                        .unwrap()
                })
                .await;
            let calls = readers.mock.read_rows_calls().await;
            assert_eq!(calls.len(), expected_reads);
            if let [call] = calls.as_slice() {
                assert_eq!(call.row_ranges.len(), 1);
                assert_eq!(
                    call.row_keys,
                    [Bytes::from(objects_v2::encode_key(&ObjectKey(id, v(256))))]
                );
            }
        }
    }
}

#[tokio::test]
async fn a_planned_version_does_not_wait_for_a_point_read_after_eviction() {
    let readers = Readers::new().await;
    let mut client = readers
        .cached
        .clone()
        .with_read_cache(1 << 20)
        .with_point_read_bound(90);
    let id = ObjectID::from_single_byte(42);
    let v = SequenceNumber::from_u64;
    readers.advance(crate::OBJECTS_V2_PIPELINE, 1, 90);
    for n in 1..=3 {
        readers.insert_live_object(id, v(n), n).await;
    }
    let list = async |mut client: BigTableClient| {
        client
            .object_versions_v2_stream_at_checkpoint(id, v(1)..=v(3), 3, false, true, 90)
            .await
            .unwrap()
    };
    list(client.clone())
        .await
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    let mut listing = list(client.clone()).await;
    assert_eq!(listing.try_next().await.unwrap().unwrap().0, v(1));
    let key = ObjectKey(id, v(2));
    let encoded = Bytes::from(objects_v2::encode_key(&key));
    client.cache.as_ref().unwrap().shards[0]
        .lock()
        .resident
        .evict_rows(objects_v2::NAME, &encoded, &encoded);
    readers.mock.clear_read_rows_calls().await;
    let gate = readers.mock.pause_next_read_rows(Some(0)).await;
    let point = client
        .get_objects_v2_rows_stream(vec![key], None, true)
        .await
        .unwrap();
    let point = tokio::spawn(point.map_ok(|(key, _)| key.1).try_collect::<Vec<_>>());
    tokio::time::timeout(Duration::from_secs(5), gate.wait_for_arrival())
        .await
        .unwrap();
    let rest = listing
        .map_ok(|(version, _)| version)
        .try_collect::<Vec<_>>();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), rest)
            .await
            .unwrap()
            .unwrap(),
        [v(2), v(3)]
    );
    gate.release();
    assert_eq!(point.await.unwrap().unwrap(), [v(2)]);
    assert_eq!(readers.mock.read_rows_requests().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projected_package_resume_shares_the_latest_gap_certificate() {
    use crate::bigtable::client::Read;

    let readers = Readers::new().await;
    let id = ObjectID::from_single_byte(42);
    let keys: Vec<Bytes> = (1..=7)
        .map(|n| packages::encode_key(id.as_ref(), n).into())
        .collect();
    for (i, key) in keys.iter().enumerate() {
        if i != 4 {
            readers
                .mock
                .insert_row(
                    packages::NAME,
                    key.clone(),
                    packages::encode(i as u64, id.as_ref(), false),
                )
                .await;
        }
    }
    let scan = async |mut client: BigTableClient, start: usize, end: usize, bound| {
        let request = client.range_scan_request(
            packages::NAME,
            Included(keys[start].clone()),
            Included(keys[end].clone()),
            0,
            false,
            Some(BigTableClient::column_filter(&[packages::col::CP])),
        );
        client
            .typed_read(packages::NAME, request, Read::Scan(Some(bound)))
            .await
            .unwrap()
            .map_ok(|(key, cells, _)| (key, cells))
            .boxed()
    };
    let expected = scan(readers.uncached.clone(), 0, 6, 90)
        .await
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    readers.advance(crate::PACKAGES_PIPELINE, 1, 90);
    let mut slow = scan(readers.cached.clone(), 0, 6, 90).await;
    let mut peer = scan(readers.cached.clone(), 0, 6, 90).await;
    let fast = scan(readers.cached.clone(), 0, 6, 90).await;
    assert_eq!(fast.try_collect::<Vec<_>>().await.unwrap(), expected);
    // Evict before either detached subscriber plans its remaining interval.
    readers.advance(crate::PACKAGES_PIPELINE, 1, 100);
    for shard in &readers.cached.cache.as_ref().unwrap().shards {
        shard
            .lock()
            .resident
            .evict_rows(packages::NAME, &keys[2], &keys[5]);
    }
    readers.mock.clear_read_rows_calls().await;
    let gate = readers.mock.pause_next_read_rows(Some(0)).await;
    for row in &expected[..2] {
        assert_eq!(&slow.try_next().await.unwrap().unwrap(), row);
        assert_eq!(&peer.try_next().await.unwrap().unwrap(), row);
    }
    let task = tokio::spawn(slow.try_collect::<Vec<_>>());
    tokio::time::timeout(Duration::from_secs(5), gate.wait_for_arrival())
        .await
        .unwrap();
    let peer = peer.try_collect::<Vec<_>>();
    futures::pin_mut!(peer);
    assert!(futures::poll!(&mut peer).is_pending());
    gate.release();
    let (task, peer) = tokio::join!(task, peer);
    assert_eq!(task.unwrap().unwrap(), expected[2..]);
    assert_eq!(peer.unwrap(), expected[2..]);

    // Only the resumed read could have certified the missing version through 100.
    let fresh = scan(readers.cached.clone(), 3, 5, 100).await;
    assert_eq!(fresh.try_collect::<Vec<_>>().await.unwrap(), expected[3..5]);
    assert_eq!(readers.mock.read_rows_requests().await.len(), 1);
}

#[tokio::test]
async fn identical_object_listings_join_across_writer_advances() {
    let readers = Readers::new().await;
    let id = ObjectID::from_single_byte(42);
    let open = async |mut client: BigTableClient, bound| {
        client
            .object_versions_v2_stream_at_checkpoint(
                id,
                SequenceNumber::from_u64(1)..=SequenceNumber::from_u64(3),
                3,
                false,
                true,
                bound,
            )
            .await
            .unwrap()
    };
    let v = SequenceNumber::from_u64;
    readers.insert_live_object(id, v(1), 80).await;
    readers.insert_live_object(id, v(3), 90).await;
    readers.advance(crate::OBJECTS_V2_PIPELINE, 1, 90);
    let gate = readers.mock.pause_next_read_rows(Some(0)).await;
    let first = open(readers.cached.clone(), 90).await;
    gate.wait_for_arrival().await;

    readers.insert_live_object(id, v(5), 95).await;
    readers.advance(crate::OBJECTS_V2_PIPELINE, 1, 100);
    let second = open(readers.cached.clone(), 90).await;
    let newer = open(readers.cached.clone(), 95).await;
    gate.release();
    for listing in [first, second, newer] {
        assert_eq!(
            listing
                .map_ok(|(version, _)| version)
                .try_collect::<Vec<_>>()
                .await
                .unwrap(),
            [v(1), v(3)]
        );
    }
    assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn package_aliases_bypass_filters_that_can_inspect_cell_versions() {
    use tables::packages_by_id;
    let mut readers = Readers::new().await;
    let id = ObjectID::from_single_byte(2);
    let key = packages_by_id::encode_key(id.as_ref());
    for time in [1000, 2000] {
        readers
            .mock
            .insert_row_at(
                packages_by_id::NAME,
                key.clone(),
                packages_by_id::encode(id.as_ref()),
                time,
            )
            .await;
        let rows = readers
            .cached
            .multi_get(
                packages_by_id::NAME,
                vec![key.to_vec()],
                Some(BigTableClient::keys_only_filter()),
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
    }
    assert_eq!(readers.mock.read_rows_requests().await.len(), 2);
}

#[tokio::test]
async fn a_package_alias_can_appear_ahead_of_the_admitted_checkpoint() {
    use tables::packages_by_id;
    let readers = Readers::new().await;
    readers.advance(crate::PACKAGES_BY_ID_PIPELINE, 1, 19);
    let storage = ObjectID::from_single_byte(2);
    let original = ObjectID::from_single_byte(1);
    let client = readers.cached.clone().with_point_read_bound(19);
    let lookup = async |mut client: BigTableClient| {
        client.get_package_original_ids(&[storage]).await.unwrap()
    };
    let gate = readers.mock.pause_next_read_rows(None).await;
    let mut old = Box::pin(lookup(client.clone()));
    tokio::select! {
        _ = gate.wait_for_arrival() => (),
        _ = &mut old => panic!("old lookup passed held headers"),
    }
    readers
        .mock
        .insert_row(
            packages_by_id::NAME,
            packages_by_id::encode_key(storage.as_ref()),
            packages_by_id::encode(original.as_ref()),
        )
        .await;
    readers.advance(crate::PACKAGES_BY_ID_PIPELINE, 1, 20);
    let expected = lookup(readers.uncached.clone()).await;
    assert_eq!(expected, [(storage, original)]);
    // A fresh caller is entitled to this mapping even if it will select an
    // older version. It must not subscribe to the missing mapping at 19.
    let mut fresh = Box::pin(lookup(client.clone()));
    assert!(futures::poll!(&mut fresh).is_pending());
    gate.release();
    assert!(old.await.is_empty());
    assert_eq!(fresh.await, expected);
    readers.mock.clear_read_rows_calls().await;
    assert_eq!(lookup(client).await, expected);
    assert!(readers.mock.read_rows_calls().await.is_empty());
}

#[tokio::test]
async fn only_checkpoint_bounded_object_listings_reuse_gaps() {
    let mut readers = Readers::new().await;
    let id = ObjectID::from_single_byte(42);
    let v = SequenceNumber::from_u64;
    for n in [1, 3] {
        readers.insert_live_object(id, v(n), n).await;
    }
    for (bound, descending, miss) in [
        (Some(20), false, true),
        (Some(21), true, false),
        (None, false, true),
    ] {
        if let Some(checkpoint) = bound {
            readers.advance(crate::OBJECTS_V2_PIPELINE, 1, checkpoint);
        }
        let rows = readers
            .compare(async |client| {
                let versions = v(1)..=v(3);
                let stream = match bound {
                    Some(cp) => {
                        client
                            .object_versions_v2_stream_at_checkpoint(
                                id, versions, 3, descending, true, cp,
                            )
                            .await
                    }
                    None => {
                        client
                            .object_versions_v2_stream(id, versions, 3, descending, true)
                            .await
                    }
                }
                .unwrap();
                stream
                    .map_ok(|(version, _)| version.value())
                    .try_collect::<Vec<_>>()
                    .await
                    .unwrap()
            })
            .await;
        assert_eq!(rows, if descending { [3, 1] } else { [1, 3] });
        assert_eq!(
            readers.mock.read_rows_calls().await.len(),
            usize::from(miss)
        );
    }
}

#[tokio::test]
async fn object_listing_without_sufficient_progress_does_not_pin_evicted_rows() {
    let mut readers = Readers::new().await;
    let metrics = super::KvMetrics::new(&prometheus::Registry::new());
    readers.cached.metrics = Some(metrics.clone());
    let outstanding = metrics.cache_bytes.with_label_values(&[
        objects_v2::NAME,
        "batch",
        "sealed",
        "outstanding",
    ]);
    let id = ObjectID::from_single_byte(42);
    let v = SequenceNumber::from_u64;
    let key = |n| objects_v2::encode_key(&ObjectKey(id, v(n)));
    for n in 1..=6 {
        readers.insert_live_object(id, v(n), n).await;
    }

    for progress in [None, Some(5)] {
        if let Some(checkpoint) = progress {
            readers.advance(crate::OBJECTS_V2_PIPELINE, 1, checkpoint);
        }
        let rows = readers
            .cached
            .multi_get(objects_v2::NAME, (1..=6).map(key).collect(), None)
            .await
            .unwrap();
        assert_eq!(rows.len(), 6);
        let mut listing = readers
            .cached
            .object_versions_v2_stream_at_checkpoint(id, v(1)..=v(6), 6, true, true, 6)
            .await
            .unwrap();
        assert_eq!(listing.try_next().await.unwrap().unwrap().0, v(6));
        let start = key(6).into();
        let end = key(1).into();
        for shard in &readers.cached.cache.as_ref().unwrap().shards {
            shard
                .lock()
                .resident
                .evict_rows(objects_v2::NAME, &start, &end);
        }
        assert_eq!(outstanding.get(), 0.0, "progress: {progress:?}");
        let remaining = listing
            .map_ok(|(version, _)| version.value())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(remaining, [5, 4, 3, 2, 1]);
    }
}

#[tokio::test]
async fn latest_search_populates_immutable_points_but_never_certifies_filtered_gaps() {
    let mut readers = Readers::new().await;
    readers.advance(crate::OBJECTS_V2_PIPELINE, 10, 300);
    let id = ObjectID::from_single_byte(42);
    let version = SequenceNumber::from_u64;
    readers.insert_live_object(id, version(1), 100).await;
    readers.insert_live_object(id, version(2), 200).await;
    let client = &mut readers.cached;
    let scan = client
        .get_latest_object_v2_for_point_cache(id, 100)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scan.0, version(1));
    assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
    readers.mock.clear_read_rows_calls().await;

    let point = async |client: &mut BigTableClient, v| {
        client
            .get_objects_v2_rows_stream(vec![ObjectKey(id, version(v))], None, true)
            .await
            .unwrap()
            .try_next()
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(point(client, 1).await.1, scan.1);
    assert!(readers.mock.read_rows_calls().await.is_empty());

    // The search skipped v2 only because of its checkpoint. An unfiltered point
    // lookup still has to read it. An empty search can't mask v1 either.
    assert_eq!(point(client, 2).await.1.checkpoint, 200);
    assert!(
        client
            .get_latest_object_v2_for_point_cache(id, 99)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(point(client, 1).await.1, scan.1);
    assert_eq!(readers.mock.read_rows_calls().await.len(), 2);

    // A point alone cannot identify the latest version, even at the same bound.
    assert_eq!(
        client
            .get_latest_object_v2_for_point_cache(id, 100)
            .await
            .unwrap(),
        Some(scan)
    );
    assert_eq!(readers.mock.read_rows_calls().await.len(), 3);
}

#[tokio::test]
async fn newest_object_reuses_only_the_proven_timestamp_interval_and_version_ceiling() {
    let mut readers = Readers::new().await;
    readers.advance(crate::OBJECTS_V2_PIPELINE, 10, 1500);
    let id = ObjectID::from_single_byte(42);
    let v = SequenceNumber::from_u64;
    let key = |version| objects_v2::encode_key(&ObjectKey(id, v(version)));
    let removed_by = TransactionDigest::new([3; 32]);
    for (version, cp) in [(1, 200), (2, 800)] {
        readers.insert_live_object(id, v(version), cp).await;
    }
    readers
        .mock
        .insert_row_at(
            objects_v2::NAME,
            key(3),
            objects::encode_tombstone(ObjectStatus::Wrapped, &removed_by).unwrap(),
            tables::checkpoint_cell_timestamp_micros(1001).unwrap(),
        )
        .await;

    for (ceiling, bound, contents, expected, miss) in [
        (3, Some(1000), false, Some((2, 800)), true),
        (3, Some(800), false, Some((2, 800)), false),
        (3, Some(999), false, Some((2, 800)), false),
        (3, Some(1000), true, Some((2, 800)), true),
        (3, Some(1001), true, Some((3, 1001)), true),
        (3, Some(799), true, Some((1, 200)), true),
        (3, Some(199), true, None, true),
        (1, Some(1000), true, Some((1, 200)), true),
        (3, None, true, Some((3, 1001)), true),
        (3, None, true, Some((3, 1001)), true),
    ] {
        let result = readers
            .compare(async |client| {
                client
                    .get_newest_object_v2(id, v(ceiling), bound, contents)
                    .await
                    .unwrap()
            })
            .await;
        assert_eq!(
            result
                .as_ref()
                .map(|(version, row)| (version.value(), row.checkpoint)),
            expected
        );
        if let Some((version, row)) = result {
            if version == v(3) {
                assert_eq!(
                    row.row,
                    ObjectVersionRow::Tombstone(ObjectTombstone {
                        status: ObjectStatus::Wrapped,
                        transaction: Some(removed_by)
                    })
                );
            } else {
                assert_eq!(
                    row.row.into_live().map(|o| o.version()),
                    contents.then_some(version)
                );
            }
        }
        let calls = readers.mock.read_rows_calls().await;
        assert_eq!(
            calls.len(),
            usize::from(miss),
            "{ceiling}, {bound:?}, {contents}"
        );
        if miss {
            assert_eq!(calls[0].rows_limit, 1);
            assert_eq!(
                calls[0].timestamp_range_micros,
                bound.map(|cp| (0, tables::checkpoint_cell_timestamps_end_micros(cp)))
            );
        }
    }
    for (bound, contents, versions) in [
        (1000, false, &[2][..]),
        (1001, false, &[3, 2]),
        (1001, true, &[3, 2]),
        (1001, true, &[3, 2]),
    ] {
        let rows = readers
            .compare(async |client| {
                client
                    .get_objects_v2_rows_stream(
                        vec![ObjectKey(id, v(3)), ObjectKey(id, v(2))],
                        Some(bound),
                        contents,
                    )
                    .await
                    .unwrap()
                    .try_collect::<Vec<_>>()
                    .await
                    .unwrap()
            })
            .await;
        assert_eq!(
            rows.iter()
                .map(|(key, _)| key.1.value())
                .collect::<Vec<_>>(),
            versions
        );
    }
    assert!(readers.mock.read_rows_calls().await.is_empty());
}

#[tokio::test]
async fn checkpoint_key_search_proves_only_the_gap_before_its_first_match() {
    use tables::object_versions_by_checkpoint as index;
    let mut readers = Readers::new().await;
    readers.advance(crate::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE, 1, 12);
    let id = ObjectID::from_single_byte(11);
    for (cp, status) in [(5, ObjectStatus::Live), (9, ObjectStatus::Deleted)] {
        readers
            .mock
            .insert_row(
                index::NAME,
                index::encode_key(&id, cp),
                index::encode(SequenceNumber::from_u64(cp), status),
            )
            .await;
    }
    for (cp, expected, miss) in [
        (12, Some(9), true),
        (10, Some(9), false),
        (8, Some(5), true),
        (4, None, true),
        (3, None, false),
    ] {
        let result = readers
            .compare(async |client| {
                client
                    .get_object_version_at_checkpoint(id, cp)
                    .await
                    .unwrap()
            })
            .await;
        assert_eq!(result.map(|(v, _)| v.value()), expected);
        assert_eq!(
            readers.mock.read_rows_calls().await.len(),
            usize::from(miss),
            "checkpoint {cp}"
        );
    }
}

#[cfg(target_pointer_width = "64")]
#[tokio::test]
async fn oversized_package_limits_are_not_unbounded_reads() {
    let mut readers = Readers::new().await;
    let id = ObjectID::from_single_byte(1);
    let upper = Included(PackagePublishKey {
        checkpoint: 10,
        original_id: id,
        version: 1,
    });
    for client in [&mut readers.cached, &mut readers.uncached] {
        for result in [
            client
                .get_package_versions(id, 10, 1..2, usize::MAX, false)
                .await,
            client
                .get_packages_by_checkpoint_range(Unbounded, upper, usize::MAX, false)
                .await,
        ] {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("limit exceeds i64")
            );
        }
    }
    assert!(readers.mock.read_rows_calls().await.is_empty());
}

#[tokio::test]
async fn ascending_package_listing_propagates_faults_only_until_it_crosses_the_bound() {
    use crate::bigtable::mock_server::{ReadRowsFault, ReadRowsInterruption};

    let mut readers = Readers::new().await;
    readers.advance(crate::PACKAGES_PIPELINE, 1, 30);
    for (id, bound) in [(1, 10), (2, 20)] {
        let id = ObjectID::from_single_byte(id);
        for version in 1..=3 {
            readers
                .mock
                .insert_row(
                    packages::NAME,
                    packages::encode_key(id.as_ref(), version),
                    packages::encode(version * 10, id.as_ref(), false),
                )
                .await;
        }

        // The last complete row at checkpoint 20 rules out further matches only at bound 10.
        for client in [&mut readers.cached, &mut readers.uncached] {
            readers
                .mock
                .interrupt_next_read_rows(ReadRowsInterruption {
                    after_rows: 2,
                    fault: ReadRowsFault::Fail(tonic::Status::invalid_argument("broken suffix")),
                })
                .await;
            let result = client.get_package_versions(id, bound, 1..4, 4, false).await;
            if bound == 10 {
                let rows = result.unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].package_version, 1);
            } else {
                let status = result.unwrap_err().downcast::<tonic::Status>().unwrap();
                assert_eq!(status.code(), tonic::Code::InvalidArgument);
                assert_eq!(status.message(), "broken suffix");
            }
        }
    }
}

#[tokio::test]
async fn a_cached_package_past_the_bound_needs_no_suffix_read() {
    let mut readers = Readers::new().await;
    readers.advance(crate::PACKAGES_PIPELINE, 1, 30);
    let id = ObjectID::from_single_byte(1);
    for version in 1..=3 {
        readers
            .mock
            .insert_row(
                packages::NAME,
                packages::encode_key(id.as_ref(), version),
                packages::encode(version * 10, id.as_ref(), false),
            )
            .await;
    }
    let warm = readers
        .cached
        .get_package_versions(id, 30, 1..3, 2, false)
        .await
        .unwrap();
    assert_eq!(warm.len(), 2);
    let cache = readers.cached.cache.as_ref().unwrap().clone();
    let starts = cache.started_scans();
    let result = readers
        .cached
        .get_package_versions(id, 10, 1..4, 3, false)
        .await
        .unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].package_version, 1);
    assert_eq!(cache.started_scans(), starts);
}

async fn seed_package_versions(readers: &Readers, id: ObjectID) {
    for version in 1..=5 {
        let cp = version * 10;
        readers
            .mock
            .insert_row(
                packages::NAME,
                packages::encode_key(id.as_ref(), version),
                packages::encode(cp, id.as_ref(), false),
            )
            .await;
        readers
            .mock
            .insert_row(
                packages_by_checkpoint::NAME,
                packages_by_checkpoint::encode_key(cp, id.as_ref(), version),
                packages_by_checkpoint::encode(),
            )
            .await;
    }
}

#[tokio::test]
async fn package_listing_membership_depends_on_the_publication_filter() {
    let mut readers = Readers::new().await;
    readers.advance(crate::PACKAGES_PIPELINE, 1, 50);
    readers.advance(crate::PACKAGES_BY_CHECKPOINT_PIPELINE, 1, 50);
    let id = ObjectID::from_single_byte(1);
    seed_package_versions(&readers, id).await;
    for (bound, descending, limit, expected, miss) in [
        (30, true, 2, &[3, 2][..], true),
        (30, true, 2, &[3, 2], false),
        (30, true, 6, &[3, 2, 1], true),
        (40, true, 2, &[4, 3], true),
        (9, true, 6, &[], true),
        (9, true, 6, &[], false),
        (40, false, 6, &[1, 2, 3, 4], true),
        (20, false, 6, &[1, 2], false),
    ] {
        let list = async |client: &mut BigTableClient| {
            client
                .get_package_versions(id, bound, 1..6, limit, descending)
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.package_version)
                .collect::<Vec<_>>()
        };
        readers.mock.clear_read_rows_calls().await;
        assert_eq!(list(&mut readers.uncached).await, expected);
        assert_eq!(list(&mut readers.cached).await, expected);
        let requests = readers.mock.read_rows_requests().await;
        assert_eq!(
            requests.len(),
            1 + usize::from(miss),
            "{bound}, {descending}, {limit}"
        );
        if miss {
            assert_eq!(requests[1].reversed, descending);
            assert_eq!(requests[1].filter, requests[0].filter);
        }
    }
    let cursor = |version| PackagePublishKey {
        checkpoint: version * 10,
        original_id: id,
        version,
    };
    for descending in [true, false] {
        let versions = readers
            .compare(async |client| {
                client
                    .get_packages_by_checkpoint_range(
                        Excluded(cursor(1)),
                        Included(cursor(4)),
                        4,
                        descending,
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|p| p.package_version)
                    .collect::<Vec<_>>()
            })
            .await;
        assert_eq!(versions, if descending { [4, 3, 2] } else { [2, 3, 4] });
        if !descending {
            assert!(readers.mock.read_rows_calls().await.is_empty());
        }
    }
}

#[tokio::test]
async fn warm_package_versions_seek_only_real_holes_and_the_tail() {
    let id = ObjectID::from_single_byte(1);
    for certified in [false, true] {
        let mut readers = Readers::new().await;
        seed_package_versions(&readers, id).await;
        if certified {
            readers.advance(crate::PACKAGES_PIPELINE, 1, 50);
        }
        for versions in [1..3, 4..6] {
            let rows = readers
                .cached
                .get_package_versions(id, 50, versions, 2, false)
                .await
                .unwrap();
            assert_eq!(rows.len(), 2);
        }
        if certified {
            readers.advance(crate::PACKAGES_PIPELINE, 1, 51);
        }
        let versions = readers
            .compare(async |client| {
                client
                    .get_package_versions(id, 51, 1..7, 6, false)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|p| p.package_version)
                    .collect::<Vec<_>>()
            })
            .await;
        assert_eq!(versions, [1, 2, 3, 4, 5]);
        let calls = readers.mock.read_rows_calls().await;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].row_ranges.len(), 2);
    }
}

#[tokio::test]
async fn warm_package_index_pages_do_not_request_a_range_per_marker() {
    let id = ObjectID::from_single_byte(1);
    let mut counts = Vec::new();
    for certified in [false, true] {
        let mut readers = Readers::new().await;
        seed_package_versions(&readers, id).await;
        for checkpoint in [50, 51] {
            if certified {
                readers.advance(crate::PACKAGES_BY_CHECKPOINT_PIPELINE, 1, checkpoint);
            }
            let upper = Included(PackagePublishKey {
                checkpoint,
                original_id: ObjectID::MAX,
                version: u64::MAX,
            });
            let versions = readers
                .compare(async |client| {
                    client
                        .get_packages_by_checkpoint_range(Unbounded, upper, 4, false)
                        .await
                        .unwrap()
                        .into_iter()
                        .map(|p| p.package_version)
                        .collect::<Vec<_>>()
                })
                .await;
            assert_eq!(versions, [1, 2, 3, 4]);
            let calls = readers.mock.read_rows_calls().await;
            counts.push(
                calls
                    .iter()
                    .filter(|call| call.table == packages_by_checkpoint::NAME)
                    .map(|call| call.row_ranges.len())
                    .collect::<Vec<_>>(),
            );
        }
    }
    assert_eq!(counts, [vec![1], vec![1], vec![1], vec![]]);
}

#[tokio::test]
async fn unbounded_package_listing_sees_publications_ahead_of_progress() {
    let mut readers = Readers::new().await;
    readers.advance(crate::PACKAGES_BY_CHECKPOINT_PIPELINE, 1, 90);
    let list = async |client: &mut BigTableClient| {
        client
            .get_packages_by_checkpoint_range(Unbounded, Unbounded, 10, false)
            .await
            .unwrap()
            .into_iter()
            .map(|package| package.cp_sequence_number)
            .collect::<Vec<_>>()
    };
    assert!(readers.compare(list).await.is_empty());

    let id = ObjectID::from_single_byte(42);
    readers
        .mock
        .insert_row(
            packages::NAME,
            packages::encode_key(id.as_ref(), 1),
            packages::encode(95, id.as_ref(), false),
        )
        .await;
    readers
        .mock
        .insert_row(
            packages_by_checkpoint::NAME,
            packages_by_checkpoint::encode_key(95, id.as_ref(), 1),
            packages_by_checkpoint::encode(),
        )
        .await;
    assert_eq!(readers.compare(list).await, [95]);
}

#[tokio::test]
async fn system_package_point_reads_see_upgrades() {
    let mut readers = Readers::new().await;
    let key = system_packages::encode_key(ObjectID::from_single_byte(2).as_ref());
    for checkpoint in [1, 2] {
        readers
            .mock
            .insert_row(
                system_packages::NAME,
                key.clone(),
                system_packages::encode(checkpoint),
            )
            .await;
        readers.advance(crate::SYSTEM_PACKAGES_PIPELINE, 0, checkpoint);
        let rows = readers
            .compare(async |client| {
                client
                    .multi_get(system_packages::NAME, vec![key.clone()], None)
                    .await
                    .unwrap()
            })
            .await;
        assert_eq!(rows[0].1[0].1, u64_be(checkpoint));
    }
}

#[tokio::test]
async fn package_listings_do_not_join_scans_from_before_publication() {
    let id = ObjectID::from_single_byte(42);
    for pipeline in [crate::PACKAGES_PIPELINE, crate::SYSTEM_PACKAGES_PIPELINE] {
        let readers = Readers::new().await;
        let listed = async |mut client: BigTableClient, checkpoint| {
            if pipeline == crate::SYSTEM_PACKAGES_PIPELINE {
                client.get_system_package_ids().await.unwrap().contains(&id)
            } else {
                client
                    .get_package_versions(id, checkpoint, 1..3, 2, false)
                    .await
                    .unwrap()
                    .iter()
                    .any(|row| row.package_version == 1)
            }
        };
        readers.advance(pipeline, 1, 90);
        let gate = readers.mock.pause_next_read_rows(None).await;
        let mut old = std::pin::pin!(listed(readers.cached.clone(), 90));
        tokio::select! {
            _ = gate.wait_for_arrival() => {}
            result = &mut old => panic!("expected a pending listing, got {result}"),
        }

        if pipeline == crate::SYSTEM_PACKAGES_PIPELINE {
            readers
                .mock
                .insert_row(
                    system_packages::NAME,
                    system_packages::encode_key(id.as_ref()),
                    system_packages::encode(95),
                )
                .await;
        } else {
            readers
                .mock
                .insert_row(
                    packages::NAME,
                    packages::encode_key(id.as_ref(), 1),
                    packages::encode(95, id.as_ref(), false),
                )
                .await;
        }
        readers.advance(pipeline, 1, 100);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), listed(readers.cached.clone(), 100))
                .await
                .expect("new listing waited for a pre-publication scan")
        );
        gate.release();
        assert!(!old.await);
        assert_eq!(readers.mock.read_rows_calls().await.len(), 2);
    }
}

#[tokio::test]
async fn system_package_coverage_expires_when_the_writer_advances() {
    let mut readers = Readers::new().await;
    for checkpoint in [1, 2] {
        let id = ObjectID::from_single_byte(checkpoint as u8);
        readers
            .mock
            .insert_row(
                system_packages::NAME,
                system_packages::encode_key(id.as_ref()),
                system_packages::encode(checkpoint),
            )
            .await;
        readers.advance(crate::SYSTEM_PACKAGES_PIPELINE, 0, checkpoint);
        let ids = readers
            .compare(async |client| client.get_system_package_ids().await.unwrap())
            .await;
        assert_eq!(ids.last(), Some(&id));
        assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
        assert_eq!(readers.cached.get_system_package_ids().await.unwrap(), ids);
        assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
    }
}

#[tokio::test]
async fn malformed_projected_cell_is_cached_until_the_reader_is_replaced() {
    let mut readers = Readers::new().await;
    let digest = TransactionDigest::new([8; 32]);
    let key = transactions::encode_key(&digest);
    readers
        .mock
        .insert_row(
            transactions::NAME,
            key.clone(),
            [(transactions::col::TIMESTAMP, Bytes::from_static(&[1]))],
        )
        .await;
    let error = readers
        .compare(async |client| {
            client
                .get_transaction_timestamps(&[digest])
                .await
                .unwrap_err()
                .to_string()
        })
        .await;
    readers
        .mock
        .insert_row(
            transactions::NAME,
            key,
            [(
                transactions::col::TIMESTAMP,
                Bytes::from(bcs::to_bytes(&789u64).unwrap()),
            )],
        )
        .await;
    readers.mock.clear_read_rows_calls().await;
    let cached = readers
        .cached
        .get_transaction_timestamps(&[digest])
        .await
        .unwrap_err();
    assert_eq!(cached.to_string(), error);
    assert!(readers.mock.read_rows_calls().await.is_empty());

    readers.cached = readers.cached.clone().with_read_cache(1 << 20);
    let repaired = readers
        .compare(async |client| client.get_transaction_timestamps(&[digest]).await.unwrap())
        .await;
    assert_eq!(repaired, [(digest, 789)]);
    assert_eq!(readers.mock.read_rows_calls().await.len(), 1);
}

#[tokio::test]
async fn dense_scan_checks_cached_interior_and_trailing_gaps() {
    async fn scan(client: &mut BigTableClient) -> (Vec<u64>, Option<String>) {
        let mut stream = client
            .scan_checkpoints_stream(0..2, ScanDirection::Ascending, 2, None)
            .await
            .unwrap();
        let mut prefix = vec![];
        loop {
            match stream.try_next().await {
                Ok(Some((n, _))) => prefix.push(n),
                Ok(None) => return (prefix, None),
                Err(error) => return (prefix, Some(error.to_string())),
            }
        }
    }
    let checkpoints = checkpoints_with_user_signatures();
    for missing in [0, 1] {
        let mut readers = Readers::new().await;
        readers.advance(crate::CHECKPOINTS_PIPELINE, 0, 1);
        insert_checkpoint_rows(&readers.mock, &checkpoints[1 - missing]).await;
        let (prefix, failure) = readers.compare(scan).await;
        assert_eq!(prefix, if missing == 0 { vec![] } else { vec![0] });
        assert!(
            failure
                .as_ref()
                .unwrap()
                .contains(&format!("dense row {missing}"))
        );
        assert_eq!(readers.compare(scan).await, (prefix, failure));
        assert!(readers.mock.read_rows_calls().await.is_empty());
    }
}

#[tokio::test]
async fn checkpoint_reconstruction_checks_cached_inputs() {
    let mut readers = Readers::new().await;
    let [checkpoint, other] = checkpoints_with_user_signatures();
    insert_checkpoint_rows(&readers.mock, &checkpoint).await;
    // Both cells decode, but the reconstructed digest is wrong.
    let mut summary = checkpoint.summary.data().clone();
    summary.content_digest = *other.contents.digest();
    readers
        .mock
        .insert_row(
            checkpoints::NAME,
            checkpoints::encode_key(0),
            [(
                checkpoints::col::SUMMARY,
                Bytes::from(bcs::to_bytes(&summary).unwrap()),
            )],
        )
        .await;
    let digest = checkpoint.transactions[0].transaction.digest();
    readers
        .mock
        .insert_row(
            transactions::NAME,
            transactions::encode_key(&digest),
            [(
                transactions::col::SIGNATURES,
                Bytes::from(bcs::to_bytes(&checkpoint.transactions[1].signatures).unwrap()),
            )],
        )
        .await;
    let error = readers
        .compare(async |client| format!("{:#}", client.get_checkpoints(&[0]).await.unwrap_err()))
        .await;
    assert!(error.contains("rebuilt contents have digest"), "{error}");
    let repeated = readers
        .compare(async |client| format!("{:#}", client.get_checkpoints(&[0]).await.unwrap_err()))
        .await;
    assert_eq!(repeated, error);
    assert!(readers.mock.read_rows_calls().await.is_empty());
}
