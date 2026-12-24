// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Request-scoped BigTable facade.
//!
//! Downstream read APIs on this wrapper acquire a permit from a single
//! `Arc<Semaphore>` before dispatching to the underlying
//! `sui_kvstore::BigTableClient`.
//! For streaming methods, the permit is bundled into the returned stream's
//! state and released only when the stream is dropped. Pipeline helpers drain
//! those streams in spawned drainer tasks so live permit-holding streams do not
//! cross stage boundaries; the dense scans (`scan_tx_seq_digests_stream`,
//! `scan_checkpoints_stream`) drain themselves the same way. For non-streaming
//! methods, the permit is held for the duration of the call.
//!
//! Bitmap scans are the only reads not gated by this downstream semaphore:
//! their fanout is bounded by `max_bitmap_filter_literals`, and filtered list
//! requests must still be able to run bitmap discovery with a low downstream
//! request budget.
//!
//! The wrapper is constructed per request (`BigTableClient::new(client, capacity, ...)`)
//! and threaded down through the pipeline. [`BigTableClient::with_objects_v2`] chooses the table
//! its object reads use.
//!
//! Each successful acquire wait is labeled with `stage` so the wait histogram
//! can be sliced by call-site type. Per-request peak permits and successful
//! acquisition count are recorded once on `BigTableClientContext` drop.

use std::collections::HashMap;
use std::ops::Bound;
use std::ops::Range;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use prometheus::HistogramVec;
use prometheus::IntCounterVec;
use prometheus::Registry;
use prometheus::register_histogram_vec_with_registry;
use prometheus::register_int_counter_vec_with_registry;
use sui_inverted_index::BitmapQuery;
use sui_inverted_index::ScanDirection;
use sui_inverted_index::ScanStop;
use sui_inverted_index::SkipPolicy;
use sui_inverted_index::WatermarkPacing;
use sui_inverted_index::Watermarked;
use sui_kvstore::BigTableBitmapSource;
use sui_kvstore::BitmapIndexSpec;
use sui_kvstore::CheckpointData;
use sui_kvstore::EpochData;
use sui_kvstore::KeyValueStoreReader;
use sui_kvstore::ObjectStatus;
use sui_kvstore::PackageData;
use sui_kvstore::ProtocolConfigV2Data;
use sui_kvstore::RowFilter;
use sui_kvstore::TransactionData;
use sui_kvstore::TxCheckpointPosition;
use sui_kvstore::TxSeqDigestData;
use sui_kvstore::tables::objects::ObjectRow;
use sui_kvstore::tables::objects::ObjectVersionRow;
use sui_kvstore::tables::objects_v2::ObjectsV2Row;
use sui_rpc_api::RpcError;
use sui_rpc_api::ledger_history::cursor::LedgerPoint;
use sui_rpc_api::ledger_history::query_options::IntraTxCoordinate;
use sui_rpc_api::ledger_history::row_placement::RowPlacement;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::committee::EpochId;
use sui_types::digests::CheckpointDigest;
use sui_types::digests::TransactionDigest;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::object::Object;
use sui_types::storage::ObjectKey;
use sui_types::storage::PackagePublishKey;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use crate::pipeline::drain_in_task;
use crate::pipeline::drain_in_task_until;
use crate::version_cache::VersionCache;

/// A simulation consumes the object or its removal marker, not the removing transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LatestObject {
    Live(Object),
    Deleted(SequenceNumber),
    Wrapped(SequenceNumber),
}

impl LatestObject {
    pub(crate) fn version(&self) -> SequenceNumber {
        match self {
            Self::Live(object) => object.version(),
            Self::Deleted(version) | Self::Wrapped(version) => *version,
        }
    }

    pub(crate) fn into_live(self) -> Option<Object> {
        match self {
            Self::Live(object) => Some(object),
            Self::Deleted(_) | Self::Wrapped(_) => None,
        }
    }
}

/// Stage label values for the permit timing metrics. `&'static str` so they
/// satisfy `with_label_values` zero-allocation.
pub(crate) mod stage {
    pub const TRANSACTIONS: &str = "transactions";
    pub const OBJECTS: &str = "objects";
    pub const OBJECTS_V2: &str = "objects_v2";
    pub const OBJECT_VERSIONS_BY_CHECKPOINT: &str = "object_versions_by_checkpoint";
    pub const TX_SEQ_DIGEST: &str = "tx_seq_digest";
    pub const TX_CP_RESOLVE: &str = "tx_cp_resolve";
    pub const CHECKPOINTS: &str = "checkpoints";
    pub const PACKAGES: &str = "packages";
    pub const EPOCHS: &str = "epochs";
    pub const PROTOCOL_CONFIGS: &str = "protocol_configs";
}

/// Metrics for the request-scoped `BigTableClient` limiter and the reads it
/// gates. Cardinality is bounded: per method, 10 stages for `permit_wait_ms`,
/// `permit_hold_ms`, and `reads_started`, 10 stages × 3 outcomes for
/// `reads_finished`, and one series each for the request-end `permits_peak`
/// and `ops_total` histograms.
#[derive(Clone)]
pub(crate) struct Metrics {
    /// Time spent waiting for one limiter permit, recorded once per successful
    /// `acquire_owned()` call.
    pub permit_wait_ms: HistogramVec,
    /// Time one limiter permit is held from acquisition through release.
    pub permit_hold_ms: HistogramVec,
    /// Peak in-use permit count observed during a single request, recorded
    /// once when the request's `BigTableClient` is dropped.
    pub permits_peak: HistogramVec,
    /// Total limiter acquisitions issued by a single request, recorded once
    /// when the request's `BigTableClient` is dropped.
    pub ops_total: HistogramVec,
    /// Gated reads started, counted when the read's permit is acquired, just
    /// before it is sent.
    pub reads_started: IntCounterVec,
    /// Gated reads that ended, by [`ReadOutcome`], counted when the read's
    /// permit is released.
    pub reads_finished: IntCounterVec,
}

impl Metrics {
    pub(crate) fn new(registry: &Registry) -> Arc<Self> {
        Arc::new(Self {
            permit_wait_ms: register_histogram_vec_with_registry!(
                "kv_rpc_bigtable_permit_wait_ms",
                "Wait time for a request-scoped BigTable concurrency-limiter permit, per acquire.",
                &["method", "stage"],
                prometheus::exponential_buckets(0.1, 2.0, 16).unwrap(),
                registry,
            )
            .unwrap(),
            permit_hold_ms: register_histogram_vec_with_registry!(
                "kv_rpc_bigtable_permit_hold_ms",
                "Time a request-scoped BigTable limiter permit is held, from successful acquire to release (the gated stream's full drain or drop).",
                &["method", "stage"],
                prometheus::exponential_buckets(0.5, 2.0, 16).unwrap(),
                registry,
            )
            .unwrap(),
            permits_peak: register_histogram_vec_with_registry!(
                "kv_rpc_bigtable_permits_peak",
                "Peak in-use BigTable limiter permits observed during a single list request.",
                &["method"],
                vec![
                    1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 25.0, 30.0, 50.0, 65.0, 80.0,
                    100.0, 130.0, 166.0, 200.0,
                ],
                registry,
            )
            .unwrap(),
            ops_total: register_histogram_vec_with_registry!(
                "kv_rpc_bigtable_ops_total",
                "Total BigTable limiter acquisitions issued by a single list request.",
                &["method"],
                prometheus::exponential_buckets(1.0, 2.0, 14).unwrap(),
                registry,
            )
            .unwrap(),
            reads_started: register_int_counter_vec_with_registry!(
                "kv_rpc_bigtable_reads_started_total",
                "Logical BigTable reads started under the request-scoped limiter, counted when the read acquires its permit. A read may use the cache or share one or more ReadRows calls.",
                &["method", "stage"],
                registry,
            )
            .unwrap(),
            reads_finished: register_int_counter_vec_with_registry!(
                "kv_rpc_bigtable_reads_finished_total",
                "Logical BigTable reads under the request-scoped limiter by outcome: completed (requested results delivered), failed (read or decoding error), or cancelled (dropped before either). Started minus finished is the number of logical reads in flight, not the number of HTTP/2 streams.",
                &["method", "stage", "outcome"],
                registry,
            )
            .unwrap(),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_testing() -> (Arc<Self>, Registry) {
        let registry = Registry::new();
        let metrics = Self::new(&registry);
        (metrics, registry)
    }
}

#[derive(Clone)]
pub(crate) struct BigTableClient {
    inner: sui_kvstore::BigTableClient,
    limiter: Arc<Semaphore>,
    context: Arc<BigTableClientContext>,
    version_cache: Option<Arc<VersionCache>>,
    /// Whether [`Self::get_objects_stream`], [`Self::get_objects`] and
    /// [`Self::get_latest_object`] read the `objects_v2` table rather than `objects`.
    objects_v2: bool,
}

/// Per-request shared state. Cloned along with `BigTableClient` (each clone is
/// just an `Arc` bump). When the last clone is dropped, `Drop` records the
/// per-request peak and ops-total histograms.
pub(crate) struct BigTableClientContext {
    metrics: Arc<Metrics>,
    method: &'static str,
    active_permits: AtomicUsize,
    peak_used: AtomicUsize,
    ops_count: AtomicUsize,
}

impl Drop for BigTableClientContext {
    fn drop(&mut self) {
        let peak = *self.peak_used.get_mut() as f64;
        let ops = *self.ops_count.get_mut() as f64;
        self.metrics
            .permits_peak
            .with_label_values(&[self.method])
            .observe(peak);
        self.metrics
            .ops_total
            .with_label_values(&[self.method])
            .observe(ops);
    }
}

impl BigTableClient {
    pub(crate) fn new(
        inner: sui_kvstore::BigTableClient,
        capacity: usize,
        metrics: Arc<Metrics>,
        method: &'static str,
    ) -> Self {
        Self {
            inner,
            limiter: Arc::new(Semaphore::new(capacity)),
            context: Arc::new(BigTableClientContext {
                metrics,
                method,
                active_permits: AtomicUsize::new(0),
                peak_used: AtomicUsize::new(0),
                ops_count: AtomicUsize::new(0),
            }),
            objects_v2: false,
            version_cache: None,
        }
    }

    pub(crate) fn with_version_cache(mut self, cache: Option<Arc<VersionCache>>) -> Self {
        self.version_cache = cache;
        self
    }

    /// Read objects from the `objects_v2` table rather than `objects`, for a replica that
    /// serves [`crate::AlphaFeatures::objects_v2`]. Exact-version reads return the same objects
    /// from either table. A latest read from `objects_v2` also sees every deletion and wrap,
    /// where `objects` holds tombstones only where the tombstones pipeline wrote them.
    pub(crate) fn with_objects_v2(mut self, objects_v2: bool) -> Self {
        self.objects_v2 = objects_v2;
        self
    }

    /// Pure builder, no RPC. Passthrough so callers don't need to reach for
    /// `sui_kvstore::BigTableClient` (which would expose the unlimited surface).
    pub(crate) fn column_filter(columns: &[&str]) -> RowFilter {
        sui_kvstore::BigTableClient::column_filter(columns)
    }

    pub(crate) async fn multi_get_stream(
        &self,
        table_name: &str,
        keys: Vec<Vec<u8>>,
        filter: Option<RowFilter>,
        stage: &'static str,
    ) -> Result<BoxStream<'static, Result<(Bytes, Vec<(Bytes, Bytes)>), anyhow::Error>>, RpcError>
    {
        let mut inner = self.inner.clone();
        self.open_gated_stream(stage, inner.multi_get_stream(table_name, keys, filter))
            .await
    }

    pub(crate) async fn get_transactions_stream(
        &self,
        digests: Vec<TransactionDigest>,
        column_filter: Option<RowFilter>,
    ) -> Result<
        BoxStream<'static, Result<(TransactionDigest, TransactionData), anyhow::Error>>,
        RpcError,
    > {
        let mut inner = self.inner.clone();
        self.open_gated_stream(
            stage::TRANSACTIONS,
            inner.get_transactions_stream(digests, column_filter),
        )
        .await
    }

    /// The live objects at `object_keys`, as they arrive, from the objects table this client
    /// reads (see [`Self::with_objects_v2`]). Keys with no row or a tombstone yield nothing.
    pub(crate) async fn get_objects_stream(
        &self,
        object_keys: Vec<ObjectKey>,
    ) -> Result<BoxStream<'static, Result<Object, anyhow::Error>>, RpcError> {
        let mut inner = self.inner.clone();
        if self.objects_v2 {
            return self
                .open_gated_stream(stage::OBJECTS_V2, async move {
                    let rows = inner
                        .get_objects_v2_rows_stream(object_keys, None, true)
                        .await?;
                    Ok(rows.try_filter_map(|(_, row)| std::future::ready(Ok(row.row.into_live()))))
                })
                .await;
        }
        self.open_gated_stream(stage::OBJECTS, inner.get_objects_stream(object_keys))
            .await
    }

    /// Multi-get `object_keys` from the `objects` table, live or removed, each
    /// with its row, read without live objects' contents unless
    /// `with_contents`. One multi-get, holding its permit until the stream is
    /// dropped.
    pub(crate) async fn get_object_rows_stream(
        &self,
        object_keys: Vec<ObjectKey>,
        with_contents: bool,
    ) -> Result<BoxStream<'static, Result<(ObjectKey, ObjectVersionRow), anyhow::Error>>, RpcError>
    {
        let mut inner = self.inner.clone();
        self.open_gated_stream(
            stage::OBJECTS,
            inner.get_object_rows_stream(object_keys, with_contents),
        )
        .await
    }

    /// Stream up to `limit` versions of `object_id` in `versions`, live or
    /// removed, in ascending version order or descending if `descending`,
    /// each with its row, read without live objects' contents unless
    /// `with_contents`. One range scan of the `objects` table, holding its
    /// permit until the stream is dropped. BigTable sends at most `limit`
    /// rows, so the read is complete once the `limit`th arrives.
    pub(crate) async fn object_versions_stream(
        &self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
        with_contents: bool,
    ) -> Result<
        BoxStream<'static, Result<(SequenceNumber, ObjectVersionRow), anyhow::Error>>,
        RpcError,
    > {
        let mut inner = self.inner.clone();
        self.open_gated_stream_with_rows_limit(
            stage::OBJECTS,
            inner.object_versions_stream(object_id, versions, limit, descending, with_contents),
            Some(limit),
        )
        .await
    }

    /// Stream up to `limit` versions of `object_id` in `versions` from the `objects_v2` table,
    /// live or removed, in ascending version order or descending if `descending`, each with its
    /// row, read without live objects' contents unless `with_contents`. One range scan, holding
    /// its permit until the stream is dropped. BigTable sends at most `limit` rows, so the read is
    /// complete once the `limit`th arrives.
    pub(crate) async fn object_versions_v2_stream(
        &self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
        with_contents: bool,
        bounding_checkpoint: u64,
    ) -> Result<
        BoxStream<'static, Result<(SequenceNumber, ObjectVersionRow), anyhow::Error>>,
        RpcError,
    > {
        let mut inner = self.inner.clone();
        self.open_gated_stream_with_rows_limit(
            stage::OBJECTS_V2,
            inner.object_versions_v2_stream_at_checkpoint(
                object_id,
                versions,
                limit,
                descending,
                with_contents,
                bounding_checkpoint,
            ),
            Some(limit),
        )
        .await
    }

    pub(crate) async fn resolve_tx_digests_stream(
        &self,
        tx_sequence_numbers: Vec<u64>,
    ) -> Result<BoxStream<'static, Result<TxSeqDigestData, anyhow::Error>>, RpcError> {
        let mut inner = self.inner.clone();
        self.open_gated_stream(
            stage::TX_SEQ_DIGEST,
            inner.resolve_tx_digests_stream(tx_sequence_numbers),
        )
        .await
    }

    /// Scan up to `rows_limit` `tx_seq_digest` rows of `range` in `direction`,
    /// under a `tx_seq_digest` permit. BigTable ends the scan after
    /// `rows_limit` rows, and its rows are drained by a spawned task (see
    /// [`drain_in_task`]), so the permit is released when the scan's response
    /// ends, however slowly the caller takes the rows.
    ///
    /// The underlying scan splits `range` into 1,000-transaction buckets and
    /// reads each bucket while the one before it is consumed, so across a
    /// bucket boundary the one permit covers up to two concurrent ReadRows
    /// calls, and the limiter metrics count the whole scan as one read.
    pub(crate) async fn scan_tx_seq_digests_stream(
        &self,
        range: Range<u64>,
        direction: ScanDirection,
        rows_limit: usize,
    ) -> Result<BoxStream<'static, Result<TxSeqDigestData, anyhow::Error>>, RpcError> {
        let rows = self
            .open_tx_seq_digest_scan(range, direction, rows_limit)
            .await?;
        Ok(drain_in_task(rows))
    }

    /// [`Self::scan_tx_seq_digests_stream`] for a caller that needs only a
    /// prefix of the scan: the stream ends after the first row for which
    /// `stop_after` returns true, and the scan stops reading there and
    /// releases its permit (see [`drain_in_task_until`]). A scan stopped
    /// before its response ends records as cancelled.
    pub(crate) async fn scan_tx_seq_digests_stream_until(
        &self,
        range: Range<u64>,
        direction: ScanDirection,
        rows_limit: usize,
        stop_after: impl FnMut(&TxSeqDigestData) -> bool + Send + 'static,
    ) -> Result<BoxStream<'static, Result<TxSeqDigestData, anyhow::Error>>, RpcError> {
        let rows = self
            .open_tx_seq_digest_scan(range, direction, rows_limit)
            .await?;
        Ok(drain_in_task_until(rows, stop_after))
    }

    async fn open_tx_seq_digest_scan(
        &self,
        range: Range<u64>,
        direction: ScanDirection,
        rows_limit: usize,
    ) -> Result<BoxStream<'static, Result<TxSeqDigestData, anyhow::Error>>, RpcError> {
        let mut inner = self.inner.clone();
        self.open_gated_stream_with_rows_limit(
            stage::TX_SEQ_DIGEST,
            inner.scan_tx_seq_digests_stream(range, direction, rows_limit),
            Some(rows_limit),
        )
        .await
    }

    /// Scan up to `rows_limit` `checkpoints` rows of `range` in `direction`,
    /// read with `filter`, under a `checkpoints` permit. BigTable ends the scan
    /// after `rows_limit` rows, and its rows are drained by a spawned task (see
    /// [`drain_in_task`]), so the permit is released when the scan's response
    /// ends, however slowly the caller takes the rows.
    pub(crate) async fn scan_checkpoints_stream(
        &self,
        range: Range<u64>,
        direction: ScanDirection,
        rows_limit: usize,
        filter: Option<RowFilter>,
    ) -> Result<BoxStream<'static, Result<(u64, CheckpointData), anyhow::Error>>, RpcError> {
        let mut inner = self.inner.clone();
        let rows = self
            .open_gated_stream_with_rows_limit(
                stage::CHECKPOINTS,
                inner.scan_checkpoints_stream(range, direction, rows_limit, filter),
                Some(rows_limit),
            )
            .await?;
        Ok(drain_in_task(rows))
    }

    pub(crate) async fn checkpoint_to_tx_range(
        &self,
        checkpoint_range: Range<u64>,
    ) -> Result<Range<u64>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::CHECKPOINTS,
            inner.checkpoint_to_tx_range(checkpoint_range),
        )
        .await
    }

    /// The `checkpoints` rows for `sequence_numbers`, reading only `columns` (every column if
    /// `None`); a sequence number without a row has no entry. One multi-get, under one permit.
    pub(crate) async fn get_checkpoints_filtered(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
        columns: Option<&[&str]>,
    ) -> Result<Vec<CheckpointData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::CHECKPOINTS,
            inner.get_checkpoints_filtered(sequence_numbers, columns),
        )
        .await
    }

    /// The `checkpoints` row of the checkpoint with `digest`, reading only `columns` (every
    /// column if `None`), `None` when either the `checkpoints_by_digest` index or the
    /// `checkpoints` table has no row for it. Two serial point reads, the index then the
    /// checkpoint, under one `checkpoints` permit held through both.
    pub(crate) async fn get_checkpoint_by_digest_filtered(
        &self,
        digest: CheckpointDigest,
        columns: Option<&[&str]>,
    ) -> Result<Option<CheckpointData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::CHECKPOINTS,
            inner.get_checkpoint_by_digest_filtered(digest, columns),
        )
        .await
    }

    /// Read the tx_sequence_number of each of `checkpoints`' first transaction in one call, and
    /// return a lookup over them, as `CheckpointPositions` windows take it. Looking up a
    /// checkpoint outside `checkpoints` is `Internal`.
    pub(crate) async fn checkpoint_tx_boundaries(
        &self,
        checkpoints: Vec<u64>,
    ) -> Result<impl Fn(u64) -> Result<u64, RpcError> + use<>, RpcError> {
        let mut inner = self.inner.clone();
        let boundaries: HashMap<u64, u64> = self
            .call_gated(
                stage::CHECKPOINTS,
                inner.checkpoint_tx_boundaries(&checkpoints),
            )
            .await?;
        Ok(move |checkpoint| {
            boundaries.get(&checkpoint).copied().ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!("tx boundary of checkpoint {checkpoint} was not read"),
                )
            })
        })
    }

    /// Read one transaction's checkpoint and offset within it from
    /// `tx_seq_digest` (only those two columns) under a `tx_cp_resolve`
    /// permit, `None` when it has no row.
    pub(crate) async fn tx_checkpoint_position(
        &self,
        tx_seq: u64,
    ) -> Result<Option<TxCheckpointPosition>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::TX_CP_RESOLVE,
            inner.resolve_tx_checkpoint_position(tx_seq),
        )
        .await
    }

    /// The version and status `object_id` had at the end of `checkpoint`, from
    /// the `object_versions_by_checkpoint` index. One single-row forward scan,
    /// under one permit.
    pub(crate) async fn get_object_version_at_checkpoint(
        &self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<(SequenceNumber, ObjectStatus)>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::OBJECT_VERSIONS_BY_CHECKPOINT,
            inner.get_object_version_at_checkpoint(object_id, checkpoint),
        )
        .await
    }

    /// A simulation's latest object, tombstone or absence at `checkpoint`. Both a hit
    /// and a single-row scan with contents take one ordinary objects_v2 permit.
    pub(crate) async fn get_latest_object_at_checkpoint(
        &self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<LatestObject>, RpcError> {
        self.call_gated(stage::OBJECTS_V2, async {
            let mut miss = None;
            if let Some(cache) = &self.version_cache {
                match cache.lookup(object_id, checkpoint) {
                    Ok(None) => return Ok(None),
                    Ok(Some((version, ObjectStatus::Deleted))) => {
                        return Ok(Some(LatestObject::Deleted(version)));
                    }
                    Ok(Some((version, ObjectStatus::Wrapped))) => {
                        return Ok(Some(LatestObject::Wrapped(version)));
                    }
                    Ok(Some((version, ObjectStatus::Live))) => {
                        let key = ObjectKey(object_id, version);
                        let object = self.read_mapped_object(key, checkpoint).await?;
                        return Ok(Some(LatestObject::Live(object)));
                    }
                    Err(fill) => miss = Some(fill),
                }
            }

            let mut client = self.inner.clone();
            let latest = if miss.as_ref().is_some_and(|miss| miss.cache_point) {
                client
                    .get_latest_object_v2_for_point_cache(object_id, checkpoint)
                    .await?
            } else {
                // Retain the bounded result when we don't expect a usable mapping.
                client
                    .get_newest_object_v2(object_id, SequenceNumber::MAX, Some(checkpoint), true)
                    .await?
            };
            let answer = match latest {
                Some((version, row)) => {
                    anyhow::ensure!(
                        row.checkpoint <= checkpoint,
                        "objects_v2 returned a row above checkpoint {checkpoint}"
                    );
                    let key = ObjectKey(object_id, version);
                    Some(match ObjectRow::from_version_row(key, row.row)? {
                        ObjectRow::Live(object) => LatestObject::Live(object),
                        ObjectRow::Tombstone(removal) => match removal.status {
                            ObjectStatus::Deleted => LatestObject::Deleted(version),
                            ObjectStatus::Wrapped => LatestObject::Wrapped(version),
                            ObjectStatus::Live => anyhow::bail!("live tombstone at {key:?}"),
                        },
                    })
                }
                None => None,
            };
            if let Some(miss) = miss {
                miss.fill(answer.as_ref().map(|row| match row {
                    LatestObject::Live(object) => (object.version(), ObjectStatus::Live),
                    LatestObject::Deleted(version) => (*version, ObjectStatus::Deleted),
                    LatestObject::Wrapped(version) => (*version, ObjectStatus::Wrapped),
                }));
            }
            Ok(answer)
        })
        .await
    }

    /// A live mapping proves visibility. Eviction costs one point read under the
    /// caller's permit. A missing row is inconsistent, not a reason to scan again.
    async fn read_mapped_object(&self, key: ObjectKey, checkpoint: u64) -> anyhow::Result<Object> {
        let mut rows = self
            .inner
            .clone()
            .get_objects_v2_rows_stream(vec![key], None, true)
            .await?;
        let Some((found, row)) = rows.try_next().await? else {
            anyhow::bail!("cached live version {key:?} has no objects_v2 row");
        };
        // Poll through completion to propagate terminal errors and record the stream wait.
        anyhow::ensure!(rows.try_next().await?.is_none(), "extra row for {key:?}");
        anyhow::ensure!(
            found == key && row.checkpoint <= checkpoint,
            "cached live version {key:?} disagrees with objects_v2 at checkpoint {checkpoint}"
        );
        match ObjectRow::from_version_row(key, row.row)? {
            ObjectRow::Live(object) => Ok(object),
            ObjectRow::Tombstone(_) => anyhow::bail!("cached live version {key:?} is a tombstone"),
        }
    }

    /// The newest version of `object_id`, unless the object was deleted or wrapped at it, from
    /// the objects table this client reads (see [`Self::with_objects_v2`]). One range scan,
    /// under one permit.
    pub(crate) async fn get_latest_object(
        &self,
        object_id: ObjectID,
    ) -> Result<Option<Object>, RpcError> {
        let mut inner = self.inner.clone();
        if self.objects_v2 {
            return self
                .call_gated(stage::OBJECTS_V2, async move {
                    let newest = inner
                        .get_newest_object_v2(object_id, SequenceNumber::MAX, None, true)
                        .await?;
                    Ok(newest.and_then(|(_, row)| row.row.into_live()))
                })
                .await;
        }
        self.call_gated(stage::OBJECTS, inner.get_latest_object(&object_id))
            .await
    }

    /// Multi-get `object_keys` from the `objects_v2` table, live or removed, each with its row and
    /// the checkpoint that wrote it, read without live objects' contents unless `with_contents`.
    /// With `written_by`, BigTable leaves out every row written above that checkpoint, so a key
    /// yields its row only if that version was written at or below it. One multi-get, holding
    /// its permit until the stream is dropped.
    pub(crate) async fn get_objects_v2_rows_stream(
        &self,
        object_keys: Vec<ObjectKey>,
        written_by: Option<CheckpointSequenceNumber>,
        with_contents: bool,
    ) -> Result<BoxStream<'static, Result<(ObjectKey, ObjectsV2Row), anyhow::Error>>, RpcError>
    {
        let mut inner = self.inner.clone();
        self.open_gated_stream(
            stage::OBJECTS_V2,
            inner.get_objects_v2_rows_stream(object_keys, written_by, with_contents),
        )
        .await
    }

    /// The newest row of `object_id` at or below `max_version` in the `objects_v2` table, live or
    /// removed, with its version and the checkpoint that wrote it, read without live objects'
    /// contents unless `with_contents`. With `written_by`, only rows written at or below that
    /// checkpoint count, so the row is the object's state as of `max_version` at the end of that
    /// checkpoint. One single-row scan, under one permit; it reads and skips the object's versions
    /// at or below `max_version` written above `written_by`, so `written_by` should be near the
    /// served height (see [`sui_kvstore::BigTableClient::get_newest_object_v2`]).
    pub(crate) async fn get_newest_object_v2(
        &self,
        object_id: ObjectID,
        max_version: SequenceNumber,
        written_by: Option<CheckpointSequenceNumber>,
        with_contents: bool,
    ) -> Result<Option<(SequenceNumber, ObjectsV2Row)>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::OBJECTS_V2,
            inner.get_newest_object_v2(object_id, max_version, written_by, with_contents),
        )
        .await
    }

    /// The objects at `object_keys` that exist, in one multi-get of the objects table this client
    /// reads (see [`Self::with_objects_v2`]), under one permit.
    pub(crate) async fn get_objects(
        &self,
        object_keys: &[ObjectKey],
    ) -> Result<Vec<Object>, RpcError> {
        let mut inner = self.inner.clone();
        if self.objects_v2 {
            let object_keys = object_keys.to_vec();
            return self
                .call_gated(stage::OBJECTS_V2, async move {
                    inner
                        .get_objects_v2_rows_stream(object_keys, None, true)
                        .await?
                        .try_filter_map(|(_, row)| std::future::ready(Ok(row.row.into_live())))
                        .try_collect()
                        .await
                })
                .await;
        }
        self.call_gated(stage::OBJECTS, inner.get_objects(object_keys))
            .await
    }

    /// The original package ID of each of `package_ids` that has a `packages_by_id` row, as
    /// `(storage ID, original ID)` pairs, under one permit.
    pub(crate) async fn get_package_original_ids(
        &self,
        package_ids: &[ObjectID],
    ) -> Result<Vec<(ObjectID, ObjectID)>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(stage::PACKAGES, inner.get_package_original_ids(package_ids))
            .await
    }

    /// The `packages` rows for `(original ID, version)` `keys`, in one multi-get, under one
    /// permit.
    pub(crate) async fn get_packages_by_version(
        &self,
        keys: &[(ObjectID, u64)],
    ) -> Result<Vec<PackageData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(stage::PACKAGES, inner.get_packages_by_version(keys))
            .await
    }

    /// The newest version of the package `original_id` published at or before `cp_bound`,
    /// under one permit.
    pub(crate) async fn get_package_latest(
        &self,
        original_id: ObjectID,
        cp_bound: u64,
    ) -> Result<Option<PackageData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::PACKAGES,
            inner.get_package_latest(original_id, cp_bound),
        )
        .await
    }

    /// One page of the versions of the package `original_id` published at or before
    /// `cp_bound`, from one `packages` range scan, under one permit.
    pub(crate) async fn get_package_versions(
        &self,
        original_id: ObjectID,
        cp_bound: u64,
        versions: Range<u64>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<PackageData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::PACKAGES,
            inner.get_package_versions(original_id, cp_bound, versions, limit, descending),
        )
        .await
    }

    /// Read the versions of every package whose `packages_by_checkpoint` keys
    /// lie between `lower` and `upper` under one `packages` permit, held
    /// through both the index scan and the `packages` multi-get behind it (see
    /// [`KeyValueStoreReader::get_packages_by_checkpoint_range`]).
    pub(crate) async fn get_packages_by_checkpoint_range(
        &self,
        lower: Bound<PackagePublishKey>,
        upper: Bound<PackagePublishKey>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<PackageData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::PACKAGES,
            inner.get_packages_by_checkpoint_range(lower, upper, limit, descending),
        )
        .await
    }

    /// Read the original IDs in the `system_packages` table under a
    /// `packages` permit (see [`KeyValueStoreReader::get_system_package_ids`]).
    pub(crate) async fn get_system_package_ids(&self) -> Result<Vec<ObjectID>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(stage::PACKAGES, inner.get_system_package_ids())
            .await
    }

    /// The `epochs` rows for `epoch_ids`, reading only `columns` (every column if `None`). One
    /// multi-get, under one permit.
    pub(crate) async fn get_epochs_filtered(
        &self,
        epoch_ids: &[EpochId],
        columns: Option<&[&str]>,
    ) -> Result<Vec<EpochData>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(stage::EPOCHS, inner.get_epochs_filtered(epoch_ids, columns))
            .await
    }

    /// The `protocol_configs_v2` row of `protocol_version`, `None` if the table has none. One
    /// point read, under one permit.
    pub(crate) async fn get_protocol_configs_v2(
        &self,
        protocol_version: u64,
    ) -> Result<Option<ProtocolConfigV2Data>, RpcError> {
        let mut inner = self.inner.clone();
        self.call_gated(
            stage::PROTOCOL_CONFIGS,
            inner.get_protocol_configs_v2(protocol_version),
        )
        .await
    }

    /// Stream the checkpoint of each of `tx_sequence_numbers`, reading only the
    /// checkpoint-number column of `tx_seq_digest`. The permit is held for the
    /// stream's lifetime (see `gate_stream`); rows arrive in BigTable order.
    pub(crate) async fn resolve_tx_checkpoints_stream(
        &self,
        tx_sequence_numbers: Vec<u64>,
    ) -> Result<BoxStream<'static, Result<(u64, CheckpointSequenceNumber), anyhow::Error>>, RpcError>
    {
        let mut inner = self.inner.clone();
        self.open_gated_stream(
            stage::TX_CP_RESOLVE,
            inner.resolve_tx_checkpoints_stream(tx_sequence_numbers),
        )
        .await
    }

    /// Eval a `BitmapQuery`. Bitmap scans stay outside the downstream request
    /// semaphore; each unique stored dimension key in the query is one
    /// concurrent Bigtable scan. Filter validation caps a request at
    /// `max_bitmap_filter_literals` literals, and a transaction filter's
    /// `AffectedAddress` literal also scans the `Sender` dimension, so one
    /// request runs at most twice `max_bitmap_filter_literals` concurrent
    /// Bigtable scans. The synthetic tx universe key is generated in memory
    /// and never read from Bigtable. `pacing` decides which scan watermarks
    /// reach the stream (see [`crate::operation::QueryContext::watermark_pacing`]).
    ///
    /// `budget` is raised to the query's unique leaf count when it is lower,
    /// so every leaf stream can report its first bucket before `SCAN_LIMIT`.
    /// Config validation keeps `budget >= max_bitmap_filter_literals`, but a
    /// query can have more leaves than literals: a transaction filter's
    /// `AffectedAddress` literal also scans the `Sender` dimension, and an
    /// exclude-only term adds a synthetic universe include.
    pub(crate) fn eval_bitmap_query_stream<F>(
        &self,
        query: BitmapQuery,
        range: Range<u64>,
        spec: BitmapIndexSpec,
        direction: ScanDirection,
        budget: u64,
        policy: SkipPolicy,
        pacing: WatermarkPacing,
        on_metrics: F,
    ) -> BoxStream<'static, Result<Watermarked<u64>, ScanStop>>
    where
        F: FnOnce(sui_inverted_index::BitmapScanMetrics) + Send + 'static,
    {
        let budget = budget.max(query.unique_leaf_count() as u64);
        BigTableBitmapSource::new(self.inner.clone(), spec)
            .eval_bitmap_query_stream(query, range, direction, budget, policy, pacing, on_metrics)
    }

    async fn acquire(&self, stage: &'static str) -> Result<LimitedPermit, RpcError> {
        acquire_limited(self.limiter.clone(), self.context.clone(), stage)
            .await
            .map_err(|_| RpcError::new(tonic::Code::Internal, "request concurrency limiter closed"))
    }

    /// Open a streaming read under a `stage` permit. The permit stays with the
    /// returned stream until it is dropped, and records how the read ended.
    async fn open_gated_stream<T, S>(
        &self,
        stage: &'static str,
        open: impl Future<Output = anyhow::Result<S>>,
    ) -> Result<BoxStream<'static, Result<T, anyhow::Error>>, RpcError>
    where
        T: Send + 'static,
        S: Stream<Item = anyhow::Result<T>> + Send + 'static,
    {
        self.open_gated_stream_with_rows_limit(stage, open, None)
            .await
    }

    /// [`Self::open_gated_stream`] for a read that BigTable ends after
    /// `rows_limit` rows, when set (see [`gate_stream`]).
    async fn open_gated_stream_with_rows_limit<T, S>(
        &self,
        stage: &'static str,
        open: impl Future<Output = anyhow::Result<S>>,
        rows_limit: Option<usize>,
    ) -> Result<BoxStream<'static, Result<T, anyhow::Error>>, RpcError>
    where
        T: Send + 'static,
        S: Stream<Item = anyhow::Result<T>> + Send + 'static,
    {
        let mut permit = self.acquire(stage).await?;
        match open.await {
            Ok(inner) => Ok(gate_stream(permit, inner.boxed(), rows_limit)),
            Err(error) => {
                permit.finish(ReadOutcome::Failed);
                Err(RpcError::from(error))
            }
        }
    }

    /// Run a read that returns its whole result under a `stage` permit.
    async fn call_gated<T>(
        &self,
        stage: &'static str,
        call: impl Future<Output = anyhow::Result<T>>,
    ) -> Result<T, RpcError> {
        let mut permit = self.acquire(stage).await?;
        let result = call.await;
        permit.finish(if result.is_ok() {
            ReadOutcome::Completed
        } else {
            ReadOutcome::Failed
        });
        result.map_err(RpcError::from)
    }

    /// Place a scan frontier by the one `tx_seq_digest` row `placement` names
    /// (see [`RowPlacement::transaction_boundary`] and
    /// [`RowPlacement::event_boundary`]), or at [`LedgerPoint::GENESIS`],
    /// without a read, for the ascending genesis frontier, which covers no
    /// checkpoint. A missing row is `Internal`.
    pub(crate) async fn place_frontier(
        &self,
        placement: Option<RowPlacement>,
    ) -> Result<LedgerPoint, RpcError> {
        let Some(placement) = placement else {
            return Ok(LedgerPoint::GENESIS);
        };
        let position = self
            .tx_checkpoint_position(placement.tx_seq)
            .await?
            .ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!(
                        "missing checkpoint mapping for transaction sequence number {}",
                        placement.tx_seq
                    ),
                )
            })?;
        Ok(placement.point(position.checkpoint_number, position.tx_offset as u64))
    }

    /// Build a resolver closure for tx-bitmap watermarks (identity
    /// decode). Hand directly to [`crate::pipeline::resolve_scan_watermarks`].
    pub(crate) fn tx_wm_resolver(
        &self,
        direction: ScanDirection,
    ) -> impl Fn(u64) -> WmResolverFut + Send + 'static {
        let client = self.clone();
        move |position| {
            let client = client.clone();
            Box::pin(async move {
                client
                    .place_frontier(RowPlacement::transaction_boundary(position, direction))
                    .await
                    .map_err(|e| ScanStop::Fault(anyhow::Error::new(e)))
            })
        }
    }

    /// Build a resolver closure for event-bitmap watermarks. Hand directly to
    /// [`crate::pipeline::resolve_scan_watermarks`].
    pub(crate) fn event_wm_resolver(
        &self,
        direction: ScanDirection,
    ) -> impl Fn(IntraTxCoordinate) -> WmResolverFut + Send + 'static {
        let client = self.clone();
        move |position| {
            let client = client.clone();
            Box::pin(async move {
                client
                    .place_frontier(RowPlacement::event_boundary(position, direction))
                    .await
                    .map_err(|e| ScanStop::Fault(anyhow::Error::new(e)))
            })
        }
    }
}

/// Future returned by resolver closures from
/// [`BigTableClient::tx_wm_resolver`] and [`BigTableClient::event_wm_resolver`].
pub(crate) type WmResolverFut =
    std::pin::Pin<Box<dyn Future<Output = Result<LedgerPoint, ScanStop>> + Send>>;

/// How a gated read ended, recorded once when its permit is released.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReadOutcome {
    /// The logical read completed, including a stream that reached its row limit.
    Completed,
    /// BigTable or decoding returned an error.
    Failed,
    /// The caller dropped its read before completing or failing.
    Cancelled,
}

impl ReadOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

struct LimitedPermit {
    _permit: OwnedSemaphorePermit,
    context: Arc<BigTableClientContext>,
    stage: &'static str,
    acquired_at: Instant,
    /// `Cancelled` until the read records how it ended.
    outcome: ReadOutcome,
}

impl LimitedPermit {
    fn finish(&mut self, outcome: ReadOutcome) {
        self.outcome = outcome;
    }
}

impl Drop for LimitedPermit {
    fn drop(&mut self) {
        let hold_ms = self.acquired_at.elapsed().as_secs_f64() * 1000.0;
        let metrics = &self.context.metrics;
        let method = self.context.method;
        metrics
            .permit_hold_ms
            .with_label_values(&[method, self.stage])
            .observe(hold_ms);
        metrics
            .reads_finished
            .with_label_values(&[method, self.stage, self.outcome.label()])
            .inc();
        record_release(&self.context);
    }
}

async fn acquire_limited(
    limiter: Arc<Semaphore>,
    context: Arc<BigTableClientContext>,
    stage: &'static str,
) -> Result<LimitedPermit, tokio::sync::AcquireError> {
    let start = Instant::now();
    let permit = limiter.acquire_owned().await?;
    let acquired_at = Instant::now();
    record_acquired(&context, stage, acquired_at.duration_since(start));
    Ok(LimitedPermit {
        _permit: permit,
        context,
        stage,
        acquired_at,
        outcome: ReadOutcome::Cancelled,
    })
}

fn record_acquired(context: &BigTableClientContext, stage: &'static str, wait: Duration) {
    let wait_ms = wait.as_secs_f64() * 1000.0;
    context
        .metrics
        .permit_wait_ms
        .with_label_values(&[context.method, stage])
        .observe(wait_ms);
    context
        .metrics
        .reads_started
        .with_label_values(&[context.method, stage])
        .inc();
    context.ops_count.fetch_add(1, Ordering::Relaxed);
    let active = context.active_permits.fetch_add(1, Ordering::AcqRel) + 1;
    context.peak_used.fetch_max(active, Ordering::Relaxed);
}

fn record_release(context: &BigTableClientContext) {
    let previous = context
        .active_permits
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |active| {
            active.checked_sub(1)
        })
        .unwrap_or(0);
    debug_assert!(previous > 0, "limited client permit release underflow");
}

/// Wrap a stream so that `permit` is held until the stream is dropped (either
/// by full drain, early termination by the consumer, or cancellation
/// propagating through `Drop`). Items and errors pass through unchanged; the
/// permit records the read as completed when the inner stream ends, failed
/// when it yields an error, and cancelled if dropped before either. A read
/// bounded by `rows_limit` also records completed when its last requested row
/// arrives. This does not imply that the transport has consumed the trailers.
fn gate_stream<T>(
    mut permit: LimitedPermit,
    inner: BoxStream<'static, Result<T, anyhow::Error>>,
    rows_limit: Option<usize>,
) -> BoxStream<'static, Result<T, anyhow::Error>>
where
    T: Send + 'static,
{
    async_stream::try_stream! {
        futures::pin_mut!(inner);
        let mut rows = 0;
        while let Some(row) = inner.next().await {
            if row.is_err() {
                permit.finish(ReadOutcome::Failed);
            }
            let row = row?;
            rows += 1;
            if rows_limit == Some(rows) {
                permit.finish(ReadOutcome::Completed);
            }
            yield row;
        }
        permit.finish(ReadOutcome::Completed);
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use anyhow::anyhow;
    use futures::TryStreamExt;
    use futures::stream;
    use prometheus::proto::MetricFamily;

    use super::*;
    use sui_kvstore::tables::tx_seq_digest;
    use sui_rpc_api::ledger_history::cursor::LedgerPoint;

    /// A `tx_cp_resolve` permit, plus the registry its metrics are recorded in.
    async fn test_permit(limiter: &Arc<Semaphore>) -> (LimitedPermit, Registry) {
        let (metrics, registry) = Metrics::for_testing();
        let context = test_context(metrics, "list_events");
        let permit = acquire_limited(limiter.clone(), context, stage::TX_CP_RESOLVE)
            .await
            .unwrap();
        (permit, registry)
    }

    /// Value of `kv_rpc_bigtable_reads_finished_total` for one outcome.
    fn reads_finished(registry: &Registry, outcome: &str) -> u64 {
        let families = registry.gather();
        family(&families, "kv_rpc_bigtable_reads_finished_total")
            .get_metric()
            .iter()
            .filter(|m| {
                m.get_label()
                    .iter()
                    .any(|label| label.name() == "outcome" && label.value() == outcome)
            })
            .map(|m| m.get_counter().value() as u64)
            .sum()
    }

    /// `gate_stream` should hold the permit until the wrapped stream is
    /// dropped. With a capacity-1 semaphore, the wrapped stream's existence
    /// blocks any other acquire, even between yields. Reading the inner
    /// stream to its end records the read as completed.
    #[tokio::test(start_paused = true)]
    async fn gate_stream_holds_permit_for_full_drain() {
        let limiter = Arc::new(Semaphore::new(1));
        let (permit, registry) = test_permit(&limiter).await;
        assert_eq!(limiter.available_permits(), 0);

        let inner: BoxStream<'static, Result<u64, anyhow::Error>> =
            stream::iter(vec![Ok(1u64), Ok(2), Ok(3)]).boxed();
        let mut wrapped = gate_stream(permit, inner, None);

        for expected in 1u64..=3 {
            let item = wrapped.try_next().await.unwrap().unwrap();
            assert_eq!(item, expected);
            assert_eq!(
                limiter.available_permits(),
                0,
                "permit should still be held mid-drain"
            );
        }
        assert!(wrapped.try_next().await.unwrap().is_none());
        // Dropping the stream releases the permit.
        drop(wrapped);
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(reads_finished(&registry, "completed"), 1);
        assert_eq!(reads_finished(&registry, "cancelled"), 0);
    }

    /// Dropping the wrapped stream early — before the inner stream is
    /// drained — should release the permit immediately and record the read
    /// as cancelled.
    #[tokio::test(start_paused = true)]
    async fn gate_stream_releases_permit_on_early_drop() {
        let limiter = Arc::new(Semaphore::new(1));
        let (permit, registry) = test_permit(&limiter).await;
        assert_eq!(limiter.available_permits(), 0);

        // Wrap an infinite stream so we can drop in the middle.
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_clone = counter.clone();
        let inner: BoxStream<'static, Result<u64, anyhow::Error>> =
            stream::repeat_with(move || {
                let n = counter_clone.fetch_add(1, Ordering::SeqCst);
                Ok(n as u64)
            })
            .boxed();
        let mut wrapped = gate_stream(permit, inner, None);

        let _ = wrapped.try_next().await.unwrap().unwrap();
        let _ = wrapped.try_next().await.unwrap().unwrap();
        assert_eq!(limiter.available_permits(), 0);

        drop(wrapped);
        // The drop is synchronous; the permit is released immediately.
        // (`tokio::sync::Semaphore` doesn't need yield-to-runtime to observe
        // the release.)
        tokio::time::sleep(Duration::from_millis(0)).await;
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(reads_finished(&registry, "cancelled"), 1);
        assert_eq!(reads_finished(&registry, "completed"), 0);
    }

    /// Inner errors should propagate through unchanged; the permit should
    /// still release on the resulting stream-end, and the read is recorded
    /// as failed rather than cancelled.
    #[tokio::test(start_paused = true)]
    async fn gate_stream_propagates_inner_error() {
        let limiter = Arc::new(Semaphore::new(1));
        let (permit, registry) = test_permit(&limiter).await;

        let inner: BoxStream<'static, Result<u64, anyhow::Error>> =
            stream::iter(vec![Ok::<u64, anyhow::Error>(1u64), Err(anyhow!("boom"))]).boxed();
        let mut wrapped = gate_stream(permit, inner, None);

        assert_eq!(wrapped.try_next().await.unwrap().unwrap(), 1);
        let err = wrapped.try_next().await.unwrap_err();
        assert!(err.to_string().contains("boom"), "got: {err}");

        drop(wrapped);
        tokio::time::sleep(Duration::from_millis(0)).await;
        assert_eq!(limiter.available_permits(), 1);
        assert_eq!(reads_finished(&registry, "failed"), 1);
        assert_eq!(reads_finished(&registry, "cancelled"), 0);
    }

    /// A read that returns its whole result records completed when it
    /// returns, and cancelled when its future is dropped with the read in
    /// flight.
    #[tokio::test]
    async fn whole_result_read_records_completed_and_cancelled() {
        let (ctx, registry, mock, server) =
            crate::v2::test_utils::query_context_with_mock_and_registry("list_events", 1).await;
        let checkpoint = sui_types::test_checkpoint_data_builder::TestCheckpointBuilder::new(0)
            .start_transaction(0)
            .finish_transaction()
            .build_checkpoint();
        sui_kvstore::testing::insert_checkpoint_rows(&mock, &checkpoint).await;
        let client = ctx.client();

        let position = client
            .tx_checkpoint_position(0)
            .await
            .unwrap()
            .expect("transaction 0 has a row");
        assert_eq!((position.checkpoint_number, position.tx_offset), (0, 0));
        assert_eq!(reads_finished(&registry, "completed"), 1);

        // The mock holds its response far longer than the timeout, so the
        // read is still in flight when the timeout drops it.
        mock.set_read_rows_latency(Duration::from_secs(60)).await;
        let in_flight =
            tokio::time::timeout(Duration::from_millis(50), client.tx_checkpoint_position(0)).await;
        assert!(in_flight.is_err(), "the read should still be in flight");
        assert_eq!(reads_finished(&registry, "cancelled"), 1);

        let families = registry.gather();
        let started: f64 = family(&families, "kv_rpc_bigtable_reads_started_total")
            .get_metric()
            .iter()
            .map(|m| m.get_counter().value())
            .sum();
        assert_eq!(started, 2.0);
        server.abort();
    }

    /// Frontiers are placed by the one `tx_seq_digest` row their
    /// [`RowPlacement`] names: ascending by the transaction before the boundary,
    /// descending by the one after it. A frontier's row is always indexed.
    /// Each read restricts the row to its `tx_offset` and checkpoint-number
    /// columns.
    #[tokio::test]
    async fn places_frontiers_by_one_row() {
        let (ctx, _registry, mock, server) =
            crate::v2::test_utils::query_context_with_mock_and_registry("list_events", 2).await;
        // Checkpoint 0 holds transactions 0 and 1, checkpoint 1 transaction 2.
        let mut builder = sui_types::test_checkpoint_data_builder::TestCheckpointBuilder::new(0)
            .start_transaction(0)
            .finish_transaction()
            .start_transaction(1)
            .finish_transaction();
        let first = builder.build_checkpoint();
        let second = builder
            .start_transaction(2)
            .finish_transaction()
            .build_checkpoint();
        for checkpoint in [&first, &second] {
            sui_kvstore::testing::insert_checkpoint_rows(&mock, checkpoint).await;
        }
        let client = ctx.client();
        mock.clear_read_rows_calls().await;
        let ascending = ScanDirection::Ascending;
        let descending = ScanDirection::Descending;
        for (placement, expected) in [
            // After transaction 1, the last of checkpoint 0: an index past its end.
            (
                RowPlacement::transaction_boundary(2, ascending),
                LedgerPoint::transaction(0, 2),
            ),
            (
                RowPlacement::transaction_boundary(2, descending),
                LedgerPoint::transaction(1, 0),
            ),
            (
                RowPlacement::transaction_boundary(0, ascending),
                LedgerPoint::GENESIS,
            ),
            (
                RowPlacement::event_boundary(
                    IntraTxCoordinate {
                        tx_seq: 1,
                        index: 3,
                    },
                    ascending,
                ),
                LedgerPoint::event(0, 1, 3),
            ),
        ] {
            assert_eq!(
                client.place_frontier(placement).await.unwrap(),
                expected,
                "{placement:?}"
            );
        }
        let missing = client
            .place_frontier(RowPlacement::transaction_boundary(9, descending))
            .await
            .expect_err("a frontier's row is always indexed");
        assert_eq!(
            missing.into_status_proto().code,
            tonic::Code::Internal as i32
        );
        let frontier_reads: Vec<_> = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|call| call.table == tx_seq_digest::NAME)
            .collect();
        // One read per non-genesis placement, the missing row included.
        assert_eq!(frontier_reads.len(), 4, "{frontier_reads:?}");
        for call in frontier_reads {
            assert_eq!(
                call.column_qualifiers
                    .expect("frontier reads filter tx_seq_digest columns"),
                [
                    tx_seq_digest::col::CHECKPOINT_NUMBER.as_bytes(),
                    tx_seq_digest::col::TX_OFFSET.as_bytes(),
                ],
            );
        }
        server.abort();
    }

    /// Find the metric family with the given name in a gathered registry
    /// snapshot, panicking if absent.
    fn family<'a>(families: &'a [MetricFamily], name: &str) -> &'a MetricFamily {
        families
            .iter()
            .find(|f| f.name() == name)
            .unwrap_or_else(|| panic!("metric family {name} not registered"))
    }

    /// Total observation count summed across every label series in a
    /// histogram family.
    fn histogram_sample_count(family: &MetricFamily) -> u64 {
        family
            .get_metric()
            .iter()
            .map(|m| m.get_histogram().get_sample_count())
            .sum()
    }

    /// Build a `BigTableClientContext` directly without instantiating a real
    /// `BigTableClient`. Tests exercise limiter accounting and `Drop` against
    /// the context, which is sufficient; the rest of `BigTableClient` is thin
    /// passthrough to `sui_kvstore::BigTableClient`.
    fn test_context(metrics: Arc<Metrics>, method: &'static str) -> Arc<BigTableClientContext> {
        Arc::new(BigTableClientContext {
            metrics,
            method,
            active_permits: AtomicUsize::new(0),
            peak_used: AtomicUsize::new(0),
            ops_count: AtomicUsize::new(0),
        })
    }

    #[test]
    fn record_acquired_tracks_active_peak_and_release() {
        let (metrics, registry) = Metrics::for_testing();
        let context = test_context(metrics, "list_transactions");

        record_acquired(&context, stage::TRANSACTIONS, Duration::from_millis(7));
        assert_eq!(context.ops_count.load(Ordering::Relaxed), 1);
        assert_eq!(context.active_permits.load(Ordering::Relaxed), 1);
        assert_eq!(context.peak_used.load(Ordering::Relaxed), 1);

        record_acquired(&context, stage::OBJECTS, Duration::from_millis(3));
        assert_eq!(context.ops_count.load(Ordering::Relaxed), 2);
        assert_eq!(context.active_permits.load(Ordering::Relaxed), 2);
        assert_eq!(context.peak_used.load(Ordering::Relaxed), 2);

        record_release(&context);
        assert_eq!(context.active_permits.load(Ordering::Relaxed), 1);
        assert_eq!(context.peak_used.load(Ordering::Relaxed), 2);
        record_release(&context);
        assert_eq!(context.active_permits.load(Ordering::Relaxed), 0);

        drop(context);
        let families = registry.gather();
        assert_eq!(
            histogram_sample_count(family(&families, "kv_rpc_bigtable_permit_wait_ms")),
            2
        );
        assert_eq!(
            histogram_sample_count(family(&families, "kv_rpc_bigtable_permits_peak")),
            1,
            "permits_peak observed once on context drop"
        );
        assert_eq!(
            histogram_sample_count(family(&families, "kv_rpc_bigtable_ops_total")),
            1,
            "ops_total observed once on context drop"
        );
    }

    #[tokio::test]
    async fn limited_permit_records_hold_once_on_drop() {
        let (metrics, registry) = Metrics::for_testing();
        let context = test_context(metrics, "list_transactions");
        let limiter = Arc::new(Semaphore::new(1));

        let permit = acquire_limited(limiter.clone(), context.clone(), stage::TX_CP_RESOLVE)
            .await
            .unwrap();
        assert_eq!(limiter.available_permits(), 0);

        drop(permit);
        assert_eq!(limiter.available_permits(), 1);
        drop(context);

        let families = registry.gather();
        let permit_hold = family(&families, "kv_rpc_bigtable_permit_hold_ms");
        assert_eq!(histogram_sample_count(permit_hold), 1);
        let labels = permit_hold.get_metric()[0].get_label();
        assert!(
            labels
                .iter()
                .any(|label| label.name() == "method" && label.value() == "list_transactions")
        );
        assert!(
            labels
                .iter()
                .any(|label| label.name() == "stage" && label.value() == "tx_cp_resolve")
        );
    }

    #[test]
    fn stage_labels_are_bounded_and_counted() {
        let (metrics, registry) = Metrics::for_testing();
        let context = test_context(metrics, "list_events");

        record_acquired(&context, stage::TRANSACTIONS, Duration::from_millis(1));
        record_acquired(&context, stage::OBJECTS, Duration::from_millis(2));
        record_release(&context);
        record_release(&context);
        drop(context);

        let families = registry.gather();
        assert_eq!(
            histogram_sample_count(family(&families, "kv_rpc_bigtable_permits_peak")),
            1,
            "permits_peak observed once on context drop"
        );
        assert_eq!(
            histogram_sample_count(family(&families, "kv_rpc_bigtable_ops_total")),
            1,
            "ops_total observed once on context drop"
        );
        assert_eq!(
            histogram_sample_count(family(&families, "kv_rpc_bigtable_permit_wait_ms")),
            2,
            "one permit_wait observation per successful acquire"
        );

        let permit_wait = family(&families, "kv_rpc_bigtable_permit_wait_ms");
        let by_stage: std::collections::BTreeMap<String, u64> = permit_wait
            .get_metric()
            .iter()
            .map(|m| {
                let stage = m
                    .get_label()
                    .iter()
                    .find(|l| l.name() == "stage")
                    .unwrap()
                    .value()
                    .to_string();
                (stage, m.get_histogram().get_sample_count())
            })
            .collect();
        assert_eq!(by_stage.get("transactions"), Some(&1));
        assert_eq!(by_stage.get("objects"), Some(&1));
    }

    #[tokio::test]
    async fn one_listing_permit_covers_serial_cache_bursts_and_cancellation() {
        use sui_indexer_alt_framework_store_traits::CommitterWatermark;
        use sui_kvstore::ObjectStatus;
        use sui_kvstore::tables::{objects, objects_v2};
        use sui_kvstore::testing::MockBigtableServer;
        use sui_types::digests::TransactionDigest;

        let mock = MockBigtableServer::new();
        let id = ObjectID::from_single_byte(42);
        let v = SequenceNumber::from_u64;
        let key = |n| Bytes::from(objects_v2::encode_key(&ObjectKey(id, v(n))));
        let cells =
            objects::encode_tombstone(ObjectStatus::Deleted, &TransactionDigest::random()).unwrap();
        for n in 1..=130 {
            mock.insert_row(objects_v2::NAME, key(n), cells.to_vec())
                .await;
        }
        let (addr, _server) = mock.start().await.unwrap();
        let mut inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .unwrap()
            .with_read_cache(64 << 20)
            .with_cache_progress(|_| {
                Some(CommitterWatermark {
                    checkpoint_hi_inclusive: 1,
                    epoch_hi_inclusive: 0,
                    tx_hi: 1,
                    timestamp_ms_hi_inclusive: 0,
                })
            });
        inner
            .object_versions_v2_stream_at_checkpoint(id, v(2)..=v(129), 128, true, true, 1)
            .await
            .unwrap()
            .try_for_each(|_| async { Ok(()) })
            .await
            .unwrap();
        let (metrics, registry) = Metrics::for_testing();
        let client = BigTableClient::new(inner, 1, metrics, "list_object_versions");
        for cancel in [true, false] {
            mock.clear_read_rows_calls().await;
            let gate = mock.pause_next_read_rows(None).await;
            let mut rows = client
                .object_versions_v2_stream(id, v(1)..=v(130), 130, true, true, 1)
                .await
                .unwrap();
            gate.wait_for_arrival().await;
            // Give any speculative ReadRows task a chance to reach the server.
            for _ in 0..8 {
                assert!(futures::poll!(rows.try_next()).is_pending());
                tokio::task::yield_now().await;
            }
            assert_eq!(client.limiter.available_permits(), 0);
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].row_keys, [key(130)]);
            if cancel {
                drop(rows);
                gate.wait_for_drop().await;
                assert_eq!(mock.read_rows_calls().await.len(), 1);
                assert_eq!(client.limiter.available_permits(), 1);
                continue;
            }
            gate.release();
            for n in (2..=130).rev() {
                assert_eq!(rows.try_next().await.unwrap().unwrap().0, v(n));
            }
            assert_eq!(mock.read_rows_calls().await.len(), 1);
            assert_eq!(client.limiter.available_permits(), 0);
            assert_eq!(rows.try_next().await.unwrap().unwrap().0, v(1));
            assert!(rows.try_next().await.unwrap().is_none());
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].row_keys, [key(1)]);
            assert_eq!(calls[1].rows_limit, 1);
        }
        assert_eq!(reads_finished(&registry, "cancelled"), 1);
        assert_eq!(reads_finished(&registry, "completed"), 1);
    }

    #[tokio::test]
    async fn inconsistent_live_mapping_fails_without_falling_back_to_a_scan() {
        use crate::v2::test_utils::insert_history;
        use sui_kvstore::testing::MockBigtableServer;

        let mock = MockBigtableServer::new();
        let (addr, _server) = mock.start().await.unwrap();
        let inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .unwrap();
        let cache = Arc::new(VersionCache::new(64 << 10, &Registry::new()));
        cache.reset(Some(10));
        let client = BigTableClient::new(inner, 1, Metrics::for_testing().0, "SimulateTransaction")
            .with_version_cache(Some(cache.clone()));
        for (n, history) in [
            (1, &[][..]),
            (2, &[(10, 1, ObjectStatus::Wrapped)][..]),
            (3, &[(11, 1, ObjectStatus::Live)][..]),
        ] {
            let id = ObjectID::from_single_byte(n);
            insert_history(&mock, id, history).await;
            cache
                .lookup(id, 10)
                .unwrap_err()
                .fill(Some((SequenceNumber::from_u64(1), ObjectStatus::Live)));
            assert!(
                client
                    .get_latest_object_at_checkpoint(id, 10)
                    .await
                    .is_err()
            );
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert!(calls[0].row_ranges.is_empty());
            mock.clear_read_rows_calls().await;
        }
    }

    #[tokio::test]
    async fn simulation_shares_latest_contents_with_exact_reads_and_handles_partial_eviction() {
        use sui_indexer_alt_framework_store_traits::CommitterWatermark;
        use sui_kvstore::tables::{objects, objects_v2};
        use sui_kvstore::testing::MockBigtableServer;
        use sui_types::object::Owner;

        use crate::v2::test_utils::checkpoint_cell_timestamp_micros;

        let id = ObjectID::from_single_byte(42);
        let version = SequenceNumber::from_u64(5);
        let mock = MockBigtableServer::new();
        let (addr, _server) = mock.start().await.unwrap();
        let inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .unwrap()
            .with_read_cache(64 << 20)
            .with_cache_progress(|_| {
                Some(CommitterWatermark {
                    checkpoint_hi_inclusive: 10,
                    ..Default::default()
                })
            });
        let (metrics, registry) = Metrics::for_testing();
        let cache = Arc::new(VersionCache::new(64 << 10, &registry));
        cache.reset(Some(10));
        let mut client = BigTableClient::new(inner, 1, metrics, "SimulateTransaction")
            .with_version_cache(Some(cache.clone()));
        let object = Object::with_id_owner_version_for_testing(id, version, Owner::Immutable);
        let key = ObjectKey(id, version);
        mock.insert_row_at(
            objects_v2::NAME,
            objects_v2::encode_key(&key),
            objects::encode(&object).unwrap(),
            checkpoint_cell_timestamp_micros(10),
        )
        .await;
        let expected = Some(LatestObject::Live(object.clone()));
        let latest = async |client: &BigTableClient| {
            client
                .get_latest_object_at_checkpoint(id, 10)
                .await
                .unwrap()
        };
        assert_eq!(latest(&client).await, expected);
        let cold = mock.read_rows_calls().await;
        assert_eq!(cold.len(), 1);
        assert_eq!(cold[0].rows_limit, 1);
        mock.clear_read_rows_calls().await;
        assert_eq!(latest(&client).await, expected);
        assert_eq!(reads_finished(&registry, "completed"), 2);
        assert!(mock.read_rows_calls().await.is_empty());

        // Keep the mapping but replace only the payload cache.
        client.inner = client.inner.with_read_cache(64 << 20);
        assert_eq!(latest(&client).await, expected);
        assert_eq!(latest(&client).await, expected);
        let point = mock.read_rows_calls().await;
        assert_eq!(point.len(), 1);
        assert_eq!(point[0].row_keys.len(), 1);
        assert!(point[0].row_ranges.is_empty());
        mock.clear_read_rows_calls().await;

        // Keep the payload but drop the mapping: one scan returns the answer itself.
        cache.reset(Some(10));
        assert_eq!(latest(&client).await, expected);
        let scan = mock.read_rows_calls().await;
        assert_eq!(scan.len(), 1);
        assert_eq!(scan[0].rows_limit, 1);
        mock.clear_read_rows_calls().await;

        // Invalidation closes the mapping but the historical payload is immutable.
        cache.advance(10, 11, id.as_ref()).unwrap();
        let rows: Vec<_> = client
            .get_objects_v2_rows_stream(vec![key], None, true)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(rows[0].1.row, ObjectVersionRow::Live(Some(object)));
        assert!(mock.read_rows_calls().await.is_empty());

        // Without coverage the ordinary as-of cache still serves equal bounds.
        cache.reset(None);
        assert_eq!(latest(&client).await, expected);
        assert_eq!(latest(&client).await, expected);
        assert_eq!(mock.read_rows_calls().await.len(), 1);
    }

    /// With `objects_v2`, the object reads find live objects in the `objects_v2` table, skip
    /// removed ones, and read nothing from `objects`, so `objects` can be dropped. That covers
    /// the reads of the transaction and checkpoint renderers, `GetPackage` and the package
    /// resolver.
    #[tokio::test]
    async fn objects_v2_reads_never_touch_the_objects_table() {
        use sui_kvstore::tables::objects;
        use sui_kvstore::tables::objects_v2;
        use sui_kvstore::testing::MockBigtableServer;
        use sui_package_resolver::PackageStore;
        use sui_types::base_types::SuiAddress;
        use sui_types::digests::TransactionDigest;
        use sui_types::object::Owner;

        use crate::package_store::BigTablePackageStore;
        use crate::v2::test_utils::checkpoint_cell_timestamp_micros;
        use sui_kvstore::ObjectStatus;

        let live_id = ObjectID::random();
        let removed_id = ObjectID::random();
        let [v1, v2] = [1, 2].map(SequenceNumber::from_u64);
        let live = Object::with_id_owner_version_for_testing(
            live_id,
            v1,
            Owner::AddressOwner(SuiAddress::ZERO),
        );
        let removed = Object::with_id_owner_version_for_testing(
            removed_id,
            v1,
            Owner::AddressOwner(SuiAddress::ZERO),
        );
        let mock = MockBigtableServer::new();
        for (object_key, cells) in [
            (
                ObjectKey(live_id, v1),
                objects::encode(&live).unwrap().to_vec(),
            ),
            (
                ObjectKey(removed_id, v1),
                objects::encode(&removed).unwrap().to_vec(),
            ),
            (
                ObjectKey(removed_id, v2),
                objects::encode_tombstone(ObjectStatus::Deleted, &TransactionDigest::random())
                    .unwrap()
                    .to_vec(),
            ),
        ] {
            mock.insert_row_at(
                objects_v2::NAME,
                objects_v2::encode_key(&object_key),
                cells,
                checkpoint_cell_timestamp_micros(1),
            )
            .await;
        }
        let (addr, _server) = mock.start().await.unwrap();
        let inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .unwrap();
        let client = BigTableClient::new(inner.clone(), 2, Metrics::for_testing().0, "test")
            .with_objects_v2(true);
        let keys = [
            ObjectKey(live_id, v1),
            ObjectKey(removed_id, v2),
            ObjectKey(ObjectID::random(), v1),
        ];

        assert_eq!(client.get_objects(&keys).await.unwrap(), vec![live.clone()]);
        let streamed: Vec<Object> = client
            .get_objects_stream(keys.to_vec())
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(streamed, vec![live.clone()]);
        assert_eq!(client.get_latest_object(live_id).await.unwrap(), Some(live));
        assert_eq!(client.get_latest_object(removed_id).await.unwrap(), None);

        // The package resolver finds the object in `objects_v2`: it is not a package, where an
        // `objects` read would have found nothing.
        let package_store = BigTablePackageStore::new(inner, true);
        assert!(matches!(
            package_store.fetch(live_id.into()).await,
            Err(sui_package_resolver::error::Error::NotAPackage(_)),
        ));

        let calls = mock.read_rows_calls().await;
        assert!(calls.iter().all(|call| call.table == objects_v2::NAME));
        assert!(!calls.is_empty());
    }
}
