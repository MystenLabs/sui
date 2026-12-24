// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

mod auth_channel;
pub mod bitmap_query;
mod cache;
mod channel_pool;
mod flow_control;
mod policy;
#[cfg(test)]
mod raw_h2_server;
mod read_rows_retry;

use std::collections::HashMap;
use std::future::Future;
use std::ops::Bound;
use std::ops::Range;
use std::ops::RangeInclusive;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream::BoxStream;
use gcp_auth::TokenProvider;
use mysten_common::ZipDebugEqIteratorExt;
use prometheus::Registry;
use sui_futures::task::TaskGuard;
use sui_inverted_index::ScanDirection;
use sui_types::base_types::EpochId;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::base_types::TransactionDigest;
use sui_types::digests::CheckpointDigest;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::object::Object;
use sui_types::storage::ObjectKey;
use sui_types::storage::PackagePublishKey;
use tonic::Code;
use tonic::transport::Certificate;
use tonic::transport::Channel;
use tonic::transport::ClientTlsConfig;

use auth_channel::AuthChannel;
use auth_channel::bigtable_features_header;
pub use channel_pool::ChannelHealthConfig;
use channel_pool::ChannelPool;
use channel_pool::ChannelPrimer;
pub use channel_pool::PoolConfig;
use channel_pool::is_quarantine_cancellation;
use flow_control::BatchWriteFlowController;
use flow_control::WriteAdmission;
use flow_control::is_overload_error;
use policy::Read;
pub use read_rows_retry::ReadRowsRetryConfig;
use read_rows_retry::ResumableReadRows;

use crate::CheckpointData;
use crate::EpochData;
use crate::KeyValueStoreReader;
use crate::PackageData;
use crate::ProtocolConfigData;
use crate::ProtocolConfigV2Data;
use crate::TransactionData;
use crate::TransactionEventsData;
use crate::TxCheckpointPosition;
use crate::TxSeqDigestData;
use crate::WatermarkV0;
use crate::WatermarkV1;
use crate::bigtable::metrics::KvMetrics;
use crate::bigtable::proto::bigtable::v2::CheckAndMutateRowRequest;
use crate::bigtable::proto::bigtable::v2::MutateRowsRequest;
use crate::bigtable::proto::bigtable::v2::Mutation;
use crate::bigtable::proto::bigtable::v2::PingAndWarmRequest;
use crate::bigtable::proto::bigtable::v2::ReadRowsRequest;
use crate::bigtable::proto::bigtable::v2::ReadRowsResponse;
use crate::bigtable::proto::bigtable::v2::RowFilter;
use crate::bigtable::proto::bigtable::v2::RowRange;
use crate::bigtable::proto::bigtable::v2::RowSet;
use crate::bigtable::proto::bigtable::v2::TimestampRange;
use crate::bigtable::proto::bigtable::v2::ValueRange;
use crate::bigtable::proto::bigtable::v2::bigtable_client::BigtableClient as BigtableInternalClient;
use crate::bigtable::proto::bigtable::v2::mutate_rows_request::Entry;
use crate::bigtable::proto::bigtable::v2::mutation;
use crate::bigtable::proto::bigtable::v2::mutation::SetCell;
use crate::bigtable::proto::bigtable::v2::read_rows_response::cell_chunk::RowStatus;
use crate::bigtable::proto::bigtable::v2::row_filter::Chain;
use crate::bigtable::proto::bigtable::v2::row_filter::Condition;
use crate::bigtable::proto::bigtable::v2::row_filter::Filter;
use crate::bigtable::proto::bigtable::v2::row_filter::Interleave;
use crate::bigtable::proto::bigtable::v2::row_range::EndKey;
use crate::bigtable::proto::bigtable::v2::row_range::StartKey;
use crate::bigtable::proto::bigtable::v2::value_range;
use crate::object_status::ObjectStatus;
use crate::tables;
use crate::tables::objects::ObjectRow;
use crate::tables::objects::ObjectVersionRow;
use crate::tables::objects_v2::ObjectsV2Row;
use crate::tables::tx_seq_digest;

const DEFAULT_MAX_DECODING_MESSAGE_SIZE: usize = 32 * 1024 * 1024;
// TODO: Add per-method timeouts (e.g. separate write vs read) via tonic::Request::set_timeout().
const DEFAULT_CHANNEL_TIMEOUT: Duration = Duration::from_secs(60);

/// Max transaction digest row keys to send in a single `ReadRowsRequest`
/// (see [`BigTableClient::get_transactions_stream`]).
///
/// BigTable rejects a serialized `ReadRowsRequest` above 512 KiB
/// (524_288 bytes). Transaction-table row keys are 32-byte digests that encode
/// to ~34 bytes each inside `RowSet.row_keys`; reserving ~1 KiB for the table
/// name and filter leaves `(524_288 - 1_024) / 34 ≈ 15_390` keys, so 10_000
/// keeps comfortable headroom. This is a backend-owned invariant, not a
/// user-tunable knob.
pub(crate) const MAX_TX_DIGESTS_PER_REQUEST: usize = 10_000;

/// A row read with the timestamp, in microseconds, of its newest cell.
type TimestampedRow = (Bytes, Vec<(Bytes, Bytes)>, i64);

/// A body ends at EOF, a terminal error, or a handoff back to the header driver.
/// Only the transport decides whether an attempt can be retried and from which key.
type ReadRowsAttempt = BoxStream<'static, Result<ReadRowsItem, tonic::Status>>;

enum ReadRowsItem {
    Row(TimestampedRow),
    Reopen(futures::future::BoxFuture<'static, Result<ReadRowsAttempt, tonic::Status>>),
}

/// Inclusive checkpoints that produced the records in an emitted batch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CheckpointSpan {
    checkpoint_lo_inclusive: u64,
    checkpoint_hi_inclusive: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BatchWriteFlowControl {
    Disabled,
    BackfillThrough(u64),
}

impl CheckpointSpan {
    pub fn single(checkpoint: u64) -> Self {
        Self {
            checkpoint_lo_inclusive: checkpoint,
            checkpoint_hi_inclusive: checkpoint,
        }
    }

    pub fn include(&mut self, checkpoint: u64) {
        self.checkpoint_lo_inclusive = self.checkpoint_lo_inclusive.min(checkpoint);
        self.checkpoint_hi_inclusive = self.checkpoint_hi_inclusive.max(checkpoint);
    }

    pub(crate) fn include_span(&mut self, other: Self) {
        self.include(other.checkpoint_lo_inclusive);
        self.include(other.checkpoint_hi_inclusive);
    }

    pub(crate) fn lower_bound(self) -> u64 {
        self.checkpoint_lo_inclusive
    }
}

/// Error returned when a batch write has per-entry failures.
/// Contains the keys and error details for each failed mutation.
#[derive(Debug)]
pub struct PartialWriteError {
    pub failed_keys: Vec<MutationError>,
}

#[derive(Debug)]
pub struct MutationError {
    pub key: Bytes,
    pub code: i32,
    pub message: String,
}

struct BigtablePrimer {
    instance_name: String,
    policy: String,
    token_provider: Option<Arc<dyn TokenProvider>>,
}

impl ChannelPrimer for BigtablePrimer {
    fn prime<'a>(
        &'a self,
        channel: &'a Channel,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let auth_channel = AuthChannel::new(
                channel.clone(),
                self.policy.clone(),
                self.token_provider.clone(),
                bigtable_features_header(false),
            );
            let mut client = BigtableInternalClient::new(auth_channel);
            client
                .ping_and_warm(PingAndWarmRequest {
                    name: self.instance_name.clone(),
                    app_profile_id: String::new(),
                })
                .await?;
            Ok(())
        })
    }

    fn fetch_credentials<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(token_provider) = &self.token_provider {
                token_provider.token(&[self.policy.as_str()]).await?;
            }
            Ok(())
        })
    }
}

#[cfg(feature = "testing")]
type BitmapBucketGate =
    Arc<dyn Fn(&[u8], u64) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

#[derive(Clone)]
pub struct BigTableClient {
    table_prefix: String,
    client: BigtableInternalClient<AuthChannel<ChannelPool>>,
    batch_write_flow_control: Arc<Mutex<BatchWriteFlowControl>>,
    client_name: String,
    metrics: Option<Arc<KvMetrics>>,
    flow_controller: Option<Arc<BatchWriteFlowController>>,
    app_profile_id: Option<String>,
    read_rows_retry: ReadRowsRetryConfig,
    cache: Option<Arc<cache::Cache>>,
    progress: Option<policy::Progress>,
    point_read_bound: Option<u64>,
    /// Controls leaf completion order before the evaluator charges its shared budget.
    #[cfg(feature = "testing")]
    pub before_bitmap_bucket: Option<BitmapBucketGate>,
}

impl BigTableClient {
    pub async fn new_local(host: String, instance_id: String) -> Result<Self> {
        Self::new_for_host(host, instance_id, "local", false).await
    }

    /// Create a client connected to a specific host.
    /// Used internally and for testing with mock servers.
    pub(crate) async fn new_for_host(
        host: String,
        instance_id: String,
        client_name: &str,
        batch_write_flow_control: bool,
    ) -> Result<Self> {
        let endpoint = Channel::from_shared(format!("http://{host}"))?;
        let pool =
            ChannelPool::new_connected(endpoint, PoolConfig::singleton(), None, None).await?;
        Ok(Self::for_local_pool(
            pool,
            &instance_id,
            client_name,
            batch_write_flow_control,
        ))
    }

    /// Client over a connected pool, addressing tables of an emulator-style instance.
    fn for_local_pool(
        pool: ChannelPool,
        instance_id: &str,
        client_name: &str,
        batch_write_flow_control: bool,
    ) -> Self {
        let auth_channel = AuthChannel::new(
            pool,
            "https://www.googleapis.com/auth/bigtable.data".to_string(),
            None,
            bigtable_features_header(batch_write_flow_control),
        );
        let client_name = client_name.to_string();
        let flow_controller = batch_write_flow_control
            .then(|| BatchWriteFlowController::new(client_name.clone(), None));
        Self {
            table_prefix: format!("projects/emulator/instances/{}/tables/", instance_id),
            client: BigtableInternalClient::new(auth_channel),
            batch_write_flow_control: Arc::new(Mutex::new(BatchWriteFlowControl::Disabled)),
            client_name,
            metrics: None,
            flow_controller,
            app_profile_id: None,
            read_rows_retry: ReadRowsRetryConfig::default(),
            cache: None,
            progress: None,
            point_read_bound: None,
            #[cfg(feature = "testing")]
            before_bitmap_bucket: None,
        }
    }

    pub async fn new_remote(
        instance_id: String,
        project_id: Option<String>,
        is_read_only: bool,
        timeout: Option<Duration>,
        max_decoding_message_size: Option<usize>,
        client_name: String,
        registry: Option<&Registry>,
        app_profile_id: Option<String>,
        pool_config: PoolConfig,
        batch_write_flow_control: bool,
    ) -> Result<Self> {
        Self::new_remote_with_credentials(
            instance_id,
            project_id,
            is_read_only,
            timeout,
            max_decoding_message_size,
            client_name,
            registry,
            app_profile_id,
            pool_config,
            None,
            batch_write_flow_control,
        )
        .await
    }

    pub async fn new_remote_with_credentials(
        instance_id: String,
        project_id: Option<String>,
        is_read_only: bool,
        timeout: Option<Duration>,
        max_decoding_message_size: Option<usize>,
        client_name: String,
        registry: Option<&Registry>,
        app_profile_id: Option<String>,
        pool_config: PoolConfig,
        credentials_path: Option<String>,
        batch_write_flow_control: bool,
    ) -> Result<Self> {
        let config = pool_config;
        let policy = if is_read_only {
            "https://www.googleapis.com/auth/bigtable.data.readonly"
        } else {
            "https://www.googleapis.com/auth/bigtable.data"
        };
        let token_provider: Arc<dyn TokenProvider> = match credentials_path {
            Some(path) => Arc::new(gcp_auth::CustomServiceAccount::from_file(&path)?),
            None => gcp_auth::provider().await?,
        };
        let tls_config = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(include_bytes!("../proto/google.pem")))
            .domain_name("bigtable.googleapis.com");
        let mut endpoint = Channel::from_static("https://bigtable.googleapis.com")
            .http2_keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10))
            .keep_alive_while_idle(true)
            .tls_config(tls_config)?;
        endpoint = endpoint.timeout(timeout.unwrap_or(DEFAULT_CHANNEL_TIMEOUT));
        let project_id = match project_id {
            Some(p) => p,
            None => token_provider.project_id().await?.to_string(),
        };
        let instance_name = format!("projects/{}/instances/{}", project_id, instance_id);
        let table_prefix = format!("{}/tables/", instance_name);
        let primer = BigtablePrimer {
            instance_name,
            policy: policy.to_string(),
            token_provider: Some(token_provider.clone()),
        };
        let pool =
            ChannelPool::new_connected(endpoint, config, Some(Box::new(primer)), registry).await?;
        let metrics = registry.map(|registry| KvMetrics::for_client(registry, &client_name));
        let auth_channel = AuthChannel::new(
            pool,
            policy.to_string(),
            Some(token_provider),
            bigtable_features_header(batch_write_flow_control),
        );
        let max_decoding_message_size =
            max_decoding_message_size.unwrap_or(DEFAULT_MAX_DECODING_MESSAGE_SIZE);
        let client = BigtableInternalClient::new(auth_channel)
            .max_decoding_message_size(max_decoding_message_size);
        let flow_controller = batch_write_flow_control
            .then(|| BatchWriteFlowController::new(client_name.clone(), metrics.clone()));
        Ok(Self {
            table_prefix,
            client,
            batch_write_flow_control: Arc::new(Mutex::new(BatchWriteFlowControl::Disabled)),
            client_name,
            metrics,
            flow_controller,
            app_profile_id,
            read_rows_retry: ReadRowsRetryConfig::default(),
            cache: None,
            progress: None,
            point_read_bound: None,
            #[cfg(feature = "testing")]
            before_bitmap_bucket: None,
        })
    }

    /// Override the gap timeout and attempt budget of ReadRows calls.
    pub fn with_read_rows_retry(mut self, config: ReadRowsRetryConfig) -> Self {
        self.read_rows_retry = config;
        self
    }

    pub(crate) fn with_backfill_through(mut self, checkpoint: u64) -> Self {
        if self.flow_controller.is_some() {
            self.batch_write_flow_control = Arc::new(Mutex::new(
                BatchWriteFlowControl::BackfillThrough(checkpoint),
            ));
        }
        self
    }

    /// Update the backfill checkpoint cutoff across this client and all clones sharing its
    /// flow-control policy. Passing `None` disables flow control for all checkpoints.
    pub(crate) fn set_backfill_through(&self, checkpoint: Option<u64>) {
        if self.flow_controller.is_none() {
            return;
        }
        *self
            .batch_write_flow_control
            .lock()
            .expect("batch write flow-control policy mutex poisoned") = match checkpoint {
            Some(boundary) => BatchWriteFlowControl::BackfillThrough(boundary),
            None => BatchWriteFlowControl::Disabled,
        };
    }

    /// Fetch transactions with an optional column filter for partial reads.
    /// When `columns` is None, all columns are fetched. When Some, only the
    /// specified column qualifiers are fetched (e.g. `&["td", "ef", "ts", "cn"]`).
    pub async fn get_transactions_filtered(
        &mut self,
        transactions: &[TransactionDigest],
        columns: Option<&[&str]>,
    ) -> Result<Vec<TransactionData>> {
        let keys = transactions
            .iter()
            .map(tables::transactions::encode_key)
            .collect();
        let filter = columns.map(Self::column_filter);
        let mut result = vec![];
        for (key, row) in self
            .multi_get(tables::transactions::NAME, keys, filter)
            .await?
        {
            result.push(decode_transaction(&key, &row)?);
        }
        Ok(result)
    }

    /// Fetch epochs with an optional column filter for partial reads.
    /// When `columns` is None, all columns are fetched. When Some, only the
    /// specified column qualifiers are fetched (e.g. `&["ep", "sc", "pv"]`).
    pub async fn get_epochs_filtered(
        &mut self,
        epoch_ids: &[EpochId],
        columns: Option<&[&str]>,
    ) -> Result<Vec<EpochData>> {
        let keys = epoch_ids
            .iter()
            .map(|id| tables::epochs::encode_key(*id))
            .collect();
        let filter = columns.map(Self::column_filter);
        let mut result = vec![];
        for (_, row) in self.multi_get(tables::epochs::NAME, keys, filter).await? {
            result.push(tables::epochs::decode(&row)?);
        }
        Ok(result)
    }

    /// Fetch the latest epoch with an optional column filter for partial reads.
    pub async fn get_latest_epoch_filtered(
        &mut self,
        columns: Option<&[&str]>,
    ) -> Result<Option<EpochData>> {
        let upper_limit = tables::epochs::encode_key_upper_bound();
        let filter = columns.map(Self::column_filter);
        match self
            .range_scan(
                tables::epochs::NAME,
                Bound::Unbounded,
                Bound::Included(upper_limit),
                1,
                true,
                filter,
                None,
            )
            .await?
            .pop()
        {
            Some((_, row)) => Ok(Some(tables::epochs::decode(&row)?)),
            None => Ok(None),
        }
    }

    /// Fetch checkpoints with an optional column filter for partial reads.
    /// When `columns` is None, all columns are fetched. When Some, only the
    /// specified column qualifiers are fetched (e.g. `&["s", "sg"]`).
    pub async fn get_checkpoints_filtered(
        &mut self,
        sequence_numbers: &[CheckpointSequenceNumber],
        columns: Option<&[&str]>,
    ) -> Result<Vec<CheckpointData>> {
        let keys = sequence_numbers
            .iter()
            .copied()
            .map(tables::checkpoints::encode_key)
            .collect();
        let filter = columns.map(Self::column_filter);
        let mut checkpoints = vec![];
        for (_, row) in self
            .multi_get(tables::checkpoints::NAME, keys, filter)
            .await?
        {
            checkpoints.push(tables::checkpoints::decode(&row)?);
        }
        Ok(checkpoints)
    }

    /// Stream checkpoints over a dense sequence-number range in scan order.
    pub async fn scan_checkpoints_stream(
        &mut self,
        checkpoint_range: Range<CheckpointSequenceNumber>,
        direction: ScanDirection,
        rows_limit: usize,
        filter: Option<RowFilter>,
    ) -> Result<
        futures::stream::BoxStream<'static, Result<(CheckpointSequenceNumber, CheckpointData)>>,
    > {
        if checkpoint_range.is_empty() || rows_limit == 0 {
            return Ok(futures::stream::empty().boxed());
        }

        let rows_limit = i64::try_from(rows_limit).context("checkpoint scan limit exceeds i64")?;
        let start_key = tables::checkpoints::encode_key(checkpoint_range.start);
        let end_key = tables::checkpoints::encode_key(checkpoint_range.end - 1);
        let rows = self
            .range_scan_stream(
                tables::checkpoints::NAME,
                Bound::Included(Bytes::from(start_key)),
                Bound::Included(Bytes::from(end_key)),
                rows_limit,
                !direction.is_ascending(),
                filter,
                Some(checkpoint_range.end - 1),
            )
            .await?;

        Ok(validate_dense_scan(
            rows,
            checkpoint_range,
            direction,
            rows_limit,
            decode_checkpoint_scan_row,
            "checkpoint",
        )
        .boxed())
    }

    /// Fetch a checkpoint by digest with an optional column filter.
    pub async fn get_checkpoint_by_digest_filtered(
        &mut self,
        digest: CheckpointDigest,
        columns: Option<&[&str]>,
    ) -> Result<Option<CheckpointData>> {
        let key = tables::checkpoints_by_digest::encode_key(&digest);
        let mut response = self
            .multi_get(tables::checkpoints_by_digest::NAME, vec![key], None)
            .await?;
        if let Some((_, row)) = response.pop() {
            let sequence_number = tables::checkpoints_by_digest::decode(&row)?;
            if let Some(chk) = self
                .get_checkpoints_filtered(&[sequence_number], columns)
                .await?
                .pop()
            {
                return Ok(Some(chk));
            }
        }
        Ok(None)
    }

    /// Set the `contents` of each of `checkpoints`, read with every column, to the contents
    /// rebuilt from its contents column and the user signatures in its transactions' rows, and
    /// check them against the summary's `content_digest`.
    async fn rebuild_checkpoint_contents(
        &mut self,
        checkpoints: &mut [CheckpointData],
    ) -> Result<()> {
        let mut contents_without_signatures = Vec::with_capacity(checkpoints.len());
        let mut digests = vec![];
        for checkpoint in checkpoints.iter_mut() {
            let sequence_number = checkpoint
                .summary
                .as_ref()
                .context("checkpoint summary column missing")?
                .sequence_number;
            let contents = checkpoint
                .take_contents_without_signatures()
                .with_context(|| {
                    format!("checkpoint {sequence_number} contents columns missing")
                })?;
            digests.extend(contents.iter().map(|digests| digests.transaction));
            contents_without_signatures.push(contents);
        }

        // The stream splits the digests into requests small enough for BigTable's request size
        // limit, which a batch of checkpoints can exceed.
        let mut signatures_by_digest = HashMap::with_capacity(digests.len());
        let transactions = self
            .get_transactions_stream(
                digests,
                Some(Self::column_filter(&[
                    tables::transactions::col::SIGNATURES,
                ])),
            )
            .await?;
        futures::pin_mut!(transactions);
        while let Some((digest, transaction)) = transactions.try_next().await? {
            if let Some(signatures) = transaction.signatures {
                signatures_by_digest.insert(digest, signatures);
            }
        }

        for (checkpoint, contents) in checkpoints
            .iter_mut()
            .zip_debug_eq(contents_without_signatures)
        {
            let summary = checkpoint
                .summary
                .as_ref()
                .context("checkpoint summary column missing")?;
            let user_signatures = contents
                .iter()
                .map(|digests| {
                    signatures_by_digest
                        .remove(&digests.transaction)
                        .with_context(|| {
                            format!(
                                "transaction {} has no `sg` cell in the transactions table",
                                digests.transaction
                            )
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            let rebuilt = contents
                .with_signatures(user_signatures, &summary.content_digest)
                .with_context(|| {
                    format!(
                        "checkpoint {}: rebuilding contents",
                        summary.sequence_number
                    )
                })?;
            checkpoint.contents = Some(rebuilt);
        }
        Ok(())
    }

    /// Read the raw cells of a pipeline's watermark row. Returns an empty vec when the row
    /// does not exist. Callers decode whichever schema variant they need (e.g.
    /// [`tables::watermarks::decode_v1`] / [`tables::watermarks::decode_v0`]).
    pub async fn get_pipeline_watermark_rows(
        &mut self,
        pipeline: &str,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        let pipeline_key = tables::watermarks::encode_key(pipeline);
        let rows = self
            .multi_get(tables::watermarks::NAME, vec![pipeline_key.clone()], None)
            .await?;
        for (key, row) in rows {
            if key.as_ref() == pipeline_key.as_slice() {
                return Ok(row);
            }
        }
        Ok(Vec::new())
    }

    /// CAS write to a watermarks row: write `cells` only when the existing `column` cell is
    /// absent or has a u64 BE value strictly less than `new_value`. Returns `true` iff the
    /// write happened (i.e. the new value strictly increased the guarded column). Cells not
    /// included here retain their existing values in BigTable.
    pub async fn cas_write_pipeline_watermark_cells(
        &mut self,
        pipeline: &str,
        column: &'static str,
        new_value: u64,
        cells: Vec<(&'static str, Bytes)>,
    ) -> Result<bool> {
        let mutations = build_set_cell_mutations(cells);
        let predicate = column_value_at_least_filter(column, u64_be(new_value));
        // Predicate is "guarded column has a value >= new" → predicate_matched = true means
        // the existing value blocks the write, so false_mutations are what we want to run.
        let predicate_matched = self
            .check_and_mutate_row(
                tables::watermarks::NAME,
                tables::watermarks::encode_key(pipeline),
                Some(predicate),
                Vec::new(),
                mutations,
            )
            .await?;
        Ok(!predicate_matched)
    }

    /// Convenience wrapper over [`Self::cas_write_pipeline_watermark_cells`] for the
    /// committer-watermark cell bundle. Writes the v1 committer fields + BCS v0 + optional
    /// bitmap `b` cell atomically, guarded by CAS on `chi`. Returns `true` iff the
    /// checkpoint strictly advanced.
    pub async fn set_committer_watermark_cells(
        &mut self,
        pipeline: &str,
        watermark: &sui_indexer_alt_framework_store_traits::CommitterWatermark,
        bucket_start_cp: Option<u64>,
    ) -> Result<bool> {
        let cells = tables::watermarks::encode_committer_cells(watermark, bucket_start_cp)?;
        self.cas_write_pipeline_watermark_cells(
            pipeline,
            tables::watermarks::col::CHECKPOINT_HI,
            watermark.checkpoint_hi_inclusive,
            cells,
        )
        .await
    }

    /// Returns `true` iff the supplied `chain_id` matches the chain_id stored for `pipeline`.
    /// On the first call (no chain_id cell yet) writes `chain_id` and returns `true`. The
    /// chain_id cell is independent of the v1 watermark cells, so this can be invoked before
    /// `init_watermark`.
    pub async fn accepts_chain_id(&mut self, pipeline: &str, chain_id: [u8; 32]) -> Result<bool> {
        use tables::watermarks::col;
        let mutations =
            build_set_cell_mutations([(col::CHAIN_ID, Bytes::copy_from_slice(&chain_id))]);
        let predicate = column_exists_filter(col::CHAIN_ID);
        // Predicate is "row already has a chain_id" → false_mutations write the new chain_id
        // when nothing is stored yet.
        let predicate_matched = self
            .check_and_mutate_row(
                tables::watermarks::NAME,
                tables::watermarks::encode_key(pipeline),
                Some(predicate),
                Vec::new(),
                mutations,
            )
            .await?;
        if !predicate_matched {
            return Ok(true);
        }
        Ok(self.pipeline_chain_id(pipeline).await? == chain_id)
    }

    /// Read the identity verified by the processor before it writes any rows.
    pub(crate) async fn pipeline_chain_id(&mut self, pipeline: &str) -> Result<[u8; 32]> {
        use tables::watermarks::col;
        let row = self.get_pipeline_watermark_rows(pipeline).await?;
        let cell = row
            .iter()
            .find_map(|(c, v)| (c.as_ref() == col::CHAIN_ID.as_bytes()).then_some(v))
            .context("no stored pipeline chain_id")?;
        cell.as_ref().try_into().map_err(|_| {
            anyhow::anyhow!(
                "`{}` column has unexpected length {} (expected 32)",
                col::CHAIN_ID,
                cell.len()
            )
        })
    }

    /// Create the row for a pipeline iff no schema-version cell exists yet. Used by
    /// `init_watermark` for fresh rows and the v0 → v1 bootstrap. Returns `true` iff the
    /// write happened.
    pub async fn create_pipeline_watermark_if_absent(
        &mut self,
        pipeline: &str,
        new: &WatermarkV1,
    ) -> Result<bool> {
        use tables::watermarks::col;
        let mut cells = vec![
            (col::SCHEMA_VERSION, u64_be(tables::watermarks::SCHEMA_V1)),
            (col::EPOCH_HI, u64_be(new.epoch_hi_inclusive)),
            (col::TX_HI, u64_be(new.tx_hi)),
            (col::TIMESTAMP_MS_HI, u64_be(new.timestamp_ms_hi_inclusive)),
            (col::READER_LO, u64_be(new.reader_lo)),
            (col::PRUNER_HI, u64_be(new.pruner_hi)),
            (col::PRUNER_TIMESTAMP_MS, u64_be(new.pruner_timestamp_ms)),
        ];
        if let Some(checkpoint) = new.checkpoint_hi_inclusive {
            cells.push((col::CHECKPOINT_HI, u64_be(checkpoint)));
            let v0 = WatermarkV0 {
                epoch_hi_inclusive: new.epoch_hi_inclusive,
                checkpoint_hi_inclusive: checkpoint,
                tx_hi: new.tx_hi,
                timestamp_ms_hi_inclusive: new.timestamp_ms_hi_inclusive,
            };
            cells.push((col::WATERMARK_V0, Bytes::from(bcs::to_bytes(&v0)?)));
        }
        if let Some(bucket_start_cp) = new.bucket_start_cp {
            cells.push((col::BUCKET_START_CP, u64_be(bucket_start_cp)));
        }
        let mutations = build_set_cell_mutations(cells);
        let predicate = column_exists_filter(tables::watermarks::col::SCHEMA_VERSION);
        // Predicate is "row has any schema-version cell" → false_mutations write the new row.
        let predicate_matched = self
            .check_and_mutate_row(
                tables::watermarks::NAME,
                tables::watermarks::encode_key(pipeline),
                Some(predicate),
                Vec::new(),
                mutations,
            )
            .await?;
        Ok(!predicate_matched)
    }

    /// Issue a `CheckAndMutateRow` request and return whether the predicate matched.
    async fn check_and_mutate_row(
        &mut self,
        table: &str,
        row_key: Vec<u8>,
        predicate_filter: Option<RowFilter>,
        true_mutations: Vec<Mutation>,
        false_mutations: Vec<Mutation>,
    ) -> Result<bool> {
        let mut request = CheckAndMutateRowRequest {
            table_name: format!("{}{}", self.table_prefix, table),
            row_key: row_key.into(),
            predicate_filter,
            true_mutations,
            false_mutations,
            ..CheckAndMutateRowRequest::default()
        };
        if let Some(ref app_profile_id) = self.app_profile_id {
            request.app_profile_id = app_profile_id.clone();
        }
        let response = self
            .client
            .clone()
            .check_and_mutate_row(request)
            .await?
            .into_inner();
        Ok(response.predicate_matched)
    }

    /// Read the `bucket_start_cp` column for a bitmap-index pipeline, if
    /// present. Returns `None` for non-bitmap pipelines and for bitmap
    /// pipelines that haven't yet written the column.
    pub async fn get_bitmap_bucket_start_cp(&mut self, pipeline: &str) -> Result<Option<u64>> {
        let pipeline_key = tables::watermarks::encode_key(pipeline);

        let rows = self
            .multi_get(tables::watermarks::NAME, vec![pipeline_key.clone()], None)
            .await?;

        for (key, row) in rows {
            if key.as_ref() == pipeline_key.as_slice() {
                return Ok(tables::watermarks::decode_v1(&row)?.and_then(|wm| wm.bucket_start_cp));
            }
        }

        Ok(None)
    }

    /// Read the v1 watermark row of every pipeline in `pipelines` with one batched read,
    /// keyed by pipeline name. Pipelines whose row is missing or lacks the v1 schema are
    /// absent from the map. Hidden rows (`checkpoint_hi_inclusive == None` or below
    /// `reader_lo`) are returned as-is so callers decide how to treat them.
    pub async fn get_pipeline_watermarks(
        &mut self,
        pipelines: &[&str],
    ) -> Result<HashMap<String, WatermarkV1>> {
        if pipelines.is_empty() {
            return Ok(HashMap::new());
        }

        let pipeline_by_key: HashMap<Vec<u8>, &str> = pipelines
            .iter()
            .map(|name| (tables::watermarks::encode_key(name), *name))
            .collect();
        let keys: Vec<Vec<u8>> = pipeline_by_key.keys().cloned().collect();

        let rows = self.multi_get(tables::watermarks::NAME, keys, None).await?;

        let mut watermarks = HashMap::with_capacity(rows.len());
        for (key, row) in rows {
            let Some(pipeline) = pipeline_by_key.get(&key[..]) else {
                continue;
            };
            if let Some(watermark) = tables::watermarks::decode_v1(&row)? {
                watermarks.insert(pipeline.to_string(), watermark);
            }
        }

        Ok(watermarks)
    }

    /// Write pre-built entries to BigTable.
    ///
    /// On partial failure (some entries succeed, some fail), returns a `PartialWriteError`
    /// containing the keys that failed. Callers can retain only the failed keys in their
    /// batch before retrying.
    pub async fn write_entries(
        &mut self,
        table: &str,
        entries: impl IntoIterator<Item = Entry>,
        checkpoints: CheckpointSpan,
    ) -> Result<()> {
        let entries: Vec<Entry> = entries.into_iter().collect();
        if entries.is_empty() {
            return Ok(());
        }
        let policy = *self
            .batch_write_flow_control
            .lock()
            .expect("batch write flow-control policy mutex poisoned");
        let flow_controller = match policy {
            BatchWriteFlowControl::BackfillThrough(boundary)
                if checkpoints.lower_bound() <= boundary =>
            {
                self.flow_controller.clone()
            }
            BatchWriteFlowControl::Disabled | BatchWriteFlowControl::BackfillThrough(_) => None,
        };

        let row_keys: Vec<Bytes> = entries.iter().map(|e| e.row_key.clone()).collect();

        let mut request = MutateRowsRequest {
            table_name: format!("{}{}", self.table_prefix, table),
            entries,
            ..MutateRowsRequest::default()
        };
        if let Some(ref app_profile_id) = self.app_profile_id {
            request.app_profile_id = app_profile_id.clone();
        }
        let write_admission = match &flow_controller {
            Some(flow_controller) => Some(flow_controller.admit_rpc().await),
            None => None,
        };
        let mut response = match self.client.clone().mutate_rows(request).await {
            Ok(response) => response.into_inner(),
            Err(status) => {
                report_write_failure(write_admission, &status);
                return Err(status.into());
            }
        };
        let mut failed_keys: Vec<MutationError> = Vec::new();
        let mut overload_error = None;

        loop {
            match response.message().await {
                Ok(Some(part)) => {
                    if let Some(write_admission) = write_admission.as_ref() {
                        write_admission.on_server_feedback(part.rate_limit_info.as_ref());
                    }
                    for entry in part.entries {
                        let Some(status) = entry.status else {
                            continue;
                        };
                        if status.code == 0 {
                            continue;
                        }

                        let code = Code::from_i32(status.code);
                        if overload_error.is_none() && is_overload_error(code) {
                            overload_error = Some(code);
                        }
                        if let Some(key) = row_keys.get(entry.index as usize) {
                            failed_keys.push(MutationError {
                                key: key.clone(),
                                code: status.code,
                                message: status.message,
                            });
                        }
                    }
                }
                Ok(None) => break,
                Err(status) => {
                    report_write_failure(write_admission, &status);
                    return Err(status.into());
                }
            }
        }
        if let Some(write_admission) = write_admission {
            if let Some(code) = overload_error {
                write_admission.fail(code);
            } else {
                write_admission.complete();
            }
        }

        if !failed_keys.is_empty() {
            return Err(PartialWriteError { failed_keys }.into());
        }

        Ok(())
    }

    /// Generate a raw object key from ObjectKey.
    pub fn raw_object_key(object_key: &ObjectKey) -> Vec<u8> {
        tables::objects::encode_key(object_key)
    }

    pub async fn read_rows(
        &mut self,
        request: ReadRowsRequest,
        table_name: &str,
    ) -> Result<Vec<(Bytes, Vec<(Bytes, Bytes)>)>> {
        let stream = self.read_rows_stream(request, table_name).await?;
        futures::pin_mut!(stream);
        let mut result = vec![];
        while let Some(row) = stream.next().await {
            result.push(row?);
        }
        Ok(result)
    }

    /// Streaming variant of `read_rows`. Returns rows as they arrive from the
    /// underlying gRPC stream rather than collecting into a Vec.
    ///
    /// Each attempt, the final one included, is bounded by the client's
    /// [`ReadRowsRetryConfig`] gap timeout. An attempt that times out, is cancelled by a channel
    /// quarantine, fails with `Unavailable`, is refused by a GOAWAY from BigTable, is cut off by
    /// its connection failing, or is never sent because its connection closed is retried on
    /// another channel, resuming after the last row this stream yielded.
    pub async fn read_rows_stream(
        &mut self,
        request: ReadRowsRequest,
        table_name: &str,
    ) -> Result<impl futures::Stream<Item = Result<(Bytes, Vec<(Bytes, Bytes)>)>> + use<>> {
        Ok(self
            .timestamped_read_rows_stream(request, table_name)
            .await?
            .map_ok(|(key, cells, _)| (key, cells)))
    }

    /// [`Self::read_rows_stream`], with each row's newest cell timestamp.
    async fn timestamped_read_rows_stream(
        &mut self,
        request: ReadRowsRequest,
        table_name: &str,
    ) -> Result<impl futures::Stream<Item = Result<TimestampedRow>> + use<>> {
        self.timestamped_read_rows_stream_with_stats(
            request,
            table_name,
            cache::WireStats::default(),
        )
        .await
    }

    async fn timestamped_read_rows_stream_with_stats(
        &mut self,
        request: ReadRowsRequest,
        table_name: &str,
        stats: cache::WireStats,
    ) -> Result<impl futures::Stream<Item = Result<TimestampedRow>> + use<>> {
        let timer = stats.current.timer();
        let mut attempt = self.open_read_rows(request, table_name, stats).await?;
        Ok(async_stream::try_stream! {
            let _timer = timer;
            while let Some(item) = attempt.try_next().await? {
                match item {
                    ReadRowsItem::Row(row) => yield row,
                    ReadRowsItem::Reopen(open) => attempt = open.await?,
                }
            }
        })
    }

    async fn open_read_rows(
        &self,
        mut request: ReadRowsRequest,
        table_name: &str,
        stats: cache::WireStats,
    ) -> Result<ReadRowsAttempt, tonic::Status> {
        if let Some(app_profile_id) = &self.app_profile_id {
            request.app_profile_id = app_profile_id.clone();
        }
        let mut read = ResumableReadRows::new(
            self.client.clone(),
            request,
            self.read_rows_retry,
            stats,
            self.metrics.clone(),
            self.client_name.clone(),
            table_name.to_owned(),
        );
        let response = read.open().await?;
        Ok(Self::decode_attempt(read, response))
    }

    fn decode_attempt(
        mut read: ResumableReadRows,
        mut response: tonic::Streaming<ReadRowsResponse>,
    ) -> ReadRowsAttempt {
        async_stream::try_stream! {
            // Zero-copy accumulator for cell values. BigTable streams cell data
            // in chunks, and prost deserializes each chunk.value as a Bytes view
            // into the gRPC buffer (no allocation).
            //
            // - Single chunk (common): stays as Bytes, no copies at all
            // - Multiple chunks (only for values >1MB): copies into Vec<u8>
            enum CellValue {
                Empty,
                Single(Bytes),
                Multi(Vec<u8>),
            }

            impl CellValue {
                fn extend(&mut self, data: Bytes) {
                    let prev = std::mem::replace(self, CellValue::Empty);
                    *self = match prev {
                        CellValue::Empty => CellValue::Single(data),
                        CellValue::Single(existing) => {
                            let mut vec = existing.to_vec();
                            vec.extend_from_slice(&data);
                            CellValue::Multi(vec)
                        }
                        CellValue::Multi(mut vec) => {
                            vec.extend_from_slice(&data);
                            CellValue::Multi(vec)
                        }
                    };
                }

                fn replace(&mut self, data: Bytes) {
                    *self = CellValue::Single(data);
                }

                fn into_bytes(self) -> Bytes {
                    match self {
                        CellValue::Empty => Bytes::new(),
                        CellValue::Single(b) => b,
                        CellValue::Multi(v) => Bytes::from(v),
                    }
                }
            }

            let mut row_key: Option<Bytes> = None;
            let mut row = vec![];
            let mut cell_value = CellValue::Empty;
            let mut cell_name: Option<Bytes> = None;
            let mut timestamp = 0i64;
            let mut row_timestamp = 0i64;

            let failure = loop {
                let message = match read.next_message(&mut response).await {
                    Ok(Some(message)) => message,
                    // A clean EOF certifies the remaining range as empty to the cache.
                    Ok(None) if row_key.is_some() => {
                        read.record_terminal_error();
                        Err(tonic::Status::data_loss(
                            "ReadRows ended with an uncommitted row",
                        ))?
                    }
                    Ok(None) => return,
                    Err(failure) => break failure,
                };
                for chunk in message.chunks.into_iter() {
                    if !chunk.row_key.is_empty() {
                        row_key = Some(chunk.row_key);
                    }
                    match chunk.qualifier {
                        Some(qualifier) => {
                            if let Some(name) = cell_name.take() {
                                row.push((name, cell_value.into_bytes()));
                                row_timestamp = row_timestamp.max(timestamp);
                                cell_value = CellValue::Empty;
                            }
                            cell_name = Some(Bytes::from(qualifier));
                            timestamp = chunk.timestamp_micros;
                            cell_value.extend(chunk.value);
                        }
                        None => {
                            if chunk.timestamp_micros == 0 {
                                cell_value.extend(chunk.value);
                            } else if chunk.timestamp_micros >= timestamp {
                                timestamp = chunk.timestamp_micros;
                                cell_value.replace(chunk.value);
                            }
                        }
                    }
                    if chunk.row_status.is_some() {
                        if let Some(RowStatus::CommitRow(_)) = chunk.row_status {
                            if let Some(name) = cell_name.take() {
                                row.push((name, cell_value.into_bytes()));
                                row_timestamp = row_timestamp.max(timestamp);
                            }
                            if let Some(key) = row_key.take() {
                                read.record_delivered(&key);
                                yield ReadRowsItem::Row((key, std::mem::take(&mut row), row_timestamp));
                            }
                        }
                        row_key = None;
                        row = vec![];
                        cell_value = CellValue::Empty;
                        cell_name = None;
                        row_timestamp = 0;
                    }
                }
            };
            // Drop the failed attempt's stream before handing off the retry.
            drop(response);
            if let Some(request) = read.prepare_resume(failure)? {
                yield ReadRowsItem::Reopen(Box::pin(async move {
                    let response = read.open_from(request).await?;
                    Ok(Self::decode_attempt(read, response))
                }));
            }
        }.boxed()
    }

    pub async fn multi_get(
        &mut self,
        table_name: &str,
        keys: Vec<Vec<u8>>,
        filter: Option<RowFilter>,
    ) -> Result<Vec<(Bytes, Vec<(Bytes, Bytes)>)>> {
        let start_time = Instant::now();
        let num_keys_requested = keys.len();
        let result = self.multi_get_internal(table_name, keys, filter).await;
        let elapsed_ms = start_time.elapsed().as_millis() as f64;

        let Some(metrics) = &self.metrics else {
            return result;
        };

        let labels = [&self.client_name, table_name];
        let Ok(rows) = &result else {
            metrics.kv_get_errors.with_label_values(&labels).inc();
            return result;
        };

        metrics
            .kv_get_batch_size
            .with_label_values(&labels)
            .observe(num_keys_requested as f64);

        if num_keys_requested > rows.len() {
            metrics
                .kv_get_not_found
                .with_label_values(&labels)
                .inc_by((num_keys_requested - rows.len()) as u64);
        }

        metrics
            .kv_get_success
            .with_label_values(&labels)
            .inc_by(rows.len() as u64);

        metrics
            .kv_get_latency_ms
            .with_label_values(&labels)
            .observe(elapsed_ms);

        if num_keys_requested > 0 {
            metrics
                .kv_get_latency_ms_per_key
                .with_label_values(&labels)
                .observe(elapsed_ms / num_keys_requested as f64);
        }

        result
    }

    fn build_multi_get_request(
        &self,
        table_name: &str,
        keys: Vec<Vec<u8>>,
        filter: Option<RowFilter>,
    ) -> ReadRowsRequest {
        ReadRowsRequest {
            table_name: format!("{}{}", self.table_prefix, table_name),
            rows_limit: keys.len() as i64,
            rows: Some(RowSet {
                row_keys: keys.into_iter().map(Bytes::from).collect(),
                row_ranges: vec![],
            }),
            filter: Some(latest_cell_filter(filter)),
            request_stats_view: 2,
            ..ReadRowsRequest::default()
        }
    }

    async fn multi_get_internal(
        &mut self,
        table_name: &str,
        keys: Vec<Vec<u8>>,
        filter: Option<RowFilter>,
    ) -> Result<Vec<(Bytes, Vec<(Bytes, Bytes)>)>> {
        // An empty key set must never reach `build_multi_get_request`: it would
        // produce a `RowSet` with no keys/ranges and `rows_limit = 0`, which
        // BigTable interprets as an unbounded full-table scan. Short-circuit.
        if keys.is_empty() {
            return Ok(vec![]);
        }
        let request = self.build_multi_get_request(table_name, keys, filter);
        self.typed_read(table_name, request, Read::Points)
            .await?
            .map_ok(|(key, cells, _)| (key, cells))
            .try_collect()
            .await
    }

    /// Build a `RowFilter` restricting the read to the given column qualifiers.
    /// Intended for callers of streaming APIs that need to construct the filter
    /// ahead of time (so the returned stream doesn't borrow caller scope).
    pub fn column_filter(columns: &[&str]) -> RowFilter {
        let pattern = format!("^({})$", columns.join("|"));
        RowFilter {
            filter: Some(Filter::ColumnQualifierRegexFilter(pattern.into())),
        }
    }

    /// A `RowFilter` that keeps every cell but empties its value, for reads that need only row
    /// keys. A filter that dropped the cells instead would drop the rows with them: Bigtable
    /// leaves a row with no cells out of the response.
    fn keys_only_filter() -> RowFilter {
        RowFilter {
            filter: Some(Filter::StripValueTransformer(true)),
        }
    }

    /// Keeps the `objects` columns, emptying the values of live-object cells only, so live rows
    /// come back as keys and tombstone rows whole.
    fn object_contents_stripped_filter() -> RowFilter {
        let live_keys = RowFilter {
            filter: Some(Filter::Chain(Chain {
                filters: vec![
                    Self::column_filter(&[tables::objects::col::OBJECT]),
                    Self::keys_only_filter(),
                ],
            })),
        };
        let tombstones = Self::column_filter(&[
            tables::objects::col::STATUS,
            tables::objects::col::TRANSACTION,
        ]);
        RowFilter {
            filter: Some(Filter::Interleave(Interleave {
                filters: vec![live_keys, tombstones],
            })),
        }
    }

    /// Stream up to `limit` versions of `object_id` whose version is in `versions`, live or
    /// removed, in ascending version order or descending if `descending`, each with its row: the
    /// object, or how it was removed. Without `with_contents`, live rows are read as keys alone
    /// and list no object. The `objects` table holds deletions and wraps only where the alpha
    /// [`crate::OBJECT_TOMBSTONES_PIPELINE`] has run; [`Self::object_versions_v2_stream`] reads
    /// the `objects_v2` table, which records every deletion and wrap.
    pub async fn object_versions_stream(
        &mut self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
        with_contents: bool,
    ) -> Result<BoxStream<'static, Result<(SequenceNumber, ObjectVersionRow)>>> {
        // A zero `rows_limit` means no limit to BigTable, so an empty scan is answered locally.
        if versions.is_empty() || limit == 0 {
            return Ok(futures::stream::empty().boxed());
        }
        let rows_limit = i64::try_from(limit).context("object versions limit exceeds i64")?;
        let start_key = Bytes::from(Self::raw_object_key(&ObjectKey(
            object_id,
            *versions.start(),
        )));
        let end_key = Bytes::from(Self::raw_object_key(&ObjectKey(object_id, *versions.end())));
        let filter = (!with_contents).then(Self::object_contents_stripped_filter);
        let rows = self
            .range_scan_stream(
                tables::objects::NAME,
                Bound::Included(start_key),
                Bound::Included(end_key),
                rows_limit,
                descending,
                filter,
                None,
            )
            .await?;
        Ok(rows
            .map(move |row| {
                let (row_key, row) = row?;
                let version = tables::objects::decode_key(&row_key)?.1;
                Ok((
                    version,
                    tables::objects::decode_version_row(&row, with_contents)?,
                ))
            })
            .boxed())
    }

    /// Stream up to `limit` versions of `object_id` from the `objects_v2` table whose version is
    /// in `versions`, live or removed, in ascending version order or descending if `descending`,
    /// each with its row: the object, or how it was removed. Without `with_contents`, live rows
    /// are read as keys alone and list no object.
    ///
    /// An object's rows sort newest version first, so a descending listing is one forward scan
    /// from `(object_id, versions.end())` to `(object_id, versions.start())`, and an ascending
    /// listing is one reversed scan over the same range.
    pub async fn object_versions_v2_stream(
        &mut self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
        with_contents: bool,
    ) -> Result<BoxStream<'static, Result<(SequenceNumber, ObjectVersionRow)>>> {
        self.object_versions_v2_stream_inner(
            object_id,
            versions,
            limit,
            descending,
            with_contents,
            None,
        )
        .await
    }

    /// List a version interval resolved against a committed checkpoint. The caller must bound
    /// `versions` by the object's newest version at `bounding_checkpoint` before calling this.
    pub async fn object_versions_v2_stream_at_checkpoint(
        &mut self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
        with_contents: bool,
        bounding_checkpoint: u64,
    ) -> Result<BoxStream<'static, Result<(SequenceNumber, ObjectVersionRow)>>> {
        self.object_versions_v2_stream_inner(
            object_id,
            versions,
            limit,
            descending,
            with_contents,
            Some(bounding_checkpoint),
        )
        .await
    }

    async fn object_versions_v2_stream_inner(
        &mut self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
        with_contents: bool,
        bounding_checkpoint: Option<u64>,
    ) -> Result<BoxStream<'static, Result<(SequenceNumber, ObjectVersionRow)>>> {
        // A zero `rows_limit` means no limit to BigTable, so an empty scan is answered locally.
        if versions.is_empty() || limit == 0 {
            return Ok(futures::stream::empty().boxed());
        }
        let rows_limit = i64::try_from(limit).context("object versions limit exceeds i64")?;
        let newest_key = Bytes::from(tables::objects_v2::encode_key(&ObjectKey(
            object_id,
            *versions.end(),
        )));
        let oldest_key = Bytes::from(tables::objects_v2::encode_key(&ObjectKey(
            object_id,
            *versions.start(),
        )));
        let rows = self
            .range_scan_stream(
                tables::objects_v2::NAME,
                Bound::Included(newest_key),
                Bound::Included(oldest_key),
                rows_limit,
                !descending,
                Self::objects_v2_filter(None, with_contents),
                bounding_checkpoint,
            )
            .await?;
        Ok(rows
            .map(move |row| {
                let (row_key, row) = row?;
                let version = tables::objects_v2::decode_key(&row_key)?.1;
                Ok((
                    version,
                    tables::objects::decode_version_row(&row, with_contents)?,
                ))
            })
            .boxed())
    }
}

struct ActivePollWait {
    accumulated_wait: Duration,
    demand_started_at: Option<Instant>,
}

impl ActivePollWait {
    fn new(open_wait: Duration) -> Self {
        Self {
            accumulated_wait: open_wait,
            demand_started_at: None,
        }
    }

    fn start(&mut self, now: Instant) {
        self.demand_started_at.get_or_insert(now);
    }

    fn finish(&mut self, now: Instant) {
        if let Some(started_at) = self.demand_started_at.take() {
            self.accumulated_wait += now.duration_since(started_at);
        }
    }
}

#[cfg(test)]
type MultiGetRowStream = futures::stream::BoxStream<'static, Result<(Bytes, Vec<(Bytes, Bytes)>)>>;

/// A multi-get's rows, each recording into `metrics` how long its consumer waited on the backend.
struct MultiGetStreamPollWait<Row = (Bytes, Vec<(Bytes, Bytes)>)> {
    inner: futures::stream::BoxStream<'static, Result<Row>>,
    active_poll_wait: ActivePollWait,
    metrics: Arc<KvMetrics>,
    client_name: String,
    table_name: String,
    requested_key_count: usize,
    failed: bool,
    finished: bool,
}

impl<Row> MultiGetStreamPollWait<Row> {
    fn new(
        inner: futures::stream::BoxStream<'static, Result<Row>>,
        open_wait: Duration,
        metrics: Arc<KvMetrics>,
        client_name: String,
        table_name: String,
        requested_key_count: usize,
    ) -> Self {
        Self {
            inner,
            active_poll_wait: ActivePollWait::new(open_wait),
            metrics,
            client_name,
            table_name,
            requested_key_count,
            failed: false,
            finished: false,
        }
    }
}

impl<Row> futures::Stream for MultiGetStreamPollWait<Row> {
    type Item = Result<Row>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return std::task::Poll::Ready(None);
        }

        this.active_poll_wait.start(Instant::now());
        match this.inner.as_mut().poll_next(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(item) => {
                this.active_poll_wait.finish(Instant::now());
                match item {
                    Some(Ok(row)) => std::task::Poll::Ready(Some(Ok(row))),
                    Some(Err(error)) => {
                        this.failed = true;
                        std::task::Poll::Ready(Some(Err(error)))
                    }
                    None => {
                        this.finished = true;
                        if !this.failed {
                            let elapsed_ms =
                                this.active_poll_wait.accumulated_wait.as_secs_f64() * 1000.0;
                            let labels = [this.client_name.as_str(), this.table_name.as_str()];
                            this.metrics
                                .kv_get_stream_poll_wait_ms
                                .with_label_values(&labels)
                                .observe(elapsed_ms);
                            this.metrics
                                .kv_get_stream_poll_wait_ms_per_key
                                .with_label_values(&labels)
                                .observe(elapsed_ms / this.requested_key_count as f64);
                        }
                        std::task::Poll::Ready(None)
                    }
                }
            }
        }
    }
}

impl BigTableClient {
    /// Streaming variant of `multi_get`. Rows arrive on the stream as soon as
    /// BigTable writes them on the wire, so downstream stages in a pipeline
    /// can start work before the full batch completes. Emits rows in the order
    /// BigTable returns them, which is row-key order rather than the order of
    /// `keys` — callers that need request order should reorder at the end.
    pub async fn multi_get_stream(
        &mut self,
        table_name: &str,
        keys: Vec<Vec<u8>>,
        filter: Option<RowFilter>,
    ) -> Result<futures::stream::BoxStream<'static, Result<(Bytes, Vec<(Bytes, Bytes)>)>>> {
        Ok(self
            .timestamped_multi_get_stream(table_name, keys, filter)
            .await?
            .map_ok(|(key, cells, _)| (key, cells))
            .boxed())
    }

    /// [`Self::multi_get_stream`], with each row's newest cell timestamp.
    async fn timestamped_multi_get_stream(
        &mut self,
        table_name: &str,
        keys: Vec<Vec<u8>>,
        filter: Option<RowFilter>,
    ) -> Result<futures::stream::BoxStream<'static, Result<TimestampedRow>>> {
        // See `multi_get_internal`: an empty key set would be read as a
        // full-table scan, so emit an empty stream instead of building a
        // request.
        if keys.is_empty() {
            return Ok(futures::stream::empty().boxed());
        }
        let requested_key_count = keys.len();
        let request = self.build_multi_get_request(table_name, keys, filter);
        let open_started_at = self.metrics.as_ref().map(|_| Instant::now());
        let stream = self.typed_read(table_name, request, Read::Points).await?;
        if let (Some(metrics), Some(started)) = (self.metrics.clone(), open_started_at) {
            let open_wait = started.elapsed();
            return Ok(MultiGetStreamPollWait::new(
                stream.boxed(),
                open_wait,
                metrics,
                self.client_name.clone(),
                table_name.to_owned(),
                requested_key_count,
            )
            .boxed());
        }

        Ok(stream.boxed())
    }

    /// Scan a range of rows between start/end keys, each included, excluded, or open, with a
    /// limit and direction. Applies `CellsPerColumnLimitFilter(1)` like `multi_get_internal`.
    /// An optional column filter can be provided to restrict which columns are fetched.
    pub(crate) async fn range_scan(
        &mut self,
        table_name: &str,
        start_key: Bound<Bytes>,
        end_key: Bound<Bytes>,
        limit: i64,
        reversed: bool,
        filter: Option<RowFilter>,
        through: Option<u64>,
    ) -> Result<Vec<(Bytes, Vec<(Bytes, Bytes)>)>> {
        let start_time = Instant::now();
        let result = async {
            self.range_scan_stream(
                table_name, start_key, end_key, limit, reversed, filter, through,
            )
            .await?
            .try_collect::<Vec<_>>()
            .await
        }
        .await;
        let elapsed_ms = start_time.elapsed().as_millis() as f64;
        let labels = [&self.client_name, table_name];
        match &self.metrics {
            Some(metrics) => match result {
                Ok(result) => {
                    metrics.kv_scan_success.with_label_values(&labels).inc();
                    if result.is_empty() {
                        metrics.kv_scan_not_found.with_label_values(&labels).inc();
                    }
                    metrics
                        .kv_scan_latency_ms
                        .with_label_values(&labels)
                        .observe(elapsed_ms);
                    Ok(result)
                }
                Err(e) => {
                    metrics.kv_scan_error.with_label_values(&labels).inc();
                    Err(e)
                }
            },
            None => result,
        }
    }

    /// Streaming variant of `range_scan`. Returns rows as they arrive from the
    /// underlying gRPC stream.
    async fn range_scan_stream(
        &mut self,
        table_name: &str,
        start_key: Bound<Bytes>,
        end_key: Bound<Bytes>,
        limit: i64,
        reversed: bool,
        filter: Option<RowFilter>,
        through: Option<u64>,
    ) -> Result<impl futures::Stream<Item = Result<(Bytes, Vec<(Bytes, Bytes)>)>> + use<>> {
        let request =
            self.range_scan_request(table_name, start_key, end_key, limit, reversed, filter);
        Ok(self
            .typed_read(table_name, request, Read::Scan(through))
            .await?
            .map_ok(|(key, cells, _)| (key, cells)))
    }

    /// The request of a [`Self::range_scan_stream`].
    fn range_scan_request(
        &self,
        table_name: &str,
        start_key: Bound<Bytes>,
        end_key: Bound<Bytes>,
        limit: i64,
        reversed: bool,
        filter: Option<RowFilter>,
    ) -> ReadRowsRequest {
        let range = row_range(start_key, end_key);
        ReadRowsRequest {
            table_name: format!("{}{}", self.table_prefix, table_name),
            rows_limit: limit,
            rows: Some(RowSet {
                row_keys: vec![],
                row_ranges: vec![range],
            }),
            filter: Some(latest_cell_filter(filter)),
            reversed,
            request_stats_view: 2,
            ..ReadRowsRequest::default()
        }
    }

    /// Resolve tx_sequence_numbers to tx digest mapping rows
    /// via a single `multi_get` on the `tx_seq_digest` table.
    ///
    /// Returns a vector parallel to the input: `None` for any tx_seq that has
    /// no row (e.g. not yet indexed).
    pub async fn resolve_tx_digests(
        &mut self,
        tx_sequence_numbers: &[u64],
    ) -> Result<Vec<Option<TxSeqDigestData>>> {
        if tx_sequence_numbers.is_empty() {
            return Ok(Vec::new());
        }

        let keys: Vec<Vec<u8>> = tx_sequence_numbers
            .iter()
            .map(|s| tx_seq_digest::encode_key(*s))
            .collect();

        let rows = self.multi_get(tx_seq_digest::NAME, keys, None).await?;

        let mut by_seq: HashMap<u64, TxSeqDigestData> = HashMap::with_capacity(rows.len());
        for (row_key, cells) in rows {
            let (tx_seq, data) = decode_tx_seq_digest_scan_row(row_key, cells)?;
            by_seq.insert(tx_seq, data);
        }

        Ok(tx_sequence_numbers
            .iter()
            .map(|s| by_seq.get(s).copied())
            .collect())
    }

    /// Resolve one tx_sequence_number to its checkpoint and offset within
    /// that checkpoint, reading only the `tx_offset` and checkpoint-number
    /// columns of `tx_seq_digest`. `None` when the transaction has no row
    /// (e.g. not yet indexed).
    pub async fn resolve_tx_checkpoint_position(
        &mut self,
        tx_sequence_number: u64,
    ) -> Result<Option<TxCheckpointPosition>> {
        let filter = Some(Self::column_filter(&[
            tx_seq_digest::col::TX_OFFSET,
            tx_seq_digest::col::CHECKPOINT_NUMBER,
        ]));
        let rows = self
            .multi_get(
                tx_seq_digest::NAME,
                vec![tx_seq_digest::encode_key(tx_sequence_number)],
                filter,
            )
            .await?;
        let Some((_, cells)) = rows.first() else {
            return Ok(None);
        };
        let (tx_offset, checkpoint_number) = tx_seq_digest::decode_checkpoint_position(cells)?;
        Ok(Some(TxCheckpointPosition {
            checkpoint_number,
            tx_offset,
        }))
    }

    /// Streaming variant of `resolve_tx_digests`. Emits each resolved row as
    /// it arrives from BigTable. Rows missing from the table are silently
    /// dropped (same contract as the non-streaming version, minus the
    /// position-preserving `Option` wrapping).
    pub async fn resolve_tx_digests_stream(
        &mut self,
        tx_sequence_numbers: Vec<u64>,
    ) -> Result<impl futures::Stream<Item = Result<TxSeqDigestData>> + use<>> {
        let keys: Vec<Vec<u8>> = tx_sequence_numbers
            .into_iter()
            .map(tx_seq_digest::encode_key)
            .collect();

        let rows = self
            .multi_get_stream(tx_seq_digest::NAME, keys, None)
            .await?;

        Ok(async_stream::try_stream! {
            futures::pin_mut!(rows);
            while let Some(row) = rows.next().await {
                let (row_key, cells) = row?;
                let (_, data) = decode_tx_seq_digest_scan_row(row_key, cells)?;
                yield data;
            }
        })
    }

    /// Stream `tx_seq_digest` rows over a dense tx_sequence_number range in scan order.
    pub async fn scan_tx_seq_digests_stream(
        &mut self,
        tx_sequence_range: Range<u64>,
        direction: ScanDirection,
        rows_limit: usize,
    ) -> Result<futures::stream::BoxStream<'static, Result<TxSeqDigestData>>> {
        if tx_sequence_range.is_empty() || rows_limit == 0 {
            return Ok(futures::stream::empty().boxed());
        }

        let descending = !direction.is_ascending();
        let tx_sequence_range =
            tx_seq_digest::clamp_range_to_limit(tx_sequence_range, descending, rows_limit);
        let bucket_ranges = tx_seq_digest::split_range_by_bucket(tx_sequence_range, descending);
        let client = self.clone();

        Ok(async_stream::try_stream! {
            let mut bucket_ranges = bucket_ranges.into_iter();
            let Some(first_bucket_range) = bucket_ranges.next() else {
                return;
            };

            let mut current = Some(spawn_tx_seq_digest_bucket_scan(
                client.clone(),
                first_bucket_range,
                direction,
                descending,
            ));
            let mut next = bucket_ranges.next().map(|bucket_range| {
                spawn_tx_seq_digest_bucket_scan(
                    client.clone(),
                    bucket_range,
                    direction,
                    descending,
                )
            });

            while let Some(current_task) = current.take() {
                let dense_rows = current_task
                    .await
                    .context("tx_seq_digest bucket scan task failed")??;
                futures::pin_mut!(dense_rows);
                while let Some(row) = dense_rows.next().await {
                    yield row?;
                }

                current = next.take();
                next = bucket_ranges.next().map(|bucket_range| {
                    spawn_tx_seq_digest_bucket_scan(
                        client.clone(),
                        bucket_range,
                        direction,
                        descending,
                    )
                });
            }
        }
        .boxed())
    }

    /// Resolve tx_sequence_numbers to their containing checkpoint numbers, reading only the
    /// checkpoint-number column from `tx_seq_digest`. Yields
    /// `(tx_sequence_number, checkpoint_number)` per row as it arrives (row-key
    /// order, not the order of `tx_sequence_numbers` — callers needing that
    /// order must reorder).
    pub async fn resolve_tx_checkpoints_stream(
        &mut self,
        tx_sequence_numbers: Vec<u64>,
    ) -> Result<impl futures::Stream<Item = Result<(u64, CheckpointSequenceNumber)>> + use<>> {
        let keys: Vec<Vec<u8>> = tx_sequence_numbers
            .iter()
            .map(|s| tx_seq_digest::encode_key(*s))
            .collect();
        let filter = Some(Self::column_filter(&[
            tx_seq_digest::col::CHECKPOINT_NUMBER,
        ]));
        let rows = self
            .multi_get_stream(tx_seq_digest::NAME, keys, filter)
            .await?;

        Ok(async_stream::try_stream! {
            futures::pin_mut!(rows);
            while let Some(row) = rows.next().await {
                let (key, cells) = row?;
                let tx_seq = tx_seq_digest::decode_key(key.as_ref())?;
                let checkpoint_number = tx_seq_digest::decode_checkpoint_number(&cells)?;
                yield (tx_seq, checkpoint_number);
            }
        })
    }

    /// Streaming variant of `get_transactions_filtered`. Yields
    /// `(TransactionDigest, TransactionData)` per row as it arrives.
    /// Takes an owned `column_filter` so the returned stream does not borrow
    /// from caller-scoped values (avoids lifetime capture in `impl Stream`).
    ///
    /// Splits `digests` into sequential sub-requests of at most
    /// `MAX_TX_DIGESTS_PER_REQUEST` keys so a single call can never
    /// exceed BigTable's `ReadRowsRequest` size limit, regardless of how many
    /// digests a caller passes. An empty `digests` yields an empty stream and
    /// issues no read.
    pub async fn get_transactions_stream(
        &mut self,
        digests: Vec<TransactionDigest>,
        column_filter: Option<RowFilter>,
    ) -> Result<impl futures::Stream<Item = Result<(TransactionDigest, TransactionData)>> + use<>>
    {
        let mut client = self.clone();
        Ok(async_stream::try_stream! {
            for chunk in digests.chunks(MAX_TX_DIGESTS_PER_REQUEST) {
                let keys: Vec<Vec<u8>> = chunk
                    .iter()
                    .map(tables::transactions::encode_key)
                    .collect();
                let filter = column_filter.clone();
                let rows = client
                    .multi_get_stream(tables::transactions::NAME, keys, filter)
                    .await?;
                futures::pin_mut!(rows);
                while let Some(row) = rows.next().await {
                    let (key, cells) = row?;
                    let tx = decode_transaction(&key, &cells)?;
                    yield (tx.digest, tx);
                }
            }
        })
    }

    /// Streaming variant of `get_objects`. Yields each live `Object` as it arrives; keys with no
    /// row or a tombstone row yield nothing.
    pub async fn get_objects_stream(
        &mut self,
        object_keys: Vec<ObjectKey>,
    ) -> Result<impl futures::Stream<Item = Result<Object>> + use<>> {
        let keys: Vec<Vec<u8>> = object_keys.iter().map(Self::raw_object_key).collect();
        let rows = self
            .multi_get_stream(tables::objects::NAME, keys, None)
            .await?;

        Ok(async_stream::try_stream! {
            futures::pin_mut!(rows);
            while let Some(row) = rows.next().await {
                let (_key, cells) = row?;
                if let Some(object) = tables::objects::decode(&cells)?.into_live() {
                    yield object;
                }
            }
        })
    }

    /// Multi-get `object_keys` from the `objects` table, live or removed, each with its row: the
    /// object, or how it was removed. Without `with_contents`, live rows are read as keys alone
    /// and list no object, as in [`Self::object_versions_stream`]. Keys with no row yield nothing.
    pub async fn get_object_rows_stream(
        &mut self,
        object_keys: Vec<ObjectKey>,
        with_contents: bool,
    ) -> Result<impl futures::Stream<Item = Result<(ObjectKey, ObjectVersionRow)>> + use<>> {
        let keys: Vec<Vec<u8>> = object_keys.iter().map(Self::raw_object_key).collect();
        let filter = (!with_contents).then(Self::object_contents_stripped_filter);
        let rows = self
            .multi_get_stream(tables::objects::NAME, keys, filter)
            .await?;
        Ok(rows.map(move |row| {
            let (row_key, row) = row?;
            let key = tables::objects::decode_key(&row_key)?;
            Ok((
                key,
                tables::objects::decode_version_row(&row, with_contents)?,
            ))
        }))
    }

    /// Multi-get `object_keys` from the `objects_v2` table, live or removed, each with its row and
    /// the checkpoint that wrote it. With `written_by`, BigTable leaves out every row written above
    /// that checkpoint, as if it did not exist. Without `with_contents`, live rows are read as
    /// keys alone and list no object. Keys with no row yield nothing. One `ReadRows`.
    pub async fn get_objects_v2_rows_stream(
        &mut self,
        object_keys: Vec<ObjectKey>,
        written_by: Option<CheckpointSequenceNumber>,
        with_contents: bool,
    ) -> Result<impl futures::Stream<Item = Result<(ObjectKey, ObjectsV2Row)>> + use<>> {
        let keys = object_keys
            .iter()
            .map(tables::objects_v2::encode_key)
            .collect();
        let filter = Self::objects_v2_filter(written_by, with_contents);
        let rows = self
            .timestamped_multi_get_stream(tables::objects_v2::NAME, keys, filter)
            .await?;
        Ok(rows.map(move |row| {
            let (row_key, cells, timestamp_micros) = row?;
            Ok((
                tables::objects_v2::decode_key(&row_key)?,
                tables::objects_v2::decode(&cells, timestamp_micros, with_contents)?,
            ))
        }))
    }

    /// The newest row of `object_id` in the `objects_v2` table at or below `max_version`, live or
    /// removed, with its version and the checkpoint that wrote it. With `written_by`, only rows
    /// written at or below that checkpoint count, so the row is the object's newest version at or
    /// below `max_version` as of the end of that checkpoint. Without `with_contents`, a live row
    /// is read as its key alone and lists no object.
    ///
    /// One forward scan from `(object_id, max_version)` down to the object's first version,
    /// limited to one row. BigTable reads and drops the rows it skips, the versions at or below
    /// `max_version` written above `written_by`, so the read costs one row only when few such
    /// versions exist, as for a `written_by` near the indexer's progress.
    pub async fn get_newest_object_v2(
        &mut self,
        object_id: ObjectID,
        max_version: SequenceNumber,
        written_by: Option<CheckpointSequenceNumber>,
        with_contents: bool,
    ) -> Result<Option<(SequenceNumber, ObjectsV2Row)>> {
        self.read_newest_object_v2(
            object_id,
            max_version,
            written_by,
            with_contents,
            Read::NewestObject {
                written_by,
                with_contents,
            },
        )
        .await
    }

    /// The caller caches which version is current. Share the full row with exact
    /// reads of that immutable version, not with searches at other checkpoints.
    pub async fn get_latest_object_v2_for_point_cache(
        &mut self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<(SequenceNumber, ObjectsV2Row)>> {
        self.read_newest_object_v2(
            object_id,
            SequenceNumber::MAX,
            Some(checkpoint),
            true,
            Read::LatestObjectForPointCache(checkpoint),
        )
        .await
    }

    async fn read_newest_object_v2(
        &mut self,
        object_id: ObjectID,
        max_version: SequenceNumber,
        written_by: Option<CheckpointSequenceNumber>,
        with_contents: bool,
        read: Read,
    ) -> Result<Option<(SequenceNumber, ObjectsV2Row)>> {
        let start_key = tables::objects_v2::encode_key(&ObjectKey(object_id, max_version));
        let end_key = tables::objects_v2::encode_key(&ObjectKey::min_for_id(&object_id));
        let request = self.range_scan_request(
            tables::objects_v2::NAME,
            Bound::Included(start_key.into()),
            Bound::Included(end_key.into()),
            1,
            false,
            Self::objects_v2_filter(written_by, with_contents),
        );
        let rows: Vec<TimestampedRow> = self
            .typed_read(tables::objects_v2::NAME, request, read)
            .await?
            .try_collect()
            .await?;
        let Some((row_key, cells, timestamp_micros)) = rows.into_iter().next() else {
            return Ok(None);
        };
        Ok(Some((
            tables::objects_v2::decode_key(&row_key)?.1,
            tables::objects_v2::decode(&cells, timestamp_micros, with_contents)?,
        )))
    }

    /// The filter of an `objects_v2` read: only the rows written at or below `written_by`, if set,
    /// with live objects' contents emptied unless `with_contents`.
    fn objects_v2_filter(written_by: Option<u64>, with_contents: bool) -> Option<RowFilter> {
        let written_by = written_by.map(|checkpoint| RowFilter {
            filter: Some(Filter::TimestampRangeFilter(TimestampRange {
                start_timestamp_micros: 0,
                end_timestamp_micros: tables::checkpoint_cell_timestamps_end_micros(checkpoint),
            })),
        });
        let contents_stripped = (!with_contents).then(Self::object_contents_stripped_filter);
        match (written_by, contents_stripped) {
            (Some(written_by), Some(contents_stripped)) => Some(RowFilter {
                filter: Some(Filter::Chain(Chain {
                    filters: vec![written_by, contents_stripped],
                })),
            }),
            (written_by, contents_stripped) => written_by.or(contents_stripped),
        }
    }

    /// Resolve a half-open checkpoint range to the tx_sequence_number range it spans. Checkpoint 0
    /// resolves to tx_sequence_number 0. An empty checkpoint range can only be of the form [x, x)
    /// and maps to an empty transaction range [t, t).
    pub async fn checkpoint_to_tx_range(
        &mut self,
        checkpoint_range: Range<u64>,
    ) -> Result<Range<u64>> {
        let boundaries = self
            .checkpoint_tx_boundaries(&[checkpoint_range.start, checkpoint_range.end])
            .await?;
        Ok(boundaries[&checkpoint_range.start]..boundaries[&checkpoint_range.end])
    }

    /// Resolve each of `checkpoints` to the tx_sequence_number of its first transaction, one past
    /// the last transaction of the checkpoint before it, in one read. Checkpoint 0 resolves to
    /// tx_sequence_number 0.
    pub async fn checkpoint_tx_boundaries(
        &mut self,
        checkpoints: &[u64],
    ) -> Result<HashMap<u64, u64>> {
        let mut keys: Vec<u64> = checkpoints
            .iter()
            .filter(|&&cp| cp > 0)
            .map(|cp| cp - 1)
            .collect();
        keys.sort_unstable();
        keys.dedup();

        let rows = if keys.is_empty() {
            vec![]
        } else {
            self.get_checkpoints_filtered(&keys, Some(&[tables::checkpoints::col::SUMMARY]))
                .await?
        };
        let network_totals: HashMap<u64, u64> = rows
            .iter()
            .filter_map(|row| row.summary.as_ref())
            .map(|summary| (summary.sequence_number, summary.network_total_transactions))
            .collect();

        checkpoints
            .iter()
            .map(|&cp| {
                if cp == 0 {
                    return Ok((cp, 0));
                }
                let lookup_cp = cp - 1;
                network_totals
                    .get(&lookup_cp)
                    .map(|total| (cp, *total))
                    .with_context(|| format!("checkpoint summary {} not found", lookup_cp))
            })
            .collect()
    }

    /// Resolve `tx_sequence_number`s to fully-populated transaction rows in
    /// two multi_gets: one against `tx_seq_digest` for the digest, one
    /// against `transactions` for the row bodies. Tx_seqs that don't resolve
    /// (not yet indexed) or whose row is missing are silently dropped.
    ///
    /// Output ordering is not tx_seq order — callers that need a sorted page
    /// should sort by `tx_seq` at the end. Callers should pass a bounded
    /// slice (typically `page_size + 1`) so the multi_gets stay well-sized.
    pub async fn get_transactions_for_seqs(
        &mut self,
        seqs: Vec<u64>,
        columns: Option<&[&str]>,
    ) -> Result<Vec<(u64, crate::TransactionData)>> {
        if seqs.is_empty() {
            return Ok(Vec::new());
        }
        let resolved = self.resolve_tx_digests(&seqs).await?;
        let mut pairs: Vec<TxSeqDigestData> = Vec::with_capacity(resolved.len());
        let mut digests: Vec<TransactionDigest> = Vec::with_capacity(resolved.len());
        for row in resolved.into_iter().flatten() {
            pairs.push(row);
            digests.push(row.digest);
        }
        if digests.is_empty() {
            return Ok(Vec::new());
        }
        let tx_data_vec = self.get_transactions_filtered(&digests, columns).await?;
        let mut by_digest: HashMap<TransactionDigest, crate::TransactionData> =
            tx_data_vec.into_iter().map(|tx| (tx.digest, tx)).collect();
        Ok(pairs
            .into_iter()
            .filter_map(|row| {
                by_digest
                    .remove(&row.digest)
                    .map(|tx| (row.tx_sequence_number, tx))
            })
            .collect())
    }
}

type TxSeqDigestScanStream = futures::stream::BoxStream<'static, Result<TxSeqDigestData>>;
type TxSeqDigestScanTask = TaskGuard<Result<TxSeqDigestScanStream>>;

/// The Bigtable row range between `start` and `end`, each included, excluded, or open.
fn row_range(start: Bound<Bytes>, end: Bound<Bytes>) -> RowRange {
    RowRange {
        start_key: match start {
            Bound::Included(key) => Some(StartKey::StartKeyClosed(key)),
            Bound::Excluded(key) => Some(StartKey::StartKeyOpen(key)),
            Bound::Unbounded => None,
        },
        end_key: match end {
            Bound::Included(key) => Some(EndKey::EndKeyClosed(key)),
            Bound::Excluded(key) => Some(EndKey::EndKeyOpen(key)),
            Bound::Unbounded => None,
        },
    }
}

fn spawn_tx_seq_digest_bucket_scan(
    mut client: BigTableClient,
    bucket_range: Range<u64>,
    direction: ScanDirection,
    descending: bool,
) -> TxSeqDigestScanTask {
    TaskGuard::new(tokio::spawn(async move {
        open_tx_seq_digest_bucket_scan(&mut client, bucket_range, direction, descending).await
    }))
}

async fn open_tx_seq_digest_bucket_scan(
    client: &mut BigTableClient,
    bucket_range: Range<u64>,
    direction: ScanDirection,
    descending: bool,
) -> Result<TxSeqDigestScanStream> {
    let rows_limit = i64::try_from(bucket_range.end - bucket_range.start)
        .context("tx_seq_digest bucket scan limit exceeds i64")?;
    let start_key = tx_seq_digest::encode_key(bucket_range.start);
    let end_key = tx_seq_digest::encode_key(bucket_range.end - 1);
    let rows = client
        .range_scan_stream(
            tx_seq_digest::NAME,
            Bound::Included(Bytes::from(start_key)),
            Bound::Included(Bytes::from(end_key)),
            rows_limit,
            descending,
            None,
            Some(bucket_range.end),
        )
        .await?;
    Ok(validate_dense_scan(
        rows,
        bucket_range,
        direction,
        rows_limit,
        decode_tx_seq_digest_scan_row,
        "tx_seq_digest",
    ))
}

fn validate_dense_scan<S, T, F>(
    rows: S,
    range: Range<u64>,
    direction: ScanDirection,
    rows_limit: i64,
    decode: F,
    name: &'static str,
) -> futures::stream::BoxStream<'static, Result<T>>
where
    S: futures::Stream<Item = Result<(Bytes, Vec<(Bytes, Bytes)>)>> + Send + 'static,
    T: Send + 'static,
    F: Fn(Bytes, Vec<(Bytes, Bytes)>) -> Result<(u64, T)> + Send + 'static,
{
    async_stream::try_stream! {
        let mut expected = next_expected_in_range(None, &range, direction);
        let mut rows_seen = 0i64;
        futures::pin_mut!(rows);
        while let Some(row) = rows.next().await {
            let (key, cells) = row?;
            let (sequence, item) = decode(key, cells)?;
            let expected_sequence = match expected {
                Some(expected_sequence) => expected_sequence,
                None => {
                    Err(anyhow::anyhow!(
                        "{name} scan returned row {sequence} after range was exhausted"
                    ))?;
                    unreachable!();
                }
            };
            if sequence != expected_sequence {
                Err(anyhow::anyhow!(
                    "{name} scan expected dense row {expected_sequence}, got {sequence}"
                ))?;
            }
            rows_seen += 1;
            expected = next_expected_in_range(Some(sequence), &range, direction);
            yield item;
        }

        if rows_seen < rows_limit
            && let Some(expected_sequence) = expected
        {
            Err(anyhow::anyhow!("{name} scan ended before dense row {expected_sequence}"))?;
        }
    }
    .boxed()
}

fn next_expected_in_range(
    previous: Option<u64>,
    range: &Range<u64>,
    direction: ScanDirection,
) -> Option<u64> {
    match (previous, direction) {
        (None, ScanDirection::Ascending) => Some(range.start),
        (None, ScanDirection::Descending) => range.end.checked_sub(1),
        (Some(previous), ScanDirection::Ascending) => {
            let next = previous.checked_add(1)?;
            (next < range.end).then_some(next)
        }
        (Some(previous), ScanDirection::Descending) => {
            if previous > range.start {
                Some(previous - 1)
            } else {
                None
            }
        }
    }
}

fn decode_transaction(key: &[u8], cells: &[(Bytes, Bytes)]) -> Result<TransactionData> {
    let digest = TransactionDigest::from(
        <[u8; 32]>::try_from(key).context("invalid transaction digest key length")?,
    );
    tables::transactions::decode(digest, cells)
}

fn decode_checkpoint_scan_row(
    row_key: Bytes,
    cells: Vec<(Bytes, Bytes)>,
) -> Result<(u64, (CheckpointSequenceNumber, CheckpointData))> {
    let bytes: [u8; 8] = row_key
        .as_ref()
        .try_into()
        .context("invalid checkpoint row key length")?;
    let sequence_number = u64::from_be_bytes(bytes);
    let checkpoint = tables::checkpoints::decode(&cells)?;
    Ok((sequence_number, (sequence_number, checkpoint)))
}

fn decode_tx_seq_digest_scan_row(
    row_key: Bytes,
    cells: Vec<(Bytes, Bytes)>,
) -> Result<(u64, TxSeqDigestData)> {
    let tx_sequence_number = tx_seq_digest::decode_key(row_key.as_ref())?;
    let (digest, event_count, tx_offset, checkpoint_number) = tx_seq_digest::decode(&cells)?;
    Ok((
        tx_sequence_number,
        TxSeqDigestData {
            tx_sequence_number,
            digest,
            event_count,
            tx_offset,
            checkpoint_number,
        },
    ))
}

/// Report a failed MutateRows to batch-write flow control. A quarantine cancellation is decided
/// locally and says nothing about BigTable's load, so it is not reported.
fn report_write_failure(write_admission: Option<WriteAdmission<'_>>, status: &tonic::Status) {
    if let Some(write_admission) = write_admission
        && !is_quarantine_cancellation(status)
    {
        write_admission.fail(status.code());
    }
}

impl std::fmt::Display for PartialWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "partial write: {} entries failed",
            self.failed_keys.len()
        )?;
        for failed in &self.failed_keys {
            write!(f, "\n  code {}: {}", failed.code, failed.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for PartialWriteError {}

#[async_trait]
impl KeyValueStoreReader for BigTableClient {
    async fn get_objects(&mut self, object_keys: &[ObjectKey]) -> Result<Vec<Object>> {
        let keys: Vec<Vec<u8>> = object_keys.iter().map(Self::raw_object_key).collect();
        let mut objects = vec![];
        for (_, row) in self.multi_get(tables::objects::NAME, keys, None).await? {
            objects.extend(tables::objects::decode(&row)?.into_live());
        }
        Ok(objects)
    }

    async fn get_transactions(
        &mut self,
        transactions: &[TransactionDigest],
    ) -> Result<Vec<TransactionData>> {
        self.get_transactions_filtered(transactions, None).await
    }

    async fn get_checkpoints(
        &mut self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Result<Vec<CheckpointData>> {
        let mut checkpoints = self
            .get_checkpoints_filtered(sequence_numbers, None)
            .await?;
        self.rebuild_checkpoint_contents(&mut checkpoints).await?;
        Ok(checkpoints)
    }

    async fn get_checkpoint_by_digest(
        &mut self,
        digest: CheckpointDigest,
    ) -> Result<Option<CheckpointData>> {
        let Some(mut checkpoint) = self.get_checkpoint_by_digest_filtered(digest, None).await?
        else {
            return Ok(None);
        };
        self.rebuild_checkpoint_contents(std::slice::from_mut(&mut checkpoint))
            .await?;
        Ok(Some(checkpoint))
    }

    async fn get_watermark_for_pipelines(
        &mut self,
        pipelines: &[&str],
    ) -> Result<Option<WatermarkV1>> {
        if pipelines.is_empty() {
            bail!("at least one watermark pipeline must be provided");
        }

        let watermarks = self.get_pipeline_watermarks(pipelines).await?;

        // A pipeline whose row is missing or lacks the v1 schema is absent from `watermarks`. A
        // row is hidden if `checkpoint_hi_inclusive == None` or
        // `checkpoint_hi_inclusive < reader_lo`. If any pipeline is absent or hidden, the whole
        // result is missing: `Ok(None)`.
        if watermarks.len() != pipelines.len() {
            return Ok(None);
        }

        let mut min_wm: Option<(u64, WatermarkV1)> = None;
        for wm in watermarks.into_values() {
            let Some(cp) = wm.checkpoint_hi_inclusive.filter(|cp| *cp >= wm.reader_lo) else {
                return Ok(None);
            };
            if min_wm.as_ref().is_none_or(|(prev, _)| cp < *prev) {
                min_wm = Some((cp, wm));
            }
        }

        Ok(min_wm.map(|(_, wm)| wm))
    }

    async fn get_latest_object(&mut self, object_id: &ObjectID) -> Result<Option<Object>> {
        self.get_object_lt_or_eq_version(*object_id, SequenceNumber::MAX)
            .await
    }

    async fn get_object_lt_or_eq_version(
        &mut self,
        object_id: ObjectID,
        version: SequenceNumber,
    ) -> Result<Option<Object>> {
        // The newest row in `[(id, 0), (id, version)]`, live or tombstone, is the object's state
        // at `version`.
        let start_key = Bytes::from(Self::raw_object_key(&ObjectKey::min_for_id(&object_id)));
        let end_key = Bytes::from(Self::raw_object_key(&ObjectKey(object_id, version)));
        let Some((_, row)) = self
            .range_scan(
                tables::objects::NAME,
                Bound::Included(start_key),
                Bound::Included(end_key),
                1,
                true,
                None,
                None,
            )
            .await?
            .pop()
        else {
            return Ok(None);
        };
        Ok(tables::objects::decode(&row)?.into_live())
    }

    async fn get_live_object_versions(
        &mut self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<Object>> {
        // A zero `rows_limit` means no limit to BigTable, so an empty page is answered locally.
        if versions.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        let rows_limit = i64::try_from(limit).context("object versions limit exceeds i64")?;
        let start_key = Bytes::from(Self::raw_object_key(&ObjectKey(
            object_id,
            *versions.start(),
        )));
        let end_key = Bytes::from(Self::raw_object_key(&ObjectKey(object_id, *versions.end())));
        // Keep only the live-object column, so tombstone rows come back empty and BigTable drops
        // them before applying `rows_limit`.
        let live_only = Self::column_filter(&[tables::objects::col::OBJECT]);
        let rows = self
            .range_scan(
                tables::objects::NAME,
                Bound::Included(start_key),
                Bound::Included(end_key),
                rows_limit,
                descending,
                Some(live_only),
                None,
            )
            .await?;
        rows.into_iter()
            .map(|(_, row)| match tables::objects::decode(&row)? {
                ObjectRow::Live(object) => Ok(object),
                ObjectRow::Tombstone(_) => bail!("live-only object scan returned a tombstone"),
            })
            .collect()
    }

    async fn get_object_version_at_checkpoint(
        &mut self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<(SequenceNumber, ObjectStatus)>> {
        // Rows sort newest checkpoint first, so the first row from `(id, checkpoint)` to
        // `(id, 0)` is the object's state at `checkpoint`.
        let start_key = Bytes::from(tables::object_versions_by_checkpoint::encode_key(
            &object_id, checkpoint,
        ));
        let end_key = Bytes::from(tables::object_versions_by_checkpoint::encode_key(
            &object_id, 0,
        ));
        let Some((_, row)) = self
            .range_scan(
                tables::object_versions_by_checkpoint::NAME,
                Bound::Included(start_key),
                Bound::Included(end_key),
                1,
                false,
                None,
                Some(checkpoint),
            )
            .await?
            .pop()
        else {
            return Ok(None);
        };
        Ok(Some(tables::object_versions_by_checkpoint::decode(&row)?))
    }

    async fn get_object_at_checkpoint(
        &mut self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<Object>> {
        let Some((version, ObjectStatus::Live)) = self
            .get_object_version_at_checkpoint(object_id, checkpoint)
            .await?
        else {
            return Ok(None);
        };
        Ok(self
            .get_objects(&[ObjectKey(object_id, version)])
            .await?
            .pop())
    }

    async fn get_epoch(&mut self, epoch_id: EpochId) -> Result<Option<EpochData>> {
        Ok(self.get_epochs_filtered(&[epoch_id], None).await?.pop())
    }

    async fn get_protocol_configs(
        &mut self,
        protocol_version: u64,
    ) -> Result<Option<ProtocolConfigData>> {
        let key = tables::protocol_configs::encode_key(protocol_version);
        match self
            .multi_get(tables::protocol_configs::NAME, vec![key], None)
            .await?
            .pop()
        {
            Some((_, row)) => Ok(Some(tables::protocol_configs::decode(&row)?)),
            None => Ok(None),
        }
    }

    async fn get_protocol_configs_v2(
        &mut self,
        protocol_version: u64,
    ) -> Result<Option<ProtocolConfigV2Data>> {
        let key = tables::protocol_configs_v2::encode_key(protocol_version);
        match self
            .multi_get(tables::protocol_configs_v2::NAME, vec![key], None)
            .await?
            .pop()
        {
            Some((_, row)) => Ok(Some(tables::protocol_configs_v2::decode(&row)?)),
            None => Ok(None),
        }
    }

    async fn get_latest_epoch(&mut self) -> Result<Option<EpochData>> {
        self.get_latest_epoch_filtered(None).await
    }

    async fn get_events_for_transactions(
        &mut self,
        transaction_digests: &[TransactionDigest],
    ) -> Result<Vec<(TransactionDigest, TransactionEventsData)>> {
        let query = self.multi_get(
            tables::transactions::NAME,
            transaction_digests
                .iter()
                .map(tables::transactions::encode_key)
                .collect(),
            Some(RowFilter {
                filter: Some(Filter::ColumnQualifierRegexFilter(
                    format!(
                        "^({}|{})$",
                        tables::transactions::col::EVENTS,
                        tables::transactions::col::TIMESTAMP
                    )
                    .into(),
                )),
            }),
        );
        let mut results = vec![];

        for (key, row) in query.await? {
            let events_data = tables::transactions::decode_events(&row)?;

            let key_array: [u8; 32] = key
                .as_ref()
                .try_into()
                .context("Failed to deserialize transaction digest")?;
            let transaction_digest = TransactionDigest::from(key_array);

            results.push((transaction_digest, events_data));
        }

        Ok(results)
    }

    async fn get_transaction_timestamps(
        &mut self,
        transaction_digests: &[TransactionDigest],
    ) -> Result<Vec<(TransactionDigest, u64)>> {
        let query = self.multi_get(
            tables::transactions::NAME,
            transaction_digests
                .iter()
                .map(tables::transactions::encode_key)
                .collect(),
            Some(RowFilter {
                filter: Some(Filter::ColumnQualifierRegexFilter(
                    format!("^{}$", tables::transactions::col::TIMESTAMP).into(),
                )),
            }),
        );
        let mut results = vec![];

        for (key, row) in query.await? {
            let timestamp_ms = tables::transactions::decode_timestamp(&row)?;

            let key_array: [u8; 32] = key
                .as_ref()
                .try_into()
                .context("Failed to deserialize transaction digest")?;
            let transaction_digest = TransactionDigest::from(key_array);

            results.push((transaction_digest, timestamp_ms));
        }

        Ok(results)
    }

    async fn get_package_original_ids(
        &mut self,
        package_ids: &[ObjectID],
    ) -> Result<Vec<(ObjectID, ObjectID)>> {
        let keys: Vec<Vec<u8>> = package_ids
            .iter()
            .map(|id| tables::packages_by_id::encode_key(id.as_ref()))
            .collect();
        let mut results = vec![];
        for (key, row) in self
            .multi_get(tables::packages_by_id::NAME, keys, None)
            .await?
        {
            let original_id_bytes = tables::packages_by_id::decode(&row)?;
            let pkg_id = ObjectID::from_bytes(key.as_ref())?;
            let original_id = ObjectID::from_bytes(&original_id_bytes)?;
            results.push((pkg_id, original_id));
        }
        Ok(results)
    }

    async fn get_packages_by_version(
        &mut self,
        keys: &[(ObjectID, u64)],
    ) -> Result<Vec<PackageData>> {
        let raw_keys: Vec<Vec<u8>> = keys
            .iter()
            .map(|(original_id, version)| {
                tables::packages::encode_key(original_id.as_ref(), *version)
            })
            .collect();
        let mut results = vec![];
        for (key, row) in self
            .multi_get(tables::packages::NAME, raw_keys, None)
            .await?
        {
            results.push(tables::packages::decode(key.as_ref(), &row)?);
        }
        Ok(results)
    }

    async fn get_package_latest(
        &mut self,
        original_id: ObjectID,
        cp_bound: u64,
    ) -> Result<Option<PackageData>> {
        let start_key = Bytes::from(tables::packages::encode_key(original_id.as_ref(), 0));
        let end_key = Bytes::from(tables::packages::encode_key_upper_bound(
            original_id.as_ref(),
        ));

        let filter = package_published_at_most_filter(cp_bound);

        match self
            .range_scan(
                tables::packages::NAME,
                Bound::Included(start_key),
                Bound::Included(end_key),
                1,
                true,
                Some(filter),
                Some(cp_bound),
            )
            .await?
            .pop()
        {
            Some((key, row)) => Ok(Some(tables::packages::decode(key.as_ref(), &row)?)),
            None => Ok(None),
        }
    }

    async fn get_package_versions(
        &mut self,
        original_id: ObjectID,
        cp_bound: u64,
        versions: Range<u64>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<PackageData>> {
        if versions.is_empty() || limit == 0 {
            return Ok(vec![]);
        }

        let start_key = Bytes::from(tables::packages::encode_key(
            original_id.as_ref(),
            versions.start,
        ));
        let end_key = Bytes::from(tables::packages::encode_key(
            original_id.as_ref(),
            versions.end - 1,
        ));

        // Publication checkpoints are non-decreasing within a lineage, so an ascending scan
        // can stop at the first row above `cp_bound`. A descending scan encounters those rows
        // first and needs the server to filter them out before applying `limit`.
        let filter = descending.then(|| package_published_at_most_filter(cp_bound));
        let rows = self
            .range_scan_stream(
                tables::packages::NAME,
                Bound::Included(start_key),
                Bound::Included(end_key),
                i64::try_from(limit).context("package versions limit exceeds i64")?,
                descending,
                filter,
                Some(cp_bound),
            )
            .await?;

        futures::pin_mut!(rows);
        let mut results = Vec::with_capacity(limit.min(1000));
        while let Some(row) = rows.next().await {
            let (key, cells) = row?;
            let pkg = tables::packages::decode(key.as_ref(), &cells)?;
            if pkg.cp_sequence_number <= cp_bound {
                results.push(pkg);
                if results.len() >= limit {
                    break;
                }
            } else if !descending {
                break;
            }
        }
        Ok(results)
    }

    async fn get_packages_by_checkpoint_range(
        &mut self,
        lower: Bound<PackagePublishKey>,
        upper: Bound<PackagePublishKey>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<PackageData>> {
        // Bigtable rejects a row range that starts past its end, so an empty range is answered
        // here.
        let empty = match (&lower, &upper) {
            (Bound::Included(lower), Bound::Included(upper)) => lower > upper,
            (
                Bound::Included(lower) | Bound::Excluded(lower),
                Bound::Included(upper) | Bound::Excluded(upper),
            ) => lower >= upper,
            _ => false,
        };
        if empty || limit == 0 {
            return Ok(vec![]);
        }

        let encode = |key: PackagePublishKey| {
            Bytes::from(tables::packages_by_checkpoint::encode_key(
                key.checkpoint,
                key.original_id.as_ref(),
                key.version,
            ))
        };
        let through = match &upper {
            Bound::Included(key) | Bound::Excluded(key) => Some(key.checkpoint),
            Bound::Unbounded => None,
        };
        let rows = self
            .range_scan(
                tables::packages_by_checkpoint::NAME,
                lower.map(encode),
                upper.map(encode),
                i64::try_from(limit).context("packages by checkpoint limit exceeds i64")?,
                descending,
                None,
                through,
            )
            .await?;

        // Extract (original_id, version) from index keys, then batch-fetch from packages table.
        let lookup_keys: Vec<(ObjectID, u64)> = rows
            .iter()
            .map(|(key, _)| {
                let (_, original_id, version) =
                    tables::packages_by_checkpoint::decode_key(key.as_ref())?;
                Ok((ObjectID::from_bytes(&original_id)?, version))
            })
            .collect::<Result<Vec<_>>>()?;

        let packages = self.get_packages_by_version(&lookup_keys).await?;
        let mut package_map: HashMap<(ObjectID, u64), PackageData> = packages
            .into_iter()
            .map(|p| {
                Ok((
                    (ObjectID::from_bytes(&p.original_id)?, p.package_version),
                    p,
                ))
            })
            .collect::<Result<_>>()?;

        // A listing that skipped a version would end its page early, which a caller reads as the
        // end of the listing, so a version indexed without its `packages` row is an error.
        lookup_keys
            .into_iter()
            .map(|(original_id, version)| {
                package_map
                    .remove(&(original_id, version))
                    .with_context(|| {
                        format!(
                            "package {original_id} version {version} is in packages_by_checkpoint \
                             but has no packages row"
                        )
                    })
            })
            .collect()
    }

    async fn get_system_package_ids(&mut self) -> Result<Vec<ObjectID>> {
        self.range_scan(
            tables::system_packages::NAME,
            Bound::Unbounded,
            Bound::Unbounded,
            0,
            false,
            Some(Self::keys_only_filter()),
            None,
        )
        .await?
        .into_iter()
        .map(|(key, _)| Ok(ObjectID::from_bytes(key.as_ref())?))
        .collect()
    }
}

fn u64_be(v: u64) -> Bytes {
    Bytes::copy_from_slice(&v.to_be_bytes())
}

/// Build `Mutation::SetCell` entries for the given `(column, value)` cells, all in the `sui`
/// column family with server-assigned timestamps.
fn build_set_cell_mutations(
    cells: impl IntoIterator<Item = (&'static str, Bytes)>,
) -> Vec<Mutation> {
    cells
        .into_iter()
        .map(|(col, val)| Mutation {
            mutation: Some(mutation::Mutation::SetCell(SetCell {
                family_name: tables::FAMILY.to_string(),
                column_qualifier: Bytes::from(col),
                timestamp_micros: -1,
                value: val,
            })),
        })
        .collect()
}

/// Build a `RowFilter` matching cells in `sui:<column>` whose value is `>= value` (interpreted
/// as raw cell bytes; callers pass the u64 BE encoding for watermark cells). Used as the
/// CAS predicate for the monotonic-increase setters: predicate matches iff the existing value
/// would block the write.
fn column_value_at_least_filter(column: &str, value: Bytes) -> RowFilter {
    RowFilter {
        filter: Some(Filter::Chain(Chain {
            filters: vec![
                RowFilter {
                    filter: Some(Filter::FamilyNameRegexFilter(tables::FAMILY.to_string())),
                },
                RowFilter {
                    filter: Some(Filter::ColumnQualifierRegexFilter(Bytes::from(format!(
                        "^{}$",
                        column
                    )))),
                },
                RowFilter {
                    filter: Some(Filter::ValueRangeFilter(ValueRange {
                        start_value: Some(value_range::StartValue::StartValueClosed(value)),
                        end_value: None,
                    })),
                },
            ],
        })),
    }
}

fn latest_cell_filter(selector: Option<RowFilter>) -> RowFilter {
    let latest = RowFilter {
        filter: Some(Filter::CellsPerColumnLimitFilter(1)),
    };
    match selector {
        Some(selector) => RowFilter {
            filter: Some(Filter::Chain(Chain {
                filters: vec![selector, latest],
            })),
        },
        None => latest,
    }
}

/// Build a `RowFilter` matching rows whose latest `sui:<column>` cell has a value of at most
/// `value` (raw-byte comparison; callers pass the u64 BE encoding). Used as a Condition
/// predicate for upper-bounded reads.
fn column_value_at_most_filter(column: &str, value: Bytes) -> RowFilter {
    RowFilter {
        filter: Some(Filter::Chain(Chain {
            filters: vec![
                RowFilter {
                    filter: Some(Filter::FamilyNameRegexFilter(tables::FAMILY.to_string())),
                },
                RowFilter {
                    filter: Some(Filter::ColumnQualifierRegexFilter(Bytes::from(format!(
                        "^{}$",
                        column
                    )))),
                },
                RowFilter {
                    filter: Some(Filter::CellsPerColumnLimitFilter(1)),
                },
                RowFilter {
                    filter: Some(Filter::ValueRangeFilter(ValueRange {
                        start_value: None,
                        end_value: Some(value_range::EndValue::EndValueClosed(value)),
                    })),
                },
            ],
        })),
    }
}

/// Build a `RowFilter` passing only `packages` rows published at or before `cp_bound`.
fn package_published_at_most_filter(cp_bound: u64) -> RowFilter {
    RowFilter {
        filter: Some(Filter::Condition(Box::new(Condition {
            predicate_filter: Some(Box::new(column_value_at_most_filter(
                tables::packages::col::CP,
                u64_be(cp_bound),
            ))),
            true_filter: Some(Box::new(RowFilter {
                filter: Some(Filter::PassAllFilter(true)),
            })),
            false_filter: None,
        }))),
    }
}

/// Build a `RowFilter` matching any cell in the `sui:<column>` column. Used as a CAS predicate
/// for "create-if-absent" paths: if the predicate matches, the cell already exists.
fn column_exists_filter(column: &str) -> RowFilter {
    RowFilter {
        filter: Some(Filter::Chain(Chain {
            filters: vec![
                RowFilter {
                    filter: Some(Filter::FamilyNameRegexFilter(tables::FAMILY.to_string())),
                },
                RowFilter {
                    filter: Some(Filter::ColumnQualifierRegexFilter(Bytes::from(format!(
                        "^{}$",
                        column
                    )))),
                },
            ],
        })),
    }
}

#[cfg(test)]
mod tests {
    use crate::bigtable::mock_server::{ExpectedCall, MockBigtableServer};
    use crate::bigtable::proto::bigtable::v2::RateLimitInfo;
    use futures::{TryStreamExt, stream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::tables::objects::ObjectTombstone;

    fn row(sequence: u64) -> Result<(Bytes, Vec<(Bytes, Bytes)>)> {
        Ok((Bytes::from(sequence.to_be_bytes().to_vec()), Vec::new()))
    }

    fn enabled_client_effective_qps(client: &BigTableClient) -> f64 {
        client
            .flow_controller
            .as_ref()
            .expect("batch-write flow control is enabled")
            .effective_qps()
    }

    async fn drive_successful_writes_until_rate_changes(
        client: &mut BigTableClient,
        make_entry: impl Fn() -> Entry,
        initial_qps: f64,
    ) -> f64 {
        const MAX_WRITES: usize = 20;
        const MAX_DRIVE_TIME: Duration = Duration::from_secs(5);

        tokio::time::timeout(MAX_DRIVE_TIME, async {
            for _ in 0..MAX_WRITES {
                client
                    .write_entries("flow-control", [make_entry()], CheckpointSpan::single(10))
                    .await
                    .unwrap();
                let effective_qps = enabled_client_effective_qps(client);
                if effective_qps != initial_qps {
                    return effective_qps;
                }
            }
            panic!("effective QPS did not change after {MAX_WRITES} successful writes");
        })
        .await
        .expect("successful writes took too long to isolate flow-control feedback")
    }

    #[tokio::test]
    async fn disabled_capability_ignores_backfill_policy() {
        let mock = MockBigtableServer::new();
        mock.set_mutate_rows_rate_limit_info(Some(RateLimitInfo {
            period: Some(prost_types::Duration {
                seconds: 1,
                nanos: 0,
            }),
            factor: 0.3,
        }))
        .await;
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client = BigTableClient::new_for_host(
            addr.to_string(),
            "test".to_string(),
            "flow-control",
            false,
        )
        .await
        .unwrap()
        .with_backfill_through(10);
        let entry = tables::make_entry(
            Bytes::from_static(b"flow-control-row"),
            [("col", Bytes::from_static(b"value"))],
            None,
        );

        client
            .write_entries("flow-control", [entry], CheckpointSpan::single(10))
            .await
            .unwrap();

        assert_eq!(
            *client
                .batch_write_flow_control
                .lock()
                .expect("batch write flow-control policy mutex poisoned"),
            BatchWriteFlowControl::Disabled
        );
        assert!(client.flow_controller.is_none());
    }

    #[tokio::test]
    async fn write_entries_awaits_flow_control_admission() {
        const OBSERVED_STARTS: usize = 10;
        const MIN_BATCH_TIME: Duration = Duration::from_millis(900);

        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let make_entry = || {
            tables::make_entry(
                Bytes::from_static(b"flow-control-row"),
                [("col", Bytes::from_static(b"value"))],
                None,
            )
        };
        let client = BigTableClient::new_for_host(
            addr.to_string(),
            "test".to_string(),
            "flow-control",
            true,
        )
        .await
        .unwrap()
        .with_backfill_through(10);

        let batch_started_at = tokio::time::Instant::now();
        let writes = (0..OBSERVED_STARTS).map(|_| {
            let mut client = client.clone();
            let entry = make_entry();
            async move {
                client
                    .write_entries("flow-control", [entry], CheckpointSpan::single(10))
                    .await
            }
        });
        futures::future::try_join_all(writes).await.unwrap();
        assert!(
            batch_started_at.elapsed() >= MIN_BATCH_TIME,
            "flow-controlled batch completed in {:?}",
            batch_started_at.elapsed()
        );
    }

    #[tokio::test]
    async fn checkpoint_policy_selects_server_feedback() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let make_entry = || {
            tables::make_entry(
                Bytes::from_static(b"flow-control-row"),
                [("col", Bytes::from_static(b"value"))],
                None,
            )
        };
        let mut client = BigTableClient::new_for_host(
            addr.to_string(),
            "test".to_string(),
            "flow-control",
            true,
        )
        .await
        .unwrap()
        .with_backfill_through(10);
        let initial_qps = enabled_client_effective_qps(&client);

        mock.set_mutate_rows_rate_limit_info(Some(RateLimitInfo {
            period: Some(prost_types::Duration {
                seconds: 1,
                nanos: 0,
            }),
            factor: 0.3,
        }))
        .await;
        client
            .write_entries("flow-control", [make_entry()], CheckpointSpan::single(11))
            .await
            .unwrap();
        assert_eq!(enabled_client_effective_qps(&client), initial_qps);

        client
            .write_entries("flow-control", [make_entry()], CheckpointSpan::single(10))
            .await
            .unwrap();

        let reduced_qps =
            drive_successful_writes_until_rate_changes(&mut client, make_entry, initial_qps).await;
        assert!(
            reduced_qps < initial_qps,
            "server feedback changed effective QPS from {initial_qps} to {reduced_qps}"
        );

        mock.set_mutate_rows_rate_limit_info(None).await;
        client
            .write_entries("flow-control", [make_entry()], CheckpointSpan::single(10))
            .await
            .unwrap();
        assert_eq!(enabled_client_effective_qps(&client), reduced_qps);
    }

    #[tokio::test]
    async fn set_backfill_through_updates_cloned_clients() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let make_entry = || {
            tables::make_entry(
                Bytes::from_static(b"flow-control-row"),
                [("col", Bytes::from_static(b"value"))],
                None,
            )
        };
        let client = BigTableClient::new_for_host(
            addr.to_string(),
            "test".to_string(),
            "flow-control",
            true,
        )
        .await
        .unwrap()
        .with_backfill_through(100);
        let mut cloned = client.clone();
        let initial_qps = enabled_client_effective_qps(&cloned);

        mock.set_mutate_rows_rate_limit_info(Some(RateLimitInfo {
            period: Some(prost_types::Duration {
                seconds: 1,
                nanos: 0,
            }),
            factor: 0.3,
        }))
        .await;

        // Lowering the cutoff on the original client propagates to clones created before
        // finalization (e.g. Indexer and BitmapCommitter connections).
        client.set_backfill_through(Some(5));
        assert_eq!(
            *cloned
                .batch_write_flow_control
                .lock()
                .expect("batch write flow-control policy mutex poisoned"),
            BatchWriteFlowControl::BackfillThrough(5)
        );
        // Drive writes at checkpoint 10 past the 1s observation window to verify they bypass
        // flow control rather than merely finishing before the window closes.
        let exempt_deadline = tokio::time::Instant::now() + Duration::from_millis(1_100);
        while tokio::time::Instant::now() < exempt_deadline {
            cloned
                .write_entries("flow-control", [make_entry()], CheckpointSpan::single(10))
                .await
                .unwrap();
        }
        assert_eq!(enabled_client_effective_qps(&cloned), initial_qps);

        // Writes at or below the lowered cutoff still use flow control.
        cloned
            .write_entries("flow-control", [make_entry()], CheckpointSpan::single(5))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            cloned
                .write_entries("flow-control", [make_entry()], CheckpointSpan::single(5))
                .await
                .unwrap();
            if enabled_client_effective_qps(&cloned) < initial_qps {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected lowered backfill cutoff to flow-control checkpoint 5"
            );
        }
        let reduced_qps = enabled_client_effective_qps(&cloned);

        // Disabling the cutoff skips flow control even for checkpoint 0.
        client.set_backfill_through(None);
        assert_eq!(
            *cloned
                .batch_write_flow_control
                .lock()
                .expect("batch write flow-control policy mutex poisoned"),
            BatchWriteFlowControl::Disabled
        );
        cloned
            .write_entries("flow-control", [make_entry()], CheckpointSpan::single(0))
            .await
            .unwrap();
        assert_eq!(enabled_client_effective_qps(&cloned), reduced_qps);
    }

    #[tokio::test]
    async fn partial_overload_error_reduces_rate_without_server_feedback() {
        const ROW_KEY: &[u8] = b"overloaded-row";

        let mock = MockBigtableServer::new();
        mock.expect(ExpectedCall {
            row_keys: vec![ROW_KEY],
            failures: HashMap::from([(0, Code::ResourceExhausted as i32)]),
        })
        .await;
        let (addr, _handle) = mock.start().await.unwrap();
        let make_entry = || {
            tables::make_entry(
                Bytes::from_static(ROW_KEY),
                [("col", Bytes::from_static(b"value"))],
                None,
            )
        };
        let mut client = BigTableClient::new_for_host(
            addr.to_string(),
            "test".to_string(),
            "partial-overload",
            true,
        )
        .await
        .unwrap()
        .with_backfill_through(10);
        let initial_qps = enabled_client_effective_qps(&client);

        let error = client
            .write_entries("flow-control", [make_entry()], CheckpointSpan::single(10))
            .await
            .unwrap_err();
        let partial = error.downcast_ref::<PartialWriteError>().unwrap();
        assert_eq!(partial.failed_keys[0].code, Code::ResourceExhausted as i32);

        let reduced_qps =
            drive_successful_writes_until_rate_changes(&mut client, make_entry, initial_qps).await;
        assert!(
            reduced_qps < initial_qps,
            "per-entry overload changed effective QPS from {initial_qps} to {reduced_qps}"
        );
    }

    fn decode_sequence_only(key: Bytes, _cells: Vec<(Bytes, Bytes)>) -> Result<(u64, u64)> {
        let bytes: [u8; 8] = key.as_ref().try_into().context("invalid key")?;
        let sequence = u64::from_be_bytes(bytes);
        Ok((sequence, sequence))
    }

    const TOTAL: &str = "kv_get_stream_poll_wait_ms";
    const PER_KEY: &str = "kv_get_stream_poll_wait_ms_per_key";
    fn histogram(registry: &Registry, name: &str, labels: [&str; 2]) -> (u64, f64) {
        let Some(family) = registry
            .gather()
            .into_iter()
            .find(|family| family.name() == name)
        else {
            return (0, 0.0);
        };
        let Some(metric) = family.get_metric().iter().find(|metric| {
            metric
                .get_label()
                .iter()
                .map(|label| (label.name(), label.value()))
                .eq([("client", labels[0]), ("table", labels[1])])
        }) else {
            return (0, 0.0);
        };
        let histogram = metric.get_histogram();
        (histogram.get_sample_count(), histogram.get_sample_sum())
    }
    fn counts(registry: &Registry, labels: [&str; 2]) -> [u64; 2] {
        [TOTAL, PER_KEY].map(|name| histogram(registry, name, labels).0)
    }
    type Metrics = Arc<KvMetrics>;
    fn wrap(metrics: &Metrics, table: &str, inner: MultiGetRowStream) -> MultiGetStreamPollWait {
        let wait = Duration::from_millis(4);
        let client = "poll-client";
        MultiGetStreamPollWait::new(inner, wait, metrics.clone(), client.into(), table.into(), 2)
    }
    #[test]
    fn active_poll_wait_excludes_idle_and_includes_pending() {
        let first_poll = Instant::now();
        let mut wait = ActivePollWait::new(Duration::from_millis(7));
        wait.finish(first_poll);
        assert_eq!(wait.accumulated_wait, Duration::from_millis(7));
        wait.start(first_poll);
        wait.start(first_poll + Duration::from_millis(3));
        wait.finish(first_poll + Duration::from_millis(8));
        assert_eq!(wait.accumulated_wait, Duration::from_millis(15));
    }
    #[tokio::test]
    async fn multi_get_stream_poll_wait_observes_natural_drain_and_preserves_lazy_order() {
        let registry = Registry::new();
        let metrics = KvMetrics::new(&registry);
        let polls = Arc::new(AtomicUsize::new(0));
        let poll_count = polls.clone();
        let mut rows = [row(7), row(3)].into_iter();
        let inner = stream::poll_fn(move |_| {
            poll_count.fetch_add(1, Ordering::SeqCst);
            std::task::Poll::Ready(rows.next())
        })
        .boxed();
        let labels = ["poll-client", "natural-drain"];
        let mut drained = wrap(&metrics, labels[1], inner);
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        for (sequence, expected_polls) in [(7, 1), (3, 2)] {
            assert_eq!(
                drained.next().await.unwrap().unwrap().0,
                row(sequence).unwrap().0
            );
            assert_eq!(polls.load(Ordering::SeqCst), expected_polls);
            assert_eq!(counts(&registry, labels), [0; 2]);
        }
        assert!(drained.next().await.is_none());
        assert_eq!(polls.load(Ordering::SeqCst), 3);
        let sums = [TOTAL, PER_KEY].map(|name| {
            let (count, sum) = histogram(&registry, name, labels);
            assert_eq!(count, 1);
            sum
        });
        assert!(sums[0] >= 4.0);
        assert_eq!(sums[1], sums[0] / 2.0);
    }
    #[tokio::test]
    async fn multi_get_stream_poll_wait_ignores_drop_and_error() {
        let registry = Registry::new();
        let metrics = KvMetrics::new(&registry);
        let mut dropped = wrap(&metrics, "dropped", stream::iter([row(1), row(2)]).boxed());
        assert_eq!(dropped.next().await.unwrap().unwrap().0, row(1).unwrap().0);
        drop(dropped);
        let inner = stream::iter([row(3), Err(anyhow::anyhow!("injected stream error"))]).boxed();
        let mut errored = wrap(&metrics, "errored", inner);
        assert_eq!(errored.next().await.unwrap().unwrap().0, row(3).unwrap().0);
        let error = errored.next().await.unwrap().unwrap_err();
        assert_eq!(error.to_string(), "injected stream error");
        assert!(errored.next().await.is_none());
        for table in ["dropped", "errored"] {
            assert_eq!(counts(&registry, ["poll-client", table]), [0; 2]);
        }
    }
    #[tokio::test]
    async fn multi_get_stream_empty_keys_issue_no_read_or_observation() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let registry = Registry::new();
        let host = addr.to_string();
        let name = "empty-client";
        let mut client = BigTableClient::new_for_host(host, "test".into(), name, false)
            .await
            .unwrap();
        client.metrics = Some(KvMetrics::new(&registry));
        let mut rows = client
            .multi_get_stream("empty-table", Vec::new(), None)
            .await
            .unwrap();
        assert!(rows.next().await.is_none());
        assert!(mock.read_rows_calls().await.is_empty());
        assert_eq!(counts(&registry, [name, "empty-table"]), [0; 2]);
    }

    #[tokio::test]
    async fn get_package_latest_bounds_by_publish_checkpoint() {
        use crate::testing::{
            BigTableEmulator, INSTANCE_ID, create_tables, require_bigtable_emulator,
        };

        require_bigtable_emulator();
        let emulator = tokio::task::spawn_blocking(BigTableEmulator::start)
            .await
            .unwrap()
            .unwrap();
        create_tables(emulator.host(), INSTANCE_ID).await.unwrap();
        let mut client = BigTableClient::new_local(emulator.host().to_string(), INSTANCE_ID.into())
            .await
            .unwrap();

        // Publish and upgrade 60 versions (just 0.0038% of all packages exceed 50 upgrades on
        // mainnet) at increments of 10 checkpoints.
        let original = ObjectID::from_single_byte(0xAA);
        let storage_id = |version: u64| ObjectID::from_single_byte(version as u8);
        let entries: Vec<_> = (1..=60u64)
            .map(|version| {
                tables::make_entry(
                    Bytes::from(tables::packages::encode_key(original.as_ref(), version)),
                    tables::packages::encode(version * 10, storage_id(version).as_ref(), false),
                    None,
                )
            })
            .collect();
        let mut written_checkpoints = CheckpointSpan::single(10);
        written_checkpoints.include(600);
        client
            .write_entries(tables::packages::NAME, entries, written_checkpoints)
            .await
            .unwrap();

        // Unbounded resolves the newest version.
        let latest = client
            .get_package_latest(original, u64::MAX)
            .await
            .unwrap()
            .expect("latest version");
        assert_eq!(latest.package_version, 60);
        assert_eq!(latest.package_id, storage_id(60).to_vec());

        // The bound includes a version published exactly at it, and a bound
        // between two publishes resolves the earlier one.
        let at_publish = client
            .get_package_latest(original, 190)
            .await
            .unwrap()
            .expect("version at bound");
        assert_eq!(at_publish.package_version, 19);
        let between = client
            .get_package_latest(original, 195)
            .await
            .unwrap()
            .expect("version below bound");
        assert_eq!(between.package_version, 19);

        // Retrieve oldest package version.
        let oldest = client
            .get_package_latest(original, 10)
            .await
            .unwrap()
            .expect("first version");
        assert_eq!(oldest.package_version, 1);

        // A bound before the first publish resolves nothing.
        assert!(
            client
                .get_package_latest(original, 9)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn dense_scan_validator_accepts_ascending_rows() {
        let rows = stream::iter([row(3), row(4), row(5)]);
        let got = validate_dense_scan(
            rows,
            3..6,
            ScanDirection::Ascending,
            10,
            decode_sequence_only,
            "test",
        )
        .try_collect::<Vec<_>>()
        .await
        .expect("dense scan");
        assert_eq!(got, vec![3, 4, 5]);
    }

    #[tokio::test]
    async fn dense_scan_validator_accepts_descending_rows() {
        let rows = stream::iter([row(5), row(4), row(3)]);
        let got = validate_dense_scan(
            rows,
            3..6,
            ScanDirection::Descending,
            10,
            decode_sequence_only,
            "test",
        )
        .try_collect::<Vec<_>>()
        .await
        .expect("dense scan");
        assert_eq!(got, vec![5, 4, 3]);
    }

    #[tokio::test]
    async fn dense_scan_validator_rejects_gaps_before_limit() {
        let rows = stream::iter([row(3), row(5)]);
        let err = validate_dense_scan(
            rows,
            3..6,
            ScanDirection::Ascending,
            10,
            decode_sequence_only,
            "test",
        )
        .try_collect::<Vec<_>>()
        .await
        .expect_err("gap should fail");
        assert!(err.to_string().contains("expected dense row 4"));
    }

    #[tokio::test]
    async fn dense_scan_validator_allows_limit_truncated_tail() {
        let rows = stream::iter([row(3), row(4)]);
        let got = validate_dense_scan(
            rows,
            3..10,
            ScanDirection::Ascending,
            2,
            decode_sequence_only,
            "test",
        )
        .try_collect::<Vec<_>>()
        .await
        .expect("rows_limit can stop before range end");
        assert_eq!(got, vec![3, 4]);
    }

    /// Build `n` deterministic, unique transaction digests.
    fn tx_digest(i: u64) -> TransactionDigest {
        let mut bytes = [0u8; 32];
        bytes[24..32].copy_from_slice(&i.to_be_bytes());
        TransactionDigest::new(bytes)
    }

    /// Insert a minimal transaction row so `tables::transactions::decode`
    /// succeeds for `digest`.
    async fn insert_tx_row(
        mock: &crate::bigtable::mock_server::MockBigtableServer,
        digest: &TransactionDigest,
    ) {
        mock.insert_row(
            tables::transactions::NAME,
            tables::transactions::encode_key(digest),
            [
                (
                    tables::transactions::col::CHECKPOINT_NUMBER,
                    Bytes::from(bcs::to_bytes(&0u64).unwrap()),
                ),
                (
                    tables::transactions::col::TIMESTAMP,
                    Bytes::from(bcs::to_bytes(&0u64).unwrap()),
                ),
            ],
        )
        .await;
    }

    /// Recorded `ReadRows` calls scoped to the transactions table.
    async fn tx_read_calls(
        mock: &crate::bigtable::mock_server::MockBigtableServer,
    ) -> Vec<crate::bigtable::mock_server::ReadRowsCall> {
        mock.read_rows_calls()
            .await
            .into_iter()
            .filter(|c| c.table == tables::transactions::NAME)
            .collect()
    }

    #[tokio::test]
    async fn get_transactions_stream_splits_digest_batches_at_max() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        let n = MAX_TX_DIGESTS_PER_REQUEST + 1;
        let digests: Vec<_> = (0..n as u64).map(tx_digest).collect();
        for d in &digests {
            insert_tx_row(&mock, d).await;
        }

        let stream = client
            .get_transactions_stream(digests.clone(), None)
            .await
            .unwrap();
        let got: Vec<_> = stream.try_collect().await.unwrap();
        let got_digests: std::collections::HashSet<_> = got.iter().map(|(d, _)| *d).collect();
        assert_eq!(got_digests.len(), n, "all digests returned");
        for d in &digests {
            assert!(got_digests.contains(d), "missing digest {d}");
        }

        let calls = tx_read_calls(&mock).await;
        let lens: Vec<usize> = calls.iter().map(|c| c.row_keys.len()).collect();
        assert_eq!(
            lens,
            vec![MAX_TX_DIGESTS_PER_REQUEST, 1],
            "digest batches split at the cap"
        );
    }

    #[tokio::test]
    async fn get_transactions_stream_empty_digest_list_issues_no_read() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        let stream = client
            .get_transactions_stream(Vec::new(), None)
            .await
            .unwrap();
        let got: Vec<_> = stream.try_collect().await.unwrap();
        assert!(got.is_empty(), "empty digest list yields no rows");
        assert!(
            tx_read_calls(&mock).await.is_empty(),
            "empty digest list must not issue a transactions ReadRows"
        );
    }

    #[tokio::test]
    async fn get_package_versions_past_200_versions() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        let original_id = sui_types::base_types::ObjectID::random();
        let total_versions = 250u64;

        for v in 1..=total_versions {
            let row_key = tables::packages::encode_key(original_id.as_ref(), v);
            let cells = tables::packages::encode(100, original_id.as_ref(), false);
            mock.insert_row(tables::packages::NAME, row_key, cells.into_iter())
                .await;
        }

        let versions = client
            .get_package_versions(original_id, u64::MAX, 0..u64::MAX, 250, false)
            .await
            .unwrap();
        assert_eq!(versions.len(), 250);
        let version_numbers: Vec<u64> = versions.iter().map(|p| p.package_version).collect();
        assert_eq!(version_numbers, (1..=250).collect::<Vec<_>>());

        // Resuming after version 150 with a limit of 100 returns versions 151..=250.
        // An ascending scan passes a prefix of the lineage's rows, so the server-side cap makes
        // the scan stop at exactly `limit` rows, with or without a checkpoint bound.
        let rows = client
            .get_package_versions(original_id, u64::MAX, 0..u64::MAX, 100, false)
            .await
            .unwrap();
        assert_eq!(rows.len(), 100);
        let packages_calls = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|c| c.table == tables::packages::NAME)
            .collect::<Vec<_>>();
        assert_eq!(packages_calls.last().unwrap().row_keys.len(), 100);

        // A bound every row satisfies (cp 100 <= 100) still lets the server cap the scan.
        let rows = client
            .get_package_versions(original_id, 100, 0..u64::MAX, 100, false)
            .await
            .unwrap();
        assert_eq!(rows.len(), 100);
        let packages_calls = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|c| c.table == tables::packages::NAME)
            .collect::<Vec<_>>();
        assert_eq!(packages_calls.last().unwrap().row_keys.len(), 100);
        let next_page = client
            .get_package_versions(original_id, u64::MAX, 151..u64::MAX, 100, false)
            .await
            .unwrap();
        assert_eq!(next_page.len(), 100);
        let next_version_numbers: Vec<u64> = next_page.iter().map(|p| p.package_version).collect();
        assert_eq!(next_version_numbers, (151..=250).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn get_package_versions_bounds_by_publish_checkpoint() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        // Versions 1..=5 published at checkpoints 10, 20, 30, 40, 50.
        let original_id = sui_types::base_types::ObjectID::random();
        for v in 1..=5u64 {
            let row_key = tables::packages::encode_key(original_id.as_ref(), v);
            let cells = tables::packages::encode(v * 10, original_id.as_ref(), false);
            mock.insert_row(tables::packages::NAME, row_key, cells.into_iter())
                .await;
        }

        let mut versions = async |cp_bound, start_version, limit, descending| -> Vec<u64> {
            client
                .get_package_versions(
                    original_id,
                    cp_bound,
                    start_version..u64::MAX,
                    limit,
                    descending,
                )
                .await
                .unwrap()
                .into_iter()
                .map(|p| p.package_version)
                .collect()
        };

        // Ascending scans stop at the first version published after the bound.
        assert_eq!(versions(35, 0, 10, false).await, vec![1, 2, 3]);
        assert_eq!(versions(30, 0, 10, false).await, vec![1, 2, 3]);
        assert_eq!(versions(35, 2, 10, false).await, vec![2, 3]);
        assert_eq!(versions(35, 0, 2, false).await, vec![1, 2]);
        // With rows above the bound present, the server still caps the ascending scan at `limit`.
        let packages_calls = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|c| c.table == tables::packages::NAME)
            .collect::<Vec<_>>();
        assert_eq!(packages_calls.last().unwrap().row_keys.len(), 2);
        assert_eq!(versions(9, 0, 10, false).await, Vec::<u64>::new());

        // Descending scans skip the versions published after the bound. The server drops them
        // and caps the scan at `limit`, so it reads only the rows returned.
        assert_eq!(versions(35, 0, 2, true).await, vec![3, 2]);
        let packages_calls = mock
            .read_rows_calls()
            .await
            .into_iter()
            .filter(|c| c.table == tables::packages::NAME)
            .collect::<Vec<_>>();
        assert_eq!(packages_calls.last().unwrap().row_keys.len(), 2);
        assert_eq!(versions(9, 0, 10, true).await, Vec::<u64>::new());
    }

    #[tokio::test]
    async fn get_package_latest_past_50_versions() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        let original_id = sui_types::base_types::ObjectID::random();
        // Insert 70 versions: versions 1..=10 at cp 10, versions 11..=70 at cp 20..=79
        for v in 1..=70u64 {
            let cp = if v <= 10 { 10 } else { 10 + v };
            let row_key = tables::packages::encode_key(original_id.as_ref(), v);
            let cells = tables::packages::encode(cp, original_id.as_ref(), false);
            mock.insert_row(tables::packages::NAME, row_key, cells)
                .await;
        }

        // With cp_bound = 10 the newest 60 versions are all above the bound; the reversed scan
        // streams past them and returns version 10.
        let pkg = client
            .get_package_latest(original_id, 10)
            .await
            .unwrap()
            .expect("should find version 10");
        assert_eq!(pkg.package_version, 10);
        assert_eq!(pkg.cp_sequence_number, 10);

        // With cp_bound = u64::MAX, finds latest version 70.
        let latest = client
            .get_package_latest(original_id, u64::MAX)
            .await
            .unwrap()
            .expect("should find version 70");
        assert_eq!(latest.package_version, 70);
    }

    /// Tombstones are filtered out by the server, so they never take a slot in a page, in either
    /// direction, and the version-bounded point read stops at them.
    #[tokio::test]
    async fn object_version_reads_skip_or_stop_at_tombstones() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        // Versions 1, 2, 4 and 6 are live; the object is wrapped at 3 and deleted at 5.
        let id = ObjectID::random();
        let other = ObjectID::from_bytes([0xff; 32]).unwrap();
        let v = SequenceNumber::from_u64;
        for (object_id, version) in [(id, 1), (id, 2), (id, 4), (id, 6), (other, 1)] {
            let object = Object::with_id_owner_version_for_testing(
                object_id,
                v(version),
                sui_types::object::Owner::AddressOwner(Default::default()),
            );
            let key = tables::objects::encode_key(&ObjectKey(object_id, v(version)));
            mock.insert_row(
                tables::objects::NAME,
                key,
                tables::objects::encode(&object).unwrap(),
            )
            .await;
        }
        for (version, status) in [(3, ObjectStatus::Wrapped), (5, ObjectStatus::Deleted)] {
            let key = tables::objects::encode_key(&ObjectKey(id, v(version)));
            let cells =
                tables::objects::encode_tombstone(status, &TransactionDigest::random()).unwrap();
            mock.insert_row(tables::objects::NAME, key, cells).await;
        }

        let mut page = async |versions: RangeInclusive<u64>, limit, descending| {
            mock.clear_read_rows_calls().await;
            let objects = client
                .get_live_object_versions(
                    id,
                    v(*versions.start())..=v(*versions.end()),
                    limit,
                    descending,
                )
                .await
                .unwrap();
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].row_keys.len(), objects.len(), "rows sent");
            objects
                .into_iter()
                .map(|o| {
                    assert_eq!(o.id(), id);
                    o.version().value()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(page(0..=u64::MAX, 2, false).await, vec![1, 2]);
        assert_eq!(page(3..=u64::MAX, 2, false).await, vec![4, 6]);
        assert_eq!(page(0..=u64::MAX, 2, true).await, vec![6, 4]);
        assert_eq!(page(0..=3, 2, true).await, vec![2, 1]);
        assert_eq!(page(0..=u64::MAX, 10, true).await, vec![6, 4, 2, 1]);
        assert_eq!(page(5..=5, 10, false).await, Vec::<u64>::new());

        // Point reads at or below each version: the tombstones at 3 and 5 hide the object.
        for (version, expected) in [
            (0, None),
            (1, Some(1)),
            (2, Some(2)),
            (3, None),
            (4, Some(4)),
            (5, None),
            (6, Some(6)),
            (u64::MAX, Some(6)),
        ] {
            let found = client
                .get_object_lt_or_eq_version(id, v(version))
                .await
                .unwrap()
                .map(|o| o.version().value());
            assert_eq!(found, expected, "at version {version}");
        }
    }

    /// Reads of every version list tombstones alongside live versions, each taking a slot in a
    /// page, in either direction, with the removing transaction when the tombstone has one. The
    /// read without contents returns the same versions and tombstones, emptying live objects'
    /// values alone.
    #[tokio::test]
    async fn object_version_reads_list_tombstones() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        // Live at 1, 2 and 4, wrapped at 3 by a tombstone without its transaction, and deleted at
        // 5 by one with it; a neighbouring object at 1.
        let id = ObjectID::from_single_byte(0x42);
        let other = ObjectID::from_single_byte(0x43);
        let v = SequenceNumber::from_u64;
        let deletion = TransactionDigest::random();
        let tombstone = |status, transaction| {
            Some(ObjectTombstone {
                status,
                transaction,
            })
        };
        let history = [
            (1, None),
            (2, None),
            (3, tombstone(ObjectStatus::Wrapped, None)),
            (4, None),
            (5, tombstone(ObjectStatus::Deleted, Some(deletion))),
        ];
        let rows = history
            .iter()
            .map(|&(version, removed)| (id, version, removed));
        for (object_id, version, removed) in rows.chain([(other, 1, None)]) {
            let key = tables::objects::encode_key(&ObjectKey(object_id, v(version)));
            let cells: Vec<(&str, Bytes)> = match removed {
                None => {
                    let object = Object::with_id_owner_version_for_testing(
                        object_id,
                        v(version),
                        sui_types::object::Owner::AddressOwner(Default::default()),
                    );
                    tables::objects::encode(&object).unwrap().into()
                }
                Some(ObjectTombstone {
                    status,
                    transaction,
                }) => {
                    // The status cell alone, so `transaction: None` writes a tombstone without `t`.
                    let mut cells = vec![(
                        tables::objects::col::STATUS,
                        Bytes::copy_from_slice(&[status.to_byte()]),
                    )];
                    cells.extend(transaction.map(|digest| {
                        (
                            tables::objects::col::TRANSACTION,
                            Bytes::copy_from_slice(digest.inner()),
                        )
                    }));
                    cells
                }
            };
            mock.insert_row(tables::objects::NAME, key, cells).await;
        }

        let mut page = async |versions: RangeInclusive<u64>, limit, descending| {
            let versions = v(*versions.start())..=v(*versions.end());
            mock.clear_read_rows_calls().await;
            let rows: Vec<_> = client
                .object_versions_stream(id, versions.clone(), limit, descending, true)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert!(!calls[0].values_stripped && calls[0].values_stripped_in.is_empty());
            let listed: Vec<(u64, Option<ObjectTombstone>)> = rows
                .into_iter()
                .map(|(version, row)| {
                    let removed = match row {
                        ObjectVersionRow::Live(object) => {
                            let object = object.expect("read with contents");
                            assert_eq!((object.id(), object.version()), (id, version));
                            None
                        }
                        ObjectVersionRow::Tombstone(tombstone) => Some(tombstone),
                    };
                    (version.value(), removed)
                })
                .collect();

            mock.clear_read_rows_calls().await;
            let without_contents: Vec<_> = client
                .object_versions_stream(id, versions, limit, descending, false)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1);
            assert!(!calls[0].values_stripped);
            assert_eq!(
                calls[0].values_stripped_in,
                [Bytes::from_static(tables::objects::col::OBJECT.as_bytes())],
            );
            let without_contents: Vec<(u64, Option<ObjectTombstone>)> = without_contents
                .into_iter()
                .map(|(version, row)| {
                    let removed = match row {
                        ObjectVersionRow::Live(object) => {
                            assert_eq!(object, None, "read without contents");
                            None
                        }
                        ObjectVersionRow::Tombstone(tombstone) => Some(tombstone),
                    };
                    (version.value(), removed)
                })
                .collect();
            assert_eq!(without_contents, listed, "read without contents");
            listed
        };
        let versions = |page: Vec<(u64, Option<ObjectTombstone>)>| -> Vec<u64> {
            page.into_iter().map(|(version, _)| version).collect()
        };
        assert_eq!(versions(page(0..=u64::MAX, 3, false).await), [1, 2, 3]);
        assert_eq!(versions(page(3..=u64::MAX, 2, false).await), [3, 4]);
        assert_eq!(versions(page(0..=u64::MAX, 2, true).await), [5, 4]);
        assert_eq!(versions(page(0..=3, 10, true).await), [3, 2, 1]);
        assert!(page(6..=u64::MAX, 10, false).await.is_empty());
        assert_eq!(page(0..=u64::MAX, 10, false).await, history);
    }

    /// Listings of an object's `objects_v2` rows return its live versions and tombstones in the
    /// range, up to the limit, in either direction, and never a neighbouring object's row. Each is
    /// one scan of the range from its newest version to its oldest, forward for a descending
    /// listing and reversed for an ascending one. Without contents, live rows come back without
    /// their object and tombstones whole. An empty range or a zero limit sends no request.
    #[tokio::test]
    async fn object_versions_v2_listings_scan_newest_first_rows() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        // Live at 1, 2 and 4, wrapped at 3, and deleted at 5.
        let id = ObjectID::from_single_byte(0x42);
        let v = SequenceNumber::from_u64;
        let tombstone = |status| ObjectTombstone {
            status,
            transaction: Some(TransactionDigest::random()),
        };
        let history: std::collections::BTreeMap<u64, Option<ObjectTombstone>> = [
            (1, None),
            (2, None),
            (3, Some(tombstone(ObjectStatus::Wrapped))),
            (4, None),
            (5, Some(tombstone(ObjectStatus::Deleted))),
        ]
        .into_iter()
        .collect();
        let cells = |id, version, removed: Option<ObjectTombstone>| match removed {
            None => tables::objects::encode(&Object::with_id_owner_version_for_testing(
                id,
                v(version),
                sui_types::object::Owner::AddressOwner(Default::default()),
            ))
            .unwrap()
            .to_vec(),
            Some(ObjectTombstone {
                status,
                transaction,
            }) => tables::objects::encode_tombstone(status, &transaction.unwrap())
                .unwrap()
                .to_vec(),
        };
        let key =
            |id, version| Bytes::from(tables::objects_v2::encode_key(&ObjectKey(id, v(version))));
        for (&version, &removed) in &history {
            mock.insert_row(
                tables::objects_v2::NAME,
                key(id, version),
                cells(id, version, removed),
            )
            .await;
        }
        // Rows at the first and last versions of the objects on both sides of `id`, so a scan
        // that ran past `id`'s rows in either direction would find one.
        for neighbour in [0x41, 0x43].map(ObjectID::from_single_byte) {
            for version in [0, u64::MAX] {
                let removed = Some(tombstone(ObjectStatus::Deleted));
                mock.insert_row(
                    tables::objects_v2::NAME,
                    key(neighbour, version),
                    cells(neighbour, version, removed),
                )
                .await;
            }
        }

        let bounds = (0..=6).chain([u64::MAX]);
        for start in bounds.clone() {
            for end in bounds.clone().filter(|end| *end >= start) {
                for limit in [1, 2, 10] {
                    for descending in [false, true] {
                        let mut expected: Vec<_> = history
                            .range(start..=end)
                            .map(|(version, removed)| (*version, *removed))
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
                            mock.clear_read_rows_calls().await;
                            let listed: Vec<(u64, Option<ObjectTombstone>)> = client
                                .object_versions_v2_stream(
                                    id,
                                    v(start)..=v(end),
                                    limit,
                                    descending,
                                    with_contents,
                                )
                                .await
                                .unwrap()
                                .map_ok(|(version, row)| {
                                    let removed = match row {
                                        ObjectVersionRow::Live(object) => {
                                            assert_eq!(
                                                object
                                                    .map(|object| (object.id(), object.version())),
                                                with_contents.then_some((id, version)),
                                            );
                                            None
                                        }
                                        ObjectVersionRow::Tombstone(tombstone) => Some(tombstone),
                                    };
                                    (version.value(), removed)
                                })
                                .try_collect()
                                .await
                                .unwrap();
                            assert_eq!(listed, expected, "{context}");

                            let calls = mock.read_rows_calls().await;
                            assert_eq!(calls.len(), 1, "{context}: {calls:?}");
                            let call = &calls[0];
                            assert_eq!(call.table, tables::objects_v2::NAME);
                            assert_eq!(call.reversed, !descending, "{context}");
                            assert_eq!(call.rows_limit, limit as i64);
                            assert_eq!(
                                call.row_ranges,
                                vec![RowRange {
                                    start_key: Some(StartKey::StartKeyClosed(key(id, end))),
                                    end_key: Some(EndKey::EndKeyClosed(key(id, start))),
                                }],
                                "{context}",
                            );
                            assert_eq!(call.timestamp_range_micros, None);
                            assert!(!call.values_stripped);
                            let stripped: &[Bytes] = if with_contents {
                                &[]
                            } else {
                                &[Bytes::from_static(tables::objects::col::OBJECT.as_bytes())]
                            };
                            assert_eq!(call.values_stripped_in, stripped, "{context}");
                        }
                    }
                }
            }
        }

        mock.clear_read_rows_calls().await;
        for (versions, limit) in [(v(5)..=v(4), 10), (v(0)..=v(u64::MAX), 0)] {
            let rows: Vec<_> = client
                .object_versions_v2_stream(id, versions, limit, false, true)
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            assert!(rows.is_empty());
        }
        assert!(mock.read_rows_calls().await.is_empty());
    }

    /// The state at checkpoint `C` is the first index row from `(id, C)` to `(id, 0)`, read in one
    /// forward request with `rows_limit` 1, and never a neighbouring object's row.
    #[tokio::test]
    async fn object_version_at_checkpoint_is_one_forward_row() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        let index = tables::object_versions_by_checkpoint::NAME;
        let id = ObjectID::from_single_byte(0x42);
        let neighbours = [
            ObjectID::from_single_byte(0x41),
            ObjectID::from_single_byte(0x43),
        ];
        let changes = [
            (2, (3, ObjectStatus::Live)),
            (5, (7, ObjectStatus::Wrapped)),
            (9, (8, ObjectStatus::Live)),
        ];
        let insert = async |id: ObjectID, checkpoint: u64, version: u64, status| {
            mock.insert_row(
                index,
                tables::object_versions_by_checkpoint::encode_key(&id, checkpoint),
                tables::object_versions_by_checkpoint::encode(
                    SequenceNumber::from_u64(version),
                    status,
                ),
            )
            .await;
        };
        for (checkpoint, (version, status)) in changes {
            insert(id, checkpoint, version, status).await;
        }
        // Rows at the first and last checkpoints on both sides of `id`, so a read that ran past
        // `id`'s rows in either direction would find one.
        for neighbour in neighbours {
            for checkpoint in [0, 1, u64::MAX] {
                insert(neighbour, checkpoint, 1, ObjectStatus::Live).await;
            }
        }
        mock.clear_read_rows_calls().await;

        let model: std::collections::BTreeMap<u64, (u64, ObjectStatus)> =
            changes.into_iter().collect();
        for checkpoint in (0..=12).chain([u64::MAX - 1, u64::MAX]) {
            let found = client
                .get_object_version_at_checkpoint(id, checkpoint)
                .await
                .unwrap()
                .map(|(version, status)| (version.value(), status));
            let expected = model
                .range(..=checkpoint)
                .next_back()
                .map(|(_, state)| *state);
            assert_eq!(found, expected, "at checkpoint {checkpoint}");

            let calls = mock.read_rows_calls().await;
            mock.clear_read_rows_calls().await;
            assert_eq!(calls.len(), 1, "one ReadRows per lookup: {calls:?}");
            let call = &calls[0];
            assert_eq!(call.table, index);
            assert!(!call.reversed, "at checkpoint {checkpoint}");
            assert_eq!(call.rows_limit, 1);
            let key = |checkpoint| {
                Bytes::from(tables::object_versions_by_checkpoint::encode_key(
                    &id, checkpoint,
                ))
            };
            assert_eq!(
                call.row_ranges,
                vec![RowRange {
                    start_key: Some(StartKey::StartKeyClosed(key(checkpoint))),
                    end_key: Some(EndKey::EndKeyClosed(key(0))),
                }],
            );
        }
    }

    /// A multi-get of object rows returns every stored row, live or removed: with contents, the
    /// object or the tombstone; without them, a live row without its object, read with only the
    /// object column's value stripped, and a tombstone whole. A key with no row yields nothing.
    /// An object deleted or wrapped at its newest version has no latest object, even though older
    /// live versions remain.
    #[tokio::test]
    async fn object_rows_keep_tombstones_with_or_without_contents() {
        let mock = MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        // `wrapped` is live at 1 and wrapped at 2. `deleted` is live at 1, wrapped at 2,
        // unwrapped at 3 and deleted at 4. `live` is live at 1 and 2.
        let v = SequenceNumber::from_u64;
        let wrapped = ObjectID::from_single_byte(1);
        let deleted = ObjectID::from_single_byte(2);
        let live = ObjectID::from_single_byte(3);
        let tombstone = |status| ObjectTombstone {
            status,
            transaction: Some(TransactionDigest::random()),
        };
        let rows = [
            (wrapped, 1, None),
            (wrapped, 2, Some(tombstone(ObjectStatus::Wrapped))),
            (deleted, 1, None),
            (deleted, 2, Some(tombstone(ObjectStatus::Wrapped))),
            (deleted, 3, None),
            (deleted, 4, Some(tombstone(ObjectStatus::Deleted))),
            (live, 1, None),
            (live, 2, None),
        ];
        for (id, version, removed) in rows {
            let cells = match removed {
                None => tables::objects::encode(&Object::with_id_owner_version_for_testing(
                    id,
                    v(version),
                    sui_types::object::Owner::AddressOwner(Default::default()),
                ))
                .unwrap()
                .to_vec(),
                Some(ObjectTombstone {
                    status,
                    transaction,
                }) => tables::objects::encode_tombstone(status, &transaction.unwrap())
                    .unwrap()
                    .to_vec(),
            };
            let key = tables::objects::encode_key(&ObjectKey(id, v(version)));
            mock.insert_row(tables::objects::NAME, key, cells).await;
        }

        for (id, expected) in [(wrapped, None), (deleted, None), (live, Some(v(2)))] {
            let latest = client.get_latest_object(&id).await.unwrap();
            assert_eq!(latest.map(|o| o.version()), expected, "latest object {id}");
        }

        // Every stored row, plus a version that was never written.
        let mut keys: Vec<_> = rows
            .iter()
            .map(|&(id, version, _)| ObjectKey(id, v(version)))
            .collect();
        keys.push(ObjectKey(deleted, v(5)));
        let mut expected: Vec<_> = rows
            .iter()
            .map(|&(id, version, removed)| (ObjectKey(id, v(version)), removed))
            .collect();
        expected.sort_by_key(|(key, _)| *key);
        for with_contents in [true, false] {
            mock.clear_read_rows_calls().await;
            let mut read: Vec<(ObjectKey, Option<ObjectTombstone>)> = client
                .get_object_rows_stream(keys.clone(), with_contents)
                .await
                .unwrap()
                .map_ok(|(key, row)| {
                    let removed = match row {
                        ObjectVersionRow::Live(object) => {
                            assert_eq!(
                                object.map(|object| ObjectKey(object.id(), object.version())),
                                with_contents.then_some(key),
                                "{key:?} with contents {with_contents}",
                            );
                            None
                        }
                        ObjectVersionRow::Tombstone(tombstone) => Some(tombstone),
                    };
                    (key, removed)
                })
                .try_collect()
                .await
                .unwrap();
            read.sort_by_key(|(key, _)| *key);
            assert_eq!(read, expected, "with contents {with_contents}");
            let calls = mock.read_rows_calls().await;
            assert_eq!(calls.len(), 1, "one ReadRows: {calls:?}");
            assert!(!calls[0].values_stripped);
            let stripped: &[Bytes] = if with_contents {
                &[]
            } else {
                &[Bytes::from_static(tables::objects::col::OBJECT.as_bytes())]
            };
            assert_eq!(calls[0].values_stripped_in, stripped);
        }
    }

    #[tokio::test]
    async fn get_packages_by_checkpoint_range_lists_key_range_in_order() {
        use std::ops::Bound::{Excluded, Included, Unbounded};

        async fn list(
            client: &mut BigTableClient,
            lower: Bound<PackagePublishKey>,
            upper: Bound<PackagePublishKey>,
            limit: usize,
            descending: bool,
        ) -> Result<Vec<ObjectID>> {
            client
                .get_packages_by_checkpoint_range(lower, upper, limit, descending)
                .await?
                .into_iter()
                .map(|package| Ok(ObjectID::from_bytes(&package.original_id)?))
                .collect()
        }

        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _handle) = mock.start().await.unwrap();
        // The mock emits row_keys lookups in reverse request order, so this test fails unless
        // get_packages_by_checkpoint_range restores key order itself.
        mock.set_read_rows_response_order(
            crate::bigtable::mock_server::ReadRowsResponseOrder::ReverseRequestOrder,
        )
        .await;
        let mut client =
            BigTableClient::new_for_host(addr.to_string(), "test".to_string(), "test", false)
                .await
                .unwrap();

        // Create 3 packages whose lexicographical original_id order is different
        // from their checkpoint publication order.
        let id_a = ObjectID::from_bytes([0x10; 32]).unwrap();
        let id_b = ObjectID::from_bytes([0x20; 32]).unwrap();
        let id_c = ObjectID::from_bytes([0x30; 32]).unwrap();

        // Publish order: cp 5 -> id_b, cp 6 -> id_a, cp 7 -> id_c
        let pubs = [(5u64, id_b, 1u64), (6u64, id_a, 1u64), (7u64, id_c, 1u64)];
        for (cp, orig_id, v) in pubs {
            let cp_key = tables::packages_by_checkpoint::encode_key(cp, orig_id.as_ref(), v);
            let cp_cells = tables::packages_by_checkpoint::encode();
            mock.insert_row(tables::packages_by_checkpoint::NAME, cp_key, cp_cells)
                .await;

            let pkg_key = tables::packages::encode_key(orig_id.as_ref(), v);
            let pkg_cells = tables::packages::encode(cp, orig_id.as_ref(), false);
            mock.insert_row(tables::packages::NAME, pkg_key, pkg_cells)
                .await;
        }
        let key = |checkpoint, original_id, version| PackagePublishKey {
            checkpoint,
            original_id,
            version,
        };

        // Checkpoints 5 through 7, from their lowest possible key to their highest, in either
        // direction.
        let (first, last) = (key(5, ObjectID::ZERO, 0), key(7, ObjectID::MAX, u64::MAX));
        assert_eq!(
            list(&mut client, Included(first), Included(last), 10, false)
                .await
                .unwrap(),
            vec![id_b, id_a, id_c],
        );
        assert_eq!(
            list(&mut client, Included(first), Included(last), 10, true)
                .await
                .unwrap(),
            vec![id_c, id_a, id_b],
        );

        // Bounds excluding listed keys, as cursors set them, leave those keys out in either
        // direction, and a limit keeps the first versions in the scan direction.
        let (after, before) = (key(5, id_b, 1), key(7, id_c, 1));
        for descending in [false, true] {
            assert_eq!(
                list(
                    &mut client,
                    Excluded(after),
                    Excluded(before),
                    10,
                    descending
                )
                .await
                .unwrap(),
                vec![id_a],
            );
        }
        assert_eq!(
            list(&mut client, Unbounded, Unbounded, 2, true)
                .await
                .unwrap(),
            vec![id_c, id_a],
        );

        // Empty and inverted ranges list nothing.
        for (lower, upper) in [
            (Excluded(after), Included(after)),
            (Included(after), Excluded(after)),
            (Included(before), Included(after)),
        ] {
            assert!(
                list(&mut client, lower, upper, 10, false)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        // A version indexed without its `packages` row fails the read rather than ending the
        // listing early.
        mock.insert_row(
            tables::packages_by_checkpoint::NAME,
            tables::packages_by_checkpoint::encode_key(8, id_a.as_ref(), 2),
            tables::packages_by_checkpoint::encode(),
        )
        .await;
        assert!(
            list(&mut client, Excluded(before), Unbounded, 10, false)
                .await
                .is_err()
        );
    }

    /// `get_checkpoints` and `get_checkpoint_by_digest` return each checkpoint's contents,
    /// with its user signatures, for a row with only `c`, only `cs`, or both.
    #[tokio::test]
    async fn checkpoint_reads_rebuild_contents_from_any_contents_column() {
        use crate::testing::{
            ContentsColumns, checkpoints_with_user_signatures, insert_checkpoint_rows_with,
        };

        for contents_columns in [
            ContentsColumns::OnlyC,
            ContentsColumns::OnlyCs,
            ContentsColumns::Both,
        ] {
            let mock = MockBigtableServer::new();
            let (addr, server) = mock.start().await.unwrap();
            let mut client = BigTableClient::new_local(addr.to_string(), "test".to_string())
                .await
                .unwrap();
            let checkpoints = checkpoints_with_user_signatures();
            for checkpoint in &checkpoints {
                insert_checkpoint_rows_with(&mock, checkpoint, contents_columns).await;
                mock.insert_row(
                    tables::checkpoints_by_digest::NAME,
                    tables::checkpoints_by_digest::encode_key(checkpoint.summary.digest()),
                    tables::checkpoints_by_digest::encode(checkpoint.summary.sequence_number),
                )
                .await;
            }
            let expected: Vec<_> = checkpoints
                .iter()
                .map(|checkpoint| Some(checkpoint.contents.clone()))
                .collect();

            let read: Vec<_> = client
                .get_checkpoints(&[0, 1])
                .await
                .unwrap()
                .into_iter()
                .map(|checkpoint| checkpoint.contents)
                .collect();
            assert_eq!(read, expected, "{contents_columns:?}");

            let by_digest = client
                .get_checkpoint_by_digest(*checkpoints[0].summary.digest())
                .await
                .unwrap()
                .expect("checkpoint 0 is indexed by digest");
            assert_eq!(by_digest.contents, expected[0], "{contents_columns:?}");
            server.abort();
        }
    }

    /// A checkpoint whose transactions have no `transactions` rows fails to read instead of
    /// returning contents without their signatures.
    #[tokio::test]
    async fn checkpoint_read_without_transaction_rows_is_an_error() {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.unwrap();
        let mut client = BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .unwrap();
        let [checkpoint, _] = crate::testing::checkpoints_with_user_signatures();
        mock.insert_row(
            tables::checkpoints::NAME,
            tables::checkpoints::encode_key(checkpoint.summary.sequence_number),
            tables::checkpoints::encode(
                checkpoint.summary.data(),
                checkpoint.summary.auth_sig(),
                &checkpoint.contents,
            )
            .unwrap(),
        )
        .await;

        let error = client
            .get_checkpoints(&[checkpoint.summary.sequence_number])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("has no `sg` cell"), "{error:#}");
        server.abort();
    }
}
