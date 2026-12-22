// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! BigTable-backed bitmap index scans.
//!
//! Generic DNF query planning and ordered bucket-stream merge-joins live in
//! `sui_inverted_index::bitmap_query`. This module only knows how to scan one
//! BigTable dimension key into the generic `(bucket_id, RoaringBitmap)` stream
//! shape.

use std::ops::Bound;
use std::ops::Range;

use crate::handlers::BitmapIndexProcessor;
use crate::handlers::EventBitmapV2Processor;
use crate::handlers::TransactionBitmapV2Processor;
use crate::tables;
use crate::tables::BitmapSchema;
use crate::tables::event_bitmap_index;
use crate::tables::transaction_bitmap_index;
use anyhow::Context;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use roaring::RoaringBitmap;
use sui_inverted_index::BitmapBucketSource;
use sui_inverted_index::BitmapQuery;
use sui_inverted_index::BitmapScanMetrics;
use sui_inverted_index::BucketStream;
use sui_inverted_index::IndexDimension;
use sui_inverted_index::ScanDirection;
use sui_inverted_index::ScanStop;
use sui_inverted_index::SkipPolicy;
use sui_inverted_index::WatermarkPacing;
use sui_inverted_index::Watermarked;
use sui_inverted_index::dense_universe_buckets;
use sui_inverted_index::event_seq;

use super::BigTableClient;
use super::cache::Facts;
use super::cache::Partition;
use super::cache::Policy;
use super::cache::Projection;
use super::cache::Refresh;
use super::cache::Stamp;

/// Identifies which inverted-index table a `BitmapQuery` evaluates against.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct BitmapIndexSpec {
    pub table_name: &'static str,
    pub schema: BitmapSchema,
    pub bucket_size: u64,
    pub bucket_id_width: usize,
    pub bitmap_column: &'static str,
}

impl BitmapIndexSpec {
    /// The transaction bitmap index table of `schema`.
    pub const fn tx(schema: BitmapSchema) -> Self {
        Self {
            table_name: transaction_bitmap_index::table_name(schema),
            schema,
            bucket_size: transaction_bitmap_index::BUCKET_SIZE,
            bucket_id_width: transaction_bitmap_index::BUCKET_ID_WIDTH,
            bitmap_column: transaction_bitmap_index::col::BITMAP,
        }
    }

    /// The event bitmap index table of `schema`.
    pub const fn event(schema: BitmapSchema) -> Self {
        Self {
            table_name: event_bitmap_index::table_name(schema),
            schema,
            bucket_size: event_bitmap_index::BUCKET_SIZE,
            bucket_id_width: event_bitmap_index::BUCKET_ID_WIDTH,
            bitmap_column: event_bitmap_index::col::BITMAP,
        }
    }

    fn is_transaction_index(&self) -> bool {
        matches!(
            self.table_name,
            transaction_bitmap_index::NAME | transaction_bitmap_index::NAME_V2
        )
    }

    fn cache_policy(
        self,
        client: &BigTableClient,
        end: u64,
        end_bucket: u64,
        end_row: &Bytes,
        dimension_key: &[u8],
    ) -> Option<Policy> {
        let (writer, required, sealed) = if self == Self::tx(BitmapSchema::V2) {
            let writer = client.cache_progress(TransactionBitmapV2Processor::NAME)?;
            (
                writer,
                end,
                TransactionBitmapV2Processor::is_sealed(end_bucket, writer),
            )
        } else if self == Self::event(BitmapSchema::V2) {
            let writer = client.cache_progress(EventBitmapV2Processor::NAME)?;
            (
                writer,
                end.div_ceil(u64::from(event_seq::MAX_EVENTS_PER_TX)),
                EventBitmapV2Processor::is_sealed(end_bucket, writer),
            )
        } else {
            return None;
        };

        // The writer must cover the entire half-open range. Every bucket before
        // the last is then sealed, and the evaluator clips the last to `end`.
        if required > writer.tx_hi {
            return None;
        }
        let mut policy = Policy::immutable(Projection::Columns(vec![Bytes::from_static(
            self.bitmap_column.as_bytes(),
        )]));
        // V2 starts both bounds with the same tag and value. The value may itself contain '#'.
        policy.partition = Partition::Prefix(dimension_key.len());
        policy.adjacent = Some(consecutive_buckets);
        policy.retention = Some(super::cache::LAZY_RETENTION);
        if !sealed {
            let stamp = Stamp::Bounded {
                observed: writer.tx_hi,
                required,
            };
            policy.overrides.insert(
                end_row.clone(),
                Facts {
                    row: stamp,
                    gap: stamp,
                },
            );
        }
        Some(policy)
    }

    fn encode_row_key(&self, dimension_key: &[u8], bucket_id: u64) -> Vec<u8> {
        let mut key = Vec::new();
        tables::encode_bitmap_row_key_into(
            &mut key,
            self.schema,
            self.bucket_id_width,
            dimension_key,
            bucket_id,
        );
        key
    }
}

#[derive(Clone)]
pub struct BigTableBitmapSource {
    client: BigTableClient,
    spec: BitmapIndexSpec,
    leaf_limit: i64,
}

impl BigTableBitmapSource {
    pub fn new(client: BigTableClient, spec: BitmapIndexSpec) -> Self {
        Self {
            client,
            spec,
            leaf_limit: 0,
        }
    }

    /// Evaluate a query with one budget for the evaluator and its leaf reads.
    /// A leaf can consume the entire budget plus the bucket that distinguishes
    /// SCAN_LIMIT from natural exhaustion.
    pub fn eval_bitmap_query_stream(
        mut self,
        query: BitmapQuery,
        range: Range<u64>,
        direction: ScanDirection,
        budget: u64,
        policy: SkipPolicy,
        pacing: WatermarkPacing,
        on_metrics: impl FnOnce(BitmapScanMetrics) + Send + 'static,
    ) -> BoxStream<'static, Result<Watermarked<u64>, ScanStop>> {
        let bucket_size = self.spec.bucket_size;
        self.leaf_limit = i64::try_from(budget.saturating_add(1)).unwrap_or(0);
        sui_inverted_index::eval_bitmap_query_stream(
            self,
            query,
            range,
            bucket_size,
            direction,
            budget,
            policy,
            pacing,
            on_metrics,
        )
    }
}

impl BitmapBucketSource for BigTableBitmapSource {
    fn scan_bucket_stream(
        &self,
        dimension_key: Vec<u8>,
        range: Range<u64>,
        direction: ScanDirection,
    ) -> BucketStream {
        // The tx universe is dense (every tx_seq in range is real), so it is
        // synthesized here rather than stored; see `IndexDimension::TxUniverse`.
        // Gated on the tx table: the key is only ever produced by the tx filter
        // layer, and in event-space a dense universe would be semantically wrong.
        if self.spec.is_transaction_index()
            && dimension_key.first() == Some(&IndexDimension::TxUniverse.tag_byte())
        {
            return futures::stream::iter(
                dense_universe_buckets(range, self.spec.bucket_size, direction).map(Ok),
            )
            .boxed();
        }
        scan_bucket_stream(
            self.client.clone(),
            dimension_key,
            range,
            self.spec,
            direction,
            self.leaf_limit,
        )
    }
}

/// Stream a single bitmap-index dimension's buckets in order, one
/// `RoaringBitmap` per bucket with **relative** bit positions.
fn scan_bucket_stream(
    mut client: BigTableClient,
    dimension_key: Vec<u8>,
    range: Range<u64>,
    spec: BitmapIndexSpec,
    direction: ScanDirection,
    leaf_limit: i64,
) -> BucketStream {
    async_stream::try_stream! {
        if range.is_empty() {
            return;
        }
        let start_bucket = range.start / spec.bucket_size;
        let end_bucket = (range.end - 1) / spec.bucket_size;
        #[cfg(feature = "testing")]
        let gate = client.before_bitmap_bucket.as_ref().map(|gate| (gate.clone(), dimension_key.clone()));

        let start_row = Bytes::from(spec.encode_row_key(&dimension_key, start_bucket));
        let end_row = Bytes::from(spec.encode_row_key(&dimension_key, end_bucket));
        let cached = client.cache.as_ref().and_then(|cache| {
            let policy = spec.cache_policy(&client, range.end, end_bucket, &end_row, &dimension_key)?;
            Some((cache, policy))
        });
        // Rows without a bitmap are not buckets. Exclude them before applying
        // the evaluator's bound so they cannot make the stream end early.
        let (limit, filter) = if cached.is_some() {
            (leaf_limit, Some(BigTableClient::column_filter(&[spec.bitmap_column])))
        } else {
            (0, None)
        };
        let request = client.range_scan_request(
            spec.table_name,
            Bound::Included(start_row),
            Bound::Included(end_row),
            limit,
            !direction.is_ascending(),
            filter,
        );
        let stream = match cached {
            Some((cache, policy)) => {
                let refresh = policy.overrides.keys().next().cloned().map(|key| {
                    std::sync::Arc::new(move |client: &BigTableClient, previous: &Policy| {
                        let next = spec.cache_policy(client, range.end, end_bucket, &key, &dimension_key)?;
                        (next.overrides != previous.overrides).then_some(next)
                    }) as Refresh
                });
                cache.read_with_refresh(&client, spec.table_name, request, policy, refresh).left_stream()
            }
            None => {
                let stats = super::cache::Stats::bypass(&client, spec.table_name, &request);
                client.timestamped_read_rows_stream_with_stats(request, spec.table_name, stats).await?.right_stream()
            }
        };
        futures::pin_mut!(stream);

        while let Some(row) = stream.next().await {
            let (row_key, cells, _) = row?;
            let Some(bitmap_bytes) = cells
                .iter()
                .find(|(col, _)| col.as_ref() == spec.bitmap_column.as_bytes())
                .map(|(_, v)| v)
            else {
                continue;
            };

            // The evaluator charges the raw bucket even when clipping removes all bits.
            let bucket = decode_bucket(&row_key, bitmap_bytes)?;
            #[cfg(feature = "testing")]
            if let Some((gate, key)) = &gate {
                gate(key, bucket.0).await;
            }
            yield bucket;
        }
    }
    .boxed()
}

fn consecutive_buckets(left: &[u8], right: &[u8]) -> bool {
    let (Ok((a, first)), Ok((b, second))) = (bucket_key(left), bucket_key(right)) else {
        return false;
    };
    left.len() == right.len() && a == b && first.checked_add(1) == Some(second)
}

fn bucket_key(row_key: &[u8]) -> anyhow::Result<(&[u8], u64)> {
    let hash_pos = row_key
        .iter()
        .rposition(|&b| b == b'#')
        .context("malformed bitmap index row key: no '#' separator")?;
    let suffix = &row_key[hash_pos + 1..];
    let bucket_id = std::str::from_utf8(suffix)
        .context("non-ascii bucket_id suffix")?
        .parse()
        .context("invalid bucket_id in row key")?;
    Ok((&row_key[..hash_pos], bucket_id))
}

fn decode_bucket(row_key: &[u8], bitmap_bytes: &[u8]) -> anyhow::Result<(u64, RoaringBitmap)> {
    let (_, bucket_id) = bucket_key(row_key)?;
    let bitmap = RoaringBitmap::deserialize_from(bitmap_bytes).context("deserializing bitmap")?;
    Ok((bucket_id, bitmap))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use futures::FutureExt;
    use futures::TryStreamExt;
    use itertools::Itertools;
    use sui_indexer_alt_framework_store_traits::CommitterWatermark;
    use sui_inverted_index::BitmapLiteral;
    use sui_inverted_index::BitmapTerm;
    use sui_inverted_index::ScanDirection::{Ascending, Descending};
    use sui_inverted_index::encode_dimension_key;
    use tokio::time::timeout;

    use super::*;
    use crate::bigtable::mock_server::MockBigtableServer;
    use crate::bigtable::mock_server::ReadRowsFault;
    use crate::bigtable::mock_server::ReadRowsGate;
    use crate::bigtable::mock_server::ReadRowsInterruption;
    use crate::bigtable::proto::bigtable::v2::ReadRowsRequest;
    use crate::bigtable::proto::bigtable::v2::row_range::EndKey;
    use crate::bigtable::proto::bigtable::v2::row_range::StartKey;

    const TX: BitmapIndexSpec = BitmapIndexSpec::tx(BitmapSchema::V2);
    const V2_INDEXES: [(BitmapIndexSpec, u64); 2] = [
        (TX, 1),
        (
            BitmapIndexSpec::event(BitmapSchema::V2),
            event_seq::MAX_EVENTS_PER_TX as u64,
        ),
    ];
    const TIP: u64 = 5 * TX.bucket_size;
    const END: u64 = TIP + 10;

    fn dimension() -> Vec<u8> {
        encode_dimension_key(IndexDimension::Sender, &[0x11; 32])
    }

    struct Index {
        mock: MockBigtableServer,
        source: BigTableBitmapSource,
        tx_hi: Arc<AtomicU64>,
    }

    impl Index {
        async fn new(spec: BitmapIndexSpec, tx_hi: u64) -> Self {
            let mock = MockBigtableServer::new();
            let (addr, _server) = mock.start().await.unwrap();
            let progress = Arc::new(AtomicU64::new(tx_hi));
            let sample = progress.clone();
            let writer = if spec.is_transaction_index() {
                TransactionBitmapV2Processor::NAME
            } else {
                EventBitmapV2Processor::NAME
            };
            let client = BigTableClient::new_local(addr.to_string(), "test".into())
                .await
                .unwrap()
                .with_read_cache(64 << 20)
                .with_cache_progress(move |pipeline| {
                    (pipeline == writer).then(|| CommitterWatermark {
                        tx_hi: sample.load(Ordering::Relaxed),
                        checkpoint_hi_inclusive: 0,
                        epoch_hi_inclusive: 0,
                        timestamp_ms_hi_inclusive: 0,
                    })
                });
            Self {
                mock,
                source: BigTableBitmapSource::new(client, spec),
                tx_hi: progress,
            }
        }

        async fn put(&self, bucket: u64, bits: &[u32]) {
            let spec = self.source.spec;
            let mut bytes = Vec::new();
            RoaringBitmap::from_iter(bits.iter().copied())
                .serialize_into(&mut bytes)
                .unwrap();
            self.mock
                .insert_row(
                    spec.table_name,
                    spec.encode_row_key(&dimension(), bucket),
                    [(spec.bitmap_column, bytes.into())],
                )
                .await;
        }

        fn scan(&self, range: Range<u64>, direction: ScanDirection) -> BucketStream {
            self.source
                .scan_bucket_stream(dimension(), range, direction)
        }

        async fn pause(&self, stream: &mut BucketStream) -> ReadRowsGate {
            let gate = self.mock.pause_next_read_rows(None).await;
            tokio::select! {
                _ = gate.wait_for_arrival() => gate,
                item = stream.next() => panic!("expected a pending read, got {item:?}"),
            }
        }

        async fn consume_cached_prefix(
            &self,
            stream: &mut BucketStream,
            prefix: impl IntoIterator<Item = (u64, u32)>,
        ) {
            let cache = self.source.client.cache.as_ref().unwrap();
            let started = cache.started_scans();
            consume_prefix(stream, prefix).await;
            assert_eq!(cache.started_scans(), started);
        }

        async fn scan_dense(&self, range: Range<u64>) {
            let mut stream = self.scan(
                range.start * TX.bucket_size..range.end * TX.bucket_size,
                Ascending,
            );
            consume_prefix(&mut stream, dense_rows(range)).await;
            assert!(buckets(stream).await.is_empty());
        }
    }

    fn dense_rows(range: Range<u64>) -> impl Iterator<Item = (u64, u32)> {
        range.map(|bucket| (bucket, bucket as u32))
    }

    async fn consume_prefix(
        stream: &mut BucketStream,
        prefix: impl IntoIterator<Item = (u64, u32)>,
    ) {
        timeout(Duration::from_secs(5), async {
            for (bucket, bit) in prefix {
                let (actual, bitmap) = stream.try_next().await.unwrap().unwrap();
                assert_eq!(actual, bucket);
                assert!(bitmap.iter().eq([bit]));
            }
        })
        .await
        .expect("timed out reading the bucket prefix");
    }

    async fn buckets(stream: BucketStream) -> Vec<(u64, Vec<u32>)> {
        timeout(
            Duration::from_secs(5),
            stream
                .map_ok(|(bucket, bitmap)| (bucket, bitmap.iter().collect()))
                .try_collect(),
        )
        .await
        .expect("the scan waited for an unrelated reader")
        .unwrap()
    }

    fn assert_scan(request: &ReadRowsRequest, direction: ScanDirection, start: u64, end: EndKey) {
        assert!(request.table_name.ends_with(TX.table_name));
        assert_eq!(request.reversed, !direction.is_ascending());
        assert_eq!(request.rows_limit, 0);
        assert_eq!(
            request.filter,
            Some(super::super::latest_cell_filter(Some(
                BigTableClient::column_filter(&[TX.bitmap_column])
            )))
        );
        let rows = request.rows.as_ref().unwrap();
        let key = Bytes::from(TX.encode_row_key(&dimension(), start));
        if !rows.row_keys.is_empty() {
            assert_eq!(end, EndKey::EndKeyClosed(key.clone()));
            assert_eq!(rows.row_keys, [key]);
            assert!(rows.row_ranges.is_empty());
        } else {
            let [range] = rows.row_ranges.as_slice() else {
                panic!("expected one range, got {rows:?}");
            };
            assert_eq!(range.start_key, Some(StartKey::StartKeyClosed(key)));
            assert_eq!(range.end_key, Some(end));
        }
    }

    fn tip_key() -> Bytes {
        TX.encode_row_key(&dimension(), 5).into()
    }

    #[tokio::test]
    async fn descending_scan_answers_a_late_tip_lookup_from_its_first_row() {
        for present in [false, true] {
            let index = Index::new(TX, END).await;
            index.put(0, &[1]).await;
            if present {
                index.put(5, &[2]).await;
            }
            index
                .mock
                .interrupt_next_read_rows(ReadRowsInterruption {
                    after_rows: 1,
                    fault: ReadRowsFault::Stall,
                })
                .await;
            let mut wide = index.scan(0..END, Descending);
            let gate = index.pause(&mut wide).await;
            // The later sample advances but the earlier read covers this caller's bound.
            index.tx_hi.store(END + 1, Ordering::Relaxed);
            let mut narrow = index.scan(TIP..END, Ascending);
            assert!(narrow.next().now_or_never().is_none());
            gate.release();
            let expected = if present { vec![(5, vec![2])] } else { vec![] };
            assert_eq!(buckets(narrow).await, expected);
            let first = wide.next().await.unwrap().unwrap();
            assert_eq!(first.0, if present { 5 } else { 0 });
            drop(wide);
            let requests = index.mock.read_rows_requests().await;
            assert_eq!(requests.len(), 1);
            assert_scan(&requests[0], Descending, 0, EndKey::EndKeyClosed(tip_key()));
        }
    }

    #[tokio::test]
    async fn wide_scan_omits_an_already_pending_tip_in_either_direction() {
        for direction in [Ascending, Descending] {
            let index = Index::new(TX, END).await;
            index.put(0, &[1]).await;
            index.put(5, &[2]).await;
            let mut narrow = index.scan(TIP..END, Ascending);
            let gate = index.pause(&mut narrow).await;
            let mut wide = index.scan(0..END, direction);
            if direction.is_ascending() {
                // The sealed prefix doesn't wait for the pending active bucket.
                assert_eq!(
                    timeout(Duration::from_secs(5), wide.next())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap()
                        .0,
                    0
                );
            } else {
                assert!(wide.next().now_or_never().is_none());
            }
            gate.release();
            let mut expected = vec![(5, vec![2])];
            if !direction.is_ascending() {
                expected.push((0, vec![1]));
            }
            assert_eq!(buckets(wide).await, expected);
            assert_eq!(buckets(narrow).await, [(5, vec![2])]);
            let requests = index.mock.read_rows_requests().await;
            assert_eq!(requests.len(), 2);
            assert_scan(&requests[0], Ascending, 5, EndKey::EndKeyClosed(tip_key()));
            assert_scan(&requests[1], direction, 0, EndKey::EndKeyOpen(tip_key()));
        }
    }

    #[tokio::test]
    async fn cold_ascending_scan_does_not_advertise_its_unread_tip() {
        let index = Index::new(TX, END).await;
        index.put(0, &[1]).await;
        index.put(3, &[2]).await;
        index.put(5, &[3]).await;
        let prefix = index.mock.pause_next_read_rows(Some(1)).await;
        let mut wide = index.scan(0..END, Ascending);
        assert_eq!(wide.next().await.unwrap().unwrap().0, 0);
        prefix.wait_for_arrival().await;

        let mut narrow = index.scan(TIP..END, Ascending);
        let gate = index.pause(&mut narrow).await;
        let mut other = index.scan(TIP + 1..END, Descending);
        assert!(other.next().now_or_never().is_none());
        gate.release();
        assert_eq!(buckets(other).await, [(5, vec![3])]);
        assert_eq!(buckets(narrow).await, [(5, vec![3])]);
        prefix.release();
        assert_eq!(buckets(wide).await, [(3, vec![2]), (5, vec![3])]);
        let requests = index.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 2);
        assert_scan(&requests[0], Ascending, 0, EndKey::EndKeyClosed(tip_key()));
        assert_scan(&requests[1], Ascending, 5, EndKey::EndKeyClosed(tip_key()));
    }

    #[tokio::test]
    async fn covered_ascending_prefix_reuses_a_missing_tip_until_demand_advances() {
        let index = Index::new(TX, END).await;
        let mut wide = index.scan(0..END, Descending);
        let gate = index.pause(&mut wide).await;
        let mut narrow = index.scan(TIP..END, Ascending);
        assert!(narrow.next().now_or_never().is_none());
        gate.release();
        assert!(buckets(narrow).await.is_empty());
        assert!(buckets(wide).await.is_empty());
        assert_eq!(index.mock.read_rows_requests().await.len(), 1);

        index.put(5, &[11]).await;
        index.tx_hi.store(END + 2, Ordering::Relaxed);
        assert!(buckets(index.scan(0..END, Ascending)).await.is_empty());
        assert_eq!(index.mock.read_rows_requests().await.len(), 1);

        let mut wide = index.scan(0..END + 2, Ascending);
        let gate = index.pause(&mut wide).await;
        let mut narrow = index.scan(TIP..END + 2, Descending);
        assert!(narrow.next().now_or_never().is_none());
        gate.release();
        assert_eq!(buckets(narrow).await, [(5, vec![11])]);
        assert_eq!(buckets(wide).await, [(5, vec![11])]);
        let requests = index.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 2);
        assert_scan(&requests[1], Ascending, 5, EndKey::EndKeyClosed(tip_key()));
    }

    #[tokio::test]
    async fn staggered_ascending_scans_reuse_a_missing_tip_and_share_its_refresh() {
        let tip = 200;
        let end = tip * TX.bucket_size + 10;
        let index = Index::new(TX, end).await;
        for (bucket, bit) in dense_rows(0..tip) {
            index.put(bucket, &[bit]).await;
        }
        index.scan_dense(0..tip).await;
        index.mock.clear_read_rows_calls().await;

        // Distinct starts prevent the readers from joining the same history scan.
        for bound in [end, end + 2] {
            let mut first = index.scan(0..bound, Ascending);
            let mut second = index.scan(TX.bucket_size..bound, Ascending);
            index
                .consume_cached_prefix(&mut first, dense_rows(0..65))
                .await;
            index
                .consume_cached_prefix(&mut second, dense_rows(1..130))
                .await;
            index
                .consume_cached_prefix(&mut first, dense_rows(65..tip))
                .await;
            let gate = index.pause(&mut first).await;
            if bound == end {
                gate.release();
                assert!(buckets(first).await.is_empty());
                index.put(tip, &[11]).await;
                index.tx_hi.store(end + 2, Ordering::Relaxed);
                index
                    .consume_cached_prefix(&mut second, dense_rows(130..tip))
                    .await;
                assert!(buckets(second).await.is_empty());
                assert_eq!(index.mock.read_rows_requests().await.len(), 1);
            } else {
                index
                    .consume_cached_prefix(&mut second, dense_rows(130..tip))
                    .await;
                assert!(second.next().now_or_never().is_none());
                gate.release();
                assert_eq!(buckets(second).await, [(tip, vec![11])]);
                assert_eq!(buckets(first).await, [(tip, vec![11])]);
            }
        }
        let requests = index.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let key = TX.encode_row_key(&dimension(), tip).into();
            assert_scan(request, Ascending, tip, EndKey::EndKeyClosed(key));
        }
    }

    async fn index_with_holes(count: u64, low: u64, high: u64) -> Index {
        let mut index = Index::new(TX, count * TX.bucket_size).await;
        // All rows share a dimension and must fit in one shard.
        index.source.client = index.source.client.with_read_cache(2 << 30);
        for (bucket, bit) in dense_rows(0..count) {
            index.put(bucket, &[bit]).await;
        }
        index.scan_dense(0..low).await;
        index.scan_dense(low + 1..high).await;
        index.scan_dense(high + 1..count).await;
        index
    }

    fn assert_holes(
        request: &ReadRowsRequest,
        direction: ScanDirection,
        count: u64,
        holes: &[u64],
    ) {
        assert_eq!(request.reversed, !direction.is_ascending());
        assert_eq!(request.rows_limit, 0);
        let rows = request.rows.as_ref().unwrap();
        assert!(rows.row_keys.is_empty());
        let key = |bucket| Bytes::from(TX.encode_row_key(&dimension(), bucket));
        for (range, &bucket) in rows.row_ranges.iter().zip_eq(holes) {
            let start = if bucket == 0 || bucket + 1 == count {
                // An adjacent open lower bound is normalized for a leading point join.
                StartKey::StartKeyClosed(key(bucket))
            } else {
                StartKey::StartKeyOpen(key(bucket - 1))
            };
            let end = if bucket + 1 == count {
                EndKey::EndKeyClosed(key(bucket))
            } else {
                EndKey::EndKeyOpen(key(bucket + 1))
            };
            assert_eq!(range.start_key, Some(start));
            assert_eq!(range.end_key, Some(end));
        }
    }

    #[tokio::test]
    async fn dropping_after_one_shared_miss_leaves_the_distant_hole_unread() {
        for (direction, low, high) in [(Ascending, 0, 3998), (Descending, 1, 3999)] {
            let first = if direction.is_ascending() { low } else { high };
            let index = index_with_holes(4000, low, high).await;
            index.mock.clear_read_rows_calls().await;
            let cache = index.source.client.cache.as_ref().unwrap();
            let started = cache.started_scans();
            let scan = || index.scan(0..4000 * TX.bucket_size, direction);
            let mut leader = scan();
            let gate = index.pause(&mut leader).await;
            let mut follower = scan();
            assert!(follower.next().now_or_never().is_none());
            drop(leader);
            assert_eq!(cache.started_scans(), started + 1);

            gate.release();
            consume_prefix(&mut follower, [(first, first as u32)]).await;
            drop(follower);
            assert_eq!(cache.started_scans(), started + 1);
            let requests = index.mock.read_rows_requests().await;
            assert_eq!(requests.len(), 1);
            assert_holes(&requests[0], direction, 4000, &[first]);
        }
    }

    #[tokio::test]
    async fn draining_reads_distant_holes_serially_and_batches_nearby_holes() {
        for direction in [Ascending, Descending] {
            for (count, high) in [(4000, 3998), (8, 6)] {
                let index = index_with_holes(count, 0, high).await;
                let range = 0..count * TX.bucket_size;
                let uncached =
                    BigTableBitmapSource::new(index.source.client.clone().with_read_cache(0), TX);
                let expected =
                    buckets(uncached.scan_bucket_stream(dimension(), range.clone(), direction))
                        .await;
                index.mock.clear_read_rows_calls().await;

                assert_eq!(buckets(index.scan(range, direction)).await, expected);
                let requests = index.mock.read_rows_requests().await;
                if count == 8 {
                    assert_eq!(requests.len(), 1);
                    assert_holes(&requests[0], direction, count, &[0, high]);
                } else {
                    let order = if direction.is_ascending() {
                        [0, high]
                    } else {
                        [high, 0]
                    };
                    for (request, hole) in requests.iter().zip_eq(order) {
                        assert_holes(request, direction, count, &[hole]);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn individually_covered_buckets_leave_only_the_active_key_on_the_wire() {
        let index = Index::new(TX, END).await;
        for bucket in 0..5 {
            if bucket % 2 == 0 {
                index.put(bucket, &[3]).await;
            }
            let start = bucket * TX.bucket_size;
            let rows = buckets(index.scan(start..start + TX.bucket_size, Ascending)).await;
            assert_eq!(rows.is_empty(), bucket % 2 != 0);
        }
        index.put(5, &[4]).await;
        index.mock.clear_read_rows_calls().await;
        let mut wide = index.scan(0..END, Ascending);
        index
            .consume_cached_prefix(&mut wide, [(0, 3), (2, 3), (4, 3)])
            .await;
        // The narrow subscriber drives the wide scan's registered ascending read.
        let mut narrow = index.scan(TIP..END, Descending);
        let gate = index.pause(&mut narrow).await;
        gate.release();
        assert_eq!(buckets(narrow).await, [(5, vec![4])]);
        assert_eq!(buckets(wide).await, [(5, vec![4])]);
        let requests = index.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 1);
        assert_scan(&requests[0], Ascending, 5, EndKey::EndKeyClosed(tip_key()));
    }

    #[tokio::test]
    async fn a_newer_bound_does_not_wait_for_or_reuse_an_active_miss() {
        for old_first in [false, true] {
            let index = Index::new(TX, 90).await;
            let mut old = index.scan(0..90, Ascending);
            let gate = index.pause(&mut old).await;
            index.put(0, &[95]).await;
            index.tx_hi.store(100, Ordering::Relaxed);
            let fresh = || index.scan(0..100, Ascending);
            if !old_first {
                assert_eq!(buckets(fresh()).await, [(0, vec![95])]);
            }
            gate.release();
            assert!(buckets(old).await.is_empty());
            assert_eq!(buckets(fresh()).await, [(0, vec![95])]);
            // The older proof cannot hide the stronger row, even for the older bound.
            assert_eq!(buckets(index.scan(0..90, Ascending)).await, [(0, vec![95])]);
            assert_eq!(index.mock.read_rows_requests().await.len(), 2);
        }
    }

    #[tokio::test]
    async fn missing_tip_covers_the_observed_tx_boundary_but_not_the_sealed_bucket() {
        for (spec, positions_per_tx) in V2_INDEXES {
            let seal = spec.bucket_size / positions_per_tx;
            let index = Index::new(spec, seal - 1).await;
            let scan = |end| index.scan(0..end, Ascending);
            let observed_end = (seal - 1) * positions_per_tx;
            assert!(
                buckets(scan(observed_end - positions_per_tx))
                    .await
                    .is_empty()
            );
            assert!(buckets(scan(observed_end)).await.is_empty());
            assert_eq!(index.mock.read_rows_requests().await.len(), 1);

            // One position into the next transaction exceeds the stale writer sample.
            // The bypass must not promote the result to a cached observation.
            let last = observed_end as u32;
            index.put(0, &[last]).await;
            assert_eq!(buckets(scan(observed_end + 1)).await, [(0, vec![last])]);
            assert!(buckets(scan(observed_end)).await.is_empty());
            assert_eq!(index.mock.read_rows_requests().await.len(), 2);

            index.tx_hi.store(seal, Ordering::Relaxed);
            assert_eq!(buckets(scan(observed_end)).await, [(0, vec![last])]);
            assert_eq!(buckets(scan(observed_end + 1)).await, [(0, vec![last])]);
            assert_eq!(index.mock.read_rows_requests().await.len(), 3);
        }
    }

    #[tokio::test]
    async fn final_read_at_exclusive_writer_boundary_survives_a_late_active_completion() {
        for (spec, positions_per_tx) in V2_INDEXES {
            let seal = spec.bucket_size / positions_per_tx;
            let index = Index::new(spec, seal - 2).await;
            index.put(0, &[0]).await;
            let scan = |hi| index.scan(0..(hi - 1) * positions_per_tx + 1, Ascending);
            for _ in 0..2 {
                assert_eq!(buckets(scan(seal - 2)).await, [(0, vec![0])]);
            }
            assert_eq!(index.mock.read_rows_requests().await.len(), 1);
            let late = ((seal - 2) * positions_per_tx) as u32;
            index.put(0, &[0, late]).await;
            index.tx_hi.store(seal - 1, Ordering::Relaxed);
            let mut active = scan(seal - 1);
            let gate = index.pause(&mut active).await;
            let last = ((seal - 1) * positions_per_tx) as u32;
            index.put(0, &[0, late, last]).await;
            index.tx_hi.store(seal, Ordering::Relaxed);
            // Even an unchanged requested range must not join the mutable read.
            let final_row = [(0, vec![0, late, last])];
            assert_eq!(buckets(scan(seal - 1)).await, final_row);
            assert_eq!(index.mock.read_rows_requests().await.len(), 3);
            gate.release();
            assert_eq!(buckets(active).await, [(0, vec![0, late])]);
            assert_eq!(buckets(scan(seal)).await, final_row);
            assert_eq!(index.mock.read_rows_requests().await.len(), 3);
        }
    }

    #[tokio::test]
    async fn v1_and_ranges_beyond_writer_progress_bypass_the_cache() {
        for (spec, tx_hi) in [
            (BitmapIndexSpec::tx(BitmapSchema::V1), END),
            (BitmapIndexSpec::event(BitmapSchema::V1), END),
            (TX, END - 1),
        ] {
            let index = Index::new(spec, tx_hi).await;
            for bit in [1, 2] {
                index.put(0, &[bit]).await;
                assert_eq!(
                    buckets(index.scan(0..END, Ascending)).await,
                    [(0, vec![bit])]
                );
            }
            assert_eq!(index.mock.read_rows_requests().await.len(), 2);
        }
    }

    #[tokio::test]
    async fn missing_writer_sample_bypasses_even_historical_ranges() {
        let mut index = Index::new(TX, END).await;
        index.source.client = index.source.client.with_cache_progress(|_| None);
        for bit in [1, 2] {
            index.put(0, &[bit]).await;
            assert_eq!(
                buckets(index.scan(0..TX.bucket_size, Ascending)).await,
                [(0, vec![bit])]
            );
        }
        assert_eq!(index.mock.read_rows_requests().await.len(), 2);
    }

    #[tokio::test]
    async fn invalid_bitmap_repeats_the_decode_error_without_rereading() {
        let index = Index::new(TX, END).await;
        index
            .mock
            .insert_row(
                TX.table_name,
                TX.encode_row_key(&dimension(), 0),
                [(TX.bitmap_column, Bytes::from_static(b"invalid"))],
            )
            .await;
        let scan = || index.scan(0..TX.bucket_size, Descending);
        let error = scan().next().await.unwrap().unwrap_err();
        assert!(error.to_string().contains("deserializing bitmap"));
        let cached = scan().next().await.unwrap().unwrap_err();
        assert_eq!(cached.to_string(), error.to_string());
        assert_eq!(index.mock.read_rows_requests().await.len(), 1);
    }

    fn evaluate(
        source: BigTableBitmapSource,
        range: Range<u64>,
        direction: ScanDirection,
        budget: u64,
        on_metrics: impl FnOnce(BitmapScanMetrics) + Send + 'static,
    ) -> BoxStream<'static, Result<Watermarked<u64>, ScanStop>> {
        let query = BitmapQuery::new(vec![
            BitmapTerm::new(vec![BitmapLiteral::include(dimension()).unwrap()]).unwrap(),
        ])
        .unwrap();
        source.eval_bitmap_query_stream(
            query,
            range,
            direction,
            budget,
            SkipPolicy::DRAIN_ONLY,
            WatermarkPacing {
                min_buckets: 0,
                emit_held_at_end: true,
            },
            on_metrics,
        )
    }

    async fn page(
        source: BigTableBitmapSource,
        range: Range<u64>,
        budget: u64,
    ) -> (Vec<Watermarked<u64>>, Option<u64>, u64) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut stream = evaluate(source, range, Ascending, budget, move |metrics| {
            tx.send(metrics.buckets_evaluated).unwrap()
        });
        let mut frames = vec![];
        let mut limit = None;
        while let Some(frame) = stream.next().await {
            match frame {
                Ok(frame) => frames.push(frame),
                Err(ScanStop::ScanLimit { scan_frontier }) => {
                    limit = Some(scan_frontier);
                    break;
                }
                Err(err) => panic!("{err}"),
            }
        }
        drop(stream);
        (frames, limit, rx.await.unwrap())
    }

    #[tokio::test]
    async fn descending_evaluation_opens_history_only_after_the_cached_tip_items() {
        let index = Index::new(TX, END).await;
        index.put(0, &[3]).await;
        index.put(5, &[1, 2]).await;
        let uncached =
            BigTableBitmapSource::new(index.source.client.clone().with_read_cache(0), TX);
        let expected = evaluate(uncached, 0..END, Descending, 2, |_| {})
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(items(&expected), [TIP + 2, TIP + 1, 3]);

        let (tip, _, _) = page(index.source.clone(), TIP..END, 2).await;
        assert_eq!(items(&tip), [TIP + 1, TIP + 2]);
        index.mock.clear_read_rows_calls().await;
        let cache = index.source.client.cache.as_ref().unwrap();
        let started = cache.started_scans();
        let mut stream = evaluate(index.source.clone(), 0..END, Descending, 2, |_| {});
        let mut frames = Vec::new();
        for item in [TIP + 2, TIP + 1] {
            let frame = stream.try_next().await.unwrap().unwrap();
            assert_eq!(frame, Watermarked::Item(item));
            frames.push(frame);
        }
        // Observe the first open poll while the evaluator still owns its leaf.
        // A server-side call count alone could miss an open cancelled on drop.
        assert_eq!(cache.started_scans(), started);
        while let Some(frame) = stream.try_next().await.unwrap() {
            frames.push(frame);
        }
        assert_eq!(frames, expected);
        assert_eq!(cache.started_scans(), started + 1);
        let requests = index.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 1);
        assert!(requests[0].reversed);
        let rows = requests[0].rows.as_ref().unwrap();
        assert_eq!(rows.row_ranges.len(), 1);
        assert_eq!(
            rows.row_ranges[0].end_key,
            Some(EndKey::EndKeyOpen(tip_key()))
        );
    }

    #[tokio::test]
    async fn a_resident_tip_counts_toward_the_descending_leaf_limit() {
        let index = Index::new(TX, END).await;
        for bucket in 3..=5 {
            index.put(bucket, &[1]).await;
        }
        let scan = |start| {
            scan_bucket_stream(
                index.source.client.clone(),
                dimension(),
                start..END,
                TX,
                Descending,
                2,
            )
        };
        let expected = vec![(5, vec![1]), (4, vec![1])];
        assert_eq!(buckets(scan(4 * TX.bucket_size)).await, expected);
        index.mock.clear_read_rows_calls().await;
        assert_eq!(buckets(scan(0)).await, expected);
        assert!(index.mock.read_rows_requests().await.is_empty());
    }

    #[tokio::test]
    async fn overflow_abandons_a_failed_active_point_and_resamples_the_newly_sealed_tip() {
        let index = Index::new(TX, END).await;
        for bucket in 0..=5 {
            index.put(bucket, &[1]).await;
        }
        let mut active = index.scan(TIP..END, Descending);
        let tip = index.pause(&mut active).await;
        let mut slow = index.scan(0..END, Ascending);
        let gate = index.pause(&mut slow).await;
        let mut fast = index.scan(0..END, Ascending);
        assert!(futures::poll!(fast.next()).is_pending());
        gate.release();
        for bucket in 0..3 {
            assert_eq!(fast.next().await.unwrap().unwrap().0, bucket);
        }
        tip.fail(tonic::Status::permission_denied("active tip failed"));
        let error = active.try_next().await.unwrap_err();
        assert!(error.to_string().contains("active tip failed"));
        for bucket in 3..5 {
            assert_eq!(fast.next().await.unwrap().unwrap().0, bucket);
        }
        assert_eq!(
            fast.try_next().await.unwrap_err().to_string(),
            error.to_string()
        );

        index.put(5, &[1, 11]).await;
        index.tx_hi.store(6 * TX.bucket_size, Ordering::Relaxed);
        let mut expected: Vec<_> = (0..5).map(|bucket| (bucket, vec![1])).collect();
        expected.push((5, vec![1, 11]));
        assert_eq!(buckets(slow).await, expected);
        assert_eq!(index.mock.read_rows_calls().await.len(), 3);
        assert_eq!(
            buckets(index.scan(TIP..END, Ascending)).await,
            [(5, vec![1, 11])]
        );
        assert_eq!(index.mock.read_rows_calls().await.len(), 3);
    }

    #[tokio::test]
    async fn the_evaluation_budget_covers_every_matching_bucket() {
        let index = Index::new(TX, END).await;
        for bucket in 0..3 {
            index.put(bucket, &[1]).await;
        }
        let (frames, limit, charged) = page(index.source.clone(), 0..END, 3).await;
        assert_eq!(
            items(&frames),
            [1, TX.bucket_size + 1, 2 * TX.bucket_size + 1]
        );
        assert_eq!(limit, None);
        assert_eq!(charged, 3);
    }

    #[tokio::test]
    async fn leaf_planning_includes_the_one_bucket_that_proves_scan_limit() {
        let index = Index::new(TX, END).await;
        for bucket in 1..=5 {
            index.put(bucket, &[0]).await;
        }
        // A row with no bitmap is not a bucket and does not spend the evaluation budget.
        index
            .mock
            .insert_row(
                TX.table_name,
                TX.encode_row_key(&dimension(), 0),
                [("other", Bytes::from_static(b"not a bitmap"))],
            )
            .await;
        let (frames, limit, charged) = page(index.source.clone(), 0..END, 2).await;
        assert_eq!(items(&frames), [TX.bucket_size, 2 * TX.bucket_size]);
        assert_eq!(limit, Some(3 * TX.bucket_size));
        assert_eq!(charged, 2);
        let requests = index.mock.read_rows_requests().await;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].rows_limit, 3);
    }

    #[tokio::test]
    async fn clipped_tip_charges_the_budget_and_resumes_inside_the_same_bucket() {
        let index = Index::new(TX, END).await;
        let uncached =
            BigTableBitmapSource::new(index.source.client.clone().with_read_cache(0), TX);
        index.put(4, &[1]).await;
        index.put(5, &[11]).await;
        for (budget, expected_limit) in [(2, None), (1, Some(TIP))] {
            let page_range = 0..END;
            let baseline = page(uncached.clone(), page_range.clone(), budget).await;
            let (frames, limit, charged) = page(index.source.clone(), page_range, budget).await;
            assert_eq!(
                (&frames, limit, charged),
                (&baseline.0, baseline.1, baseline.2)
            );
            assert_eq!(limit, expected_limit);
            assert_eq!(charged, budget);
            assert_eq!(items(&frames), [4 * TX.bucket_size + 1]);
        }
        index.tx_hi.store(END + 2, Ordering::Relaxed);
        for resume in [END, TIP] {
            let range = resume..END + 2;
            let result = page(index.source.clone(), range.clone(), 2).await;
            assert_eq!(result, page(uncached.clone(), range, 2).await);
            assert_eq!(items(&result.0), [TIP + 11]);
            assert_eq!(result.1, None);
        }
    }

    fn items(frames: &[Watermarked<u64>]) -> Vec<u64> {
        frames
            .iter()
            .filter_map(|frame| match frame {
                Watermarked::Item(item) => Some(*item),
                Watermarked::Watermark(_) => None,
            })
            .collect()
    }
}
