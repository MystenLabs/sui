// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

mod bigtable;
pub mod config;
mod durable_progress;
mod handlers;
mod object_status;
mod rate_limiter;
pub mod readiness;
pub mod rpc;
mod store;
pub mod streamed_watermarks;
pub mod tables;
pub mod testing;

use std::ops::Bound;
use std::ops::Range;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::sync::OnceLock;

use anyhow::Result;
use async_trait::async_trait;
use prometheus::Registry;
use serde::Deserialize;
use serde::Serialize;
use sui_futures::service::Service;
use sui_indexer_alt_framework::Indexer;
use sui_indexer_alt_framework::IndexerArgs;
use sui_indexer_alt_framework::ingestion::ArcStreamingClient;
use sui_indexer_alt_framework::ingestion::ClientArgs;
use sui_indexer_alt_framework::ingestion::IngestionConfig as FrameworkIngestionConfig;
use sui_indexer_alt_framework::ingestion::ingestion_client::IngestionClient;
use sui_indexer_alt_framework::ingestion::streaming_client::GrpcStreamingClient;
use sui_indexer_alt_framework::metrics::IngestionMetrics;
use sui_indexer_alt_framework::pipeline::CommitterConfig;
use sui_indexer_alt_framework::pipeline::concurrent::ConcurrentConfig;

pub use crate::bigtable::client::CheckpointSpan;
pub use crate::object_status::ObjectStatus;
use crate::rate_limiter::CompositeRateLimiter;
use crate::rate_limiter::RateLimiter;
use crate::rpc::watermark_service::ObjectVersionUpdates;
use crate::store::BigTableStoreRuntimeBuilder;
use sui_protocol_config::Chain;
use sui_types::balance_change::BalanceChange;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::committee::EpochId;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::digests::CheckpointDigest;
use sui_types::digests::TransactionDigest;
use sui_types::effects::TransactionEffects;
use sui_types::effects::TransactionEvents;
use sui_types::event::Event;
use sui_types::messages_checkpoint::CheckpointContents;
use sui_types::messages_checkpoint::CheckpointSequenceNumber;
use sui_types::messages_checkpoint::CheckpointSummary;
use sui_types::object::Object;
use sui_types::signature::GenericSignature;
use sui_types::storage::ObjectKey;
use sui_types::storage::PackagePublishKey;
use sui_types::transaction::SenderSignedData;
use sui_types::transaction::Transaction;

pub use crate::bigtable::client::BigTableClient;
pub use crate::bigtable::client::ChannelHealthConfig;
pub use crate::bigtable::client::PoolConfig;
pub use crate::bigtable::client::ReadRowsRetryConfig;
pub use crate::bigtable::client::bitmap_query::BigTableBitmapSource;
pub use crate::bigtable::client::bitmap_query::BitmapIndexSpec;
pub use crate::bigtable::proto::bigtable::v2::RowFilter;
pub use crate::durable_progress::DurableProgress;
pub use crate::handlers::BigTableHandler;
pub use crate::handlers::BitmapIndexHandler;
pub use crate::handlers::BitmapIndexProcessor;
pub use crate::handlers::CheckpointsByDigestPipeline;
pub use crate::handlers::CheckpointsPipeline;
pub use crate::handlers::EpochEndPipeline;
pub use crate::handlers::EpochStartPipeline;
pub use crate::handlers::EventBitmapProcessor;
pub use crate::handlers::EventBitmapV2Processor;
pub use crate::handlers::ObjectTombstonesPipeline;
pub use crate::handlers::ObjectVersionsByCheckpointPipeline;
pub use crate::handlers::ObjectsPipeline;
pub use crate::handlers::ObjectsV2Pipeline;
pub use crate::handlers::PackagesByCheckpointPipeline;
pub use crate::handlers::PackagesByIdPipeline;
pub use crate::handlers::PackagesPipeline;
pub use crate::handlers::ProtocolConfigsPipeline;
pub use crate::handlers::ProtocolConfigsV2Pipeline;
pub use crate::handlers::SystemPackagesPipeline;
pub use crate::handlers::TransactionBitmapProcessor;
pub use crate::handlers::TransactionBitmapV2Processor;
pub use crate::handlers::TransactionsPipeline;
pub use crate::handlers::TxSeqDigestPipeline;
pub use crate::store::BigTableConnection;
pub use crate::store::BigTableStore;
pub use crate::tables::BitmapSchema;
pub use config::BigtablePoolLayer;
pub use config::CommitterLayer;
pub use config::ConcurrentLayer;
pub use config::IndexerConfig;
pub use config::IngestionConfig;
pub use config::PipelineLayer;
pub use config::SequentialLayer;
pub use config::default_committer_config;
pub use sui_inverted_index::BitmapLiteral;
pub use sui_inverted_index::BitmapQuery;
pub use sui_inverted_index::BitmapTerm;
pub use sui_inverted_index::ScanDirection;

pub const BITMAP_INDEX_PIPELINE: &str =
    <BitmapIndexHandler<TransactionBitmapProcessor> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const BITMAP_INDEX_V2_PIPELINE: &str =
    <BitmapIndexHandler<TransactionBitmapV2Processor> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const CHECKPOINTS_PIPELINE: &str =
    <BigTableHandler<CheckpointsPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const CHECKPOINTS_BY_DIGEST_PIPELINE: &str =
    <BigTableHandler<CheckpointsByDigestPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const TRANSACTIONS_PIPELINE: &str =
    <BigTableHandler<TransactionsPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const OBJECTS_PIPELINE: &str =
    <BigTableHandler<ObjectsPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const EPOCH_START_PIPELINE: &str =
    <BigTableHandler<EpochStartPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const EPOCH_END_PIPELINE: &str =
    <BigTableHandler<EpochEndPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const PROTOCOL_CONFIGS_PIPELINE: &str =
    <BigTableHandler<ProtocolConfigsPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const PROTOCOL_CONFIGS_V2_PIPELINE: &str =
    <BigTableHandler<ProtocolConfigsV2Pipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const PACKAGES_PIPELINE: &str =
    <BigTableHandler<PackagesPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const PACKAGES_BY_ID_PIPELINE: &str =
    <BigTableHandler<PackagesByIdPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const PACKAGES_BY_CHECKPOINT_PIPELINE: &str =
    <BigTableHandler<PackagesByCheckpointPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const SYSTEM_PACKAGES_PIPELINE: &str =
    <BigTableHandler<SystemPackagesPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const TX_SEQ_DIGEST_PIPELINE: &str =
    <BigTableHandler<TxSeqDigestPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const EVENT_BITMAP_INDEX_PIPELINE: &str =
    <BitmapIndexHandler<EventBitmapProcessor> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const EVENT_BITMAP_INDEX_V2_PIPELINE: &str =
    <BitmapIndexHandler<EventBitmapV2Processor> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE: &str = <BigTableHandler<
    ObjectVersionsByCheckpointPipeline,
> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const OBJECT_TOMBSTONES_PIPELINE: &str =
    <BigTableHandler<ObjectTombstonesPipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;
pub const OBJECTS_V2_PIPELINE: &str =
    <BigTableHandler<ObjectsV2Pipeline> as sui_indexer_alt_framework::pipeline::Processor>::NAME;

/// Pipelines the indexer always registers. Excludes [`ALPHA_PIPELINE_NAMES`].
pub const ALL_PIPELINE_NAMES: [&str; 14] = [
    CHECKPOINTS_PIPELINE,
    CHECKPOINTS_BY_DIGEST_PIPELINE,
    TRANSACTIONS_PIPELINE,
    OBJECTS_PIPELINE,
    EPOCH_START_PIPELINE,
    EPOCH_END_PIPELINE,
    PROTOCOL_CONFIGS_PIPELINE,
    PACKAGES_PIPELINE,
    PACKAGES_BY_ID_PIPELINE,
    PACKAGES_BY_CHECKPOINT_PIPELINE,
    SYSTEM_PACKAGES_PIPELINE,
    TX_SEQ_DIGEST_PIPELINE,
    BITMAP_INDEX_PIPELINE,
    EVENT_BITMAP_INDEX_PIPELINE,
];

/// Pipelines the indexer registers only when they are named in the `alpha_pipelines` argument of
/// [`BigTableIndexer::new`], so deployments do not start writing their tables by default.
pub const ALPHA_PIPELINE_NAMES: [&str; 6] = [
    OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE,
    OBJECT_TOMBSTONES_PIPELINE,
    BITMAP_INDEX_V2_PIPELINE,
    EVENT_BITMAP_INDEX_V2_PIPELINE,
    PROTOCOL_CONFIGS_V2_PIPELINE,
    OBJECTS_V2_PIPELINE,
];

/// The transaction and event bitmap index pipelines that write the tables of `schema`.
pub const fn bitmap_index_pipelines(schema: BitmapSchema) -> [&'static str; 2] {
    match schema {
        BitmapSchema::V1 => [BITMAP_INDEX_PIPELINE, EVENT_BITMAP_INDEX_PIPELINE],
        BitmapSchema::V2 => [BITMAP_INDEX_V2_PIPELINE, EVENT_BITMAP_INDEX_V2_PIPELINE],
    }
}

/// Accepts the name of any pipeline the indexer knows, including alpha pipelines.
pub fn validate_pipeline_name(value: &str) -> Result<&'static str, String> {
    let known_pipelines = || {
        ALL_PIPELINE_NAMES
            .iter()
            .chain(&ALPHA_PIPELINE_NAMES)
            .copied()
    };
    known_pipelines()
        .find(|name| *name == value)
        .ok_or_else(|| {
            format!(
                "unknown pipeline `{value}`; expected one of: {}",
                known_pipelines().collect::<Vec<_>>().join(", ")
            )
        })
}

static WRITE_LEGACY_DATA: OnceLock<bool> = OnceLock::new();

/// Set whether to write legacy data (deprecated combined tx column).
/// Must be called before creating any pipelines. Panics if called more than once.
pub fn set_write_legacy_data(value: bool) {
    WRITE_LEGACY_DATA
        .set(value)
        .expect("write_legacy_data already set");
}

pub fn write_legacy_data() -> bool {
    *WRITE_LEGACY_DATA.get_or_init(|| false)
}

pub struct BigTableIndexer {
    indexer: Indexer<BigTableStore>,
    /// Background tasks owned by the store. Merged into the framework
    /// indexer's Service by [`Self::run`] so bitmap committer tasks are
    /// supervised for panic propagation and coordinated shutdown.
    store_service: Service,
    object_version_updates: Option<ObjectVersionUpdates>,
    /// Watermark row key of every enabled pipeline, as recorded by `init_watermark` during
    /// pipeline registration.
    pipeline_tasks: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CheckpointData {
    pub summary: Option<CheckpointSummary>,
    /// The checkpoint contents with user signatures. A raw row read, such as
    /// [`BigTableClient::get_checkpoints_filtered`], takes them from the `c` column, which only
    /// rows written by older indexer versions have. [`KeyValueStoreReader::get_checkpoints`]
    /// and [`KeyValueStoreReader::get_checkpoint_by_digest`] rebuild them from the row and the
    /// user signatures in the `transactions` table.
    pub contents: Option<CheckpointContents>,
    pub signatures: Option<AuthorityStrongQuorumSignInfo>,
    /// From the `cs` column: the contents without user signatures, which
    /// [`tables::checkpoints::ContentsWithoutSignatures::with_signatures`] rebuilds from the
    /// signatures in each transaction's `transactions` row.
    pub contents_without_signatures: Option<tables::checkpoints::ContentsWithoutSignatures>,
}

impl CheckpointData {
    /// Take the contents without user signatures out of a raw row: the `cs` column, or for a
    /// row without `cs`, the `c` column with its signatures dropped. The indexer writes only
    /// `cs`, but historical rows written before `cs` existed have only `c` and are not
    /// backfilled, so `c` stays a valid source. Leaves both
    /// [`Self::contents_without_signatures`] and [`Self::contents`] empty.
    pub fn take_contents_without_signatures(
        &mut self,
    ) -> Option<tables::checkpoints::ContentsWithoutSignatures> {
        let contents = self.contents.take();
        self.contents_without_signatures.take().or_else(|| {
            contents
                .as_ref()
                .map(tables::checkpoints::ContentsWithoutSignatures::new)
        })
    }
}

#[derive(Clone, Debug)]
pub struct TransactionData {
    pub digest: TransactionDigest,
    pub transaction_data: Option<sui_types::transaction::TransactionData>,
    pub signatures: Option<Vec<GenericSignature>>,
    pub effects: Option<TransactionEffects>,
    pub events: Option<TransactionEvents>,
    pub checkpoint_number: CheckpointSequenceNumber,
    pub timestamp: u64,
    pub balance_changes: Vec<BalanceChange>,
    pub unchanged_loaded_runtime_objects: Vec<ObjectKey>,
}

impl TransactionData {
    /// Reconstruct the full Transaction when both data and signatures are present.
    pub fn transaction(&self) -> Option<Transaction> {
        let data = self.transaction_data.clone()?;
        let sigs = self.signatures.clone().unwrap_or_default();
        Some(Transaction::new(SenderSignedData::new(data, sigs)))
    }
}

/// Partial transaction and events for when we only need transaction content for events
#[derive(Clone, Debug)]
pub struct TransactionEventsData {
    pub events: Vec<Event>,
    pub timestamp_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TxSeqDigestData {
    pub tx_sequence_number: u64,
    pub digest: TransactionDigest,
    pub event_count: u32,
    /// Zero-based position of this transaction within its checkpoint.
    pub tx_offset: u32,
    pub checkpoint_number: CheckpointSequenceNumber,
}

/// A transaction's position in the ledger: its checkpoint and its zero-based
/// offset within that checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxCheckpointPosition {
    pub checkpoint_number: CheckpointSequenceNumber,
    pub tx_offset: u32,
}

/// Epoch data returned by reader methods.
/// All fields are optional to support partial column queries.
#[derive(Clone, Debug, Default)]
pub struct EpochData {
    pub epoch: Option<u64>,
    pub protocol_version: Option<u64>,
    pub start_timestamp_ms: Option<u64>,
    pub start_checkpoint: Option<u64>,
    pub reference_gas_price: Option<u64>,
    pub system_state: Option<sui_types::sui_system_state::SuiSystemState>,
    pub end_timestamp_ms: Option<u64>,
    pub end_checkpoint: Option<u64>,
    pub cp_hi: Option<u64>,
    pub tx_hi: Option<u64>,
    pub safe_mode: Option<bool>,
    pub total_stake: Option<u64>,
    pub storage_fund_balance: Option<u64>,
    pub storage_fund_reinvestment: Option<u64>,
    pub storage_charge: Option<u64>,
    pub storage_rebate: Option<u64>,
    pub stake_subsidy_amount: Option<u64>,
    pub total_gas_fees: Option<u64>,
    pub total_stake_rewards_distributed: Option<u64>,
    pub leftover_storage_fund_inflow: Option<u64>,
    pub epoch_commitments: Option<Vec<u8>>,
}

/// Package metadata returned by reader methods.
/// The actual serialized object is stored in the `objects` table.
#[derive(Clone, Debug)]
pub struct PackageData {
    pub package_id: Vec<u8>,
    pub package_version: u64,
    pub original_id: Vec<u8>,
    pub is_system_package: bool,
    pub cp_sequence_number: u64,
}

/// Protocol config data returned by reader methods.
#[derive(Clone, Debug, Default)]
pub struct ProtocolConfigData {
    /// Lossless view of every protocol-config attribute (scalar and non-scalar) and feature
    /// flag rendered to `prost_types::Value`. Fields unset at this protocol version are
    /// preserved as explicit `NullValue` entries so the keyset is stable across versions.
    pub configs: std::collections::BTreeMap<String, prost_types::Value>,
}

/// Protocol config data returned by [`KeyValueStoreReader::get_protocol_configs_v2`].
#[derive(Clone, Debug, Default)]
pub struct ProtocolConfigV2Data {
    /// Every protocol-config attribute (scalar and non-scalar) rendered to `prost_types::Value`.
    /// Attributes unset at this protocol version are explicit `NullValue` entries, so the keyset
    /// is stable across versions. Holds no feature flags.
    pub attributes: std::collections::BTreeMap<String, prost_types::Value>,
    /// Every feature flag and whether it is enabled at this protocol version.
    pub feature_flags: std::collections::BTreeMap<String, bool>,
}

/// Serializable watermark for per-pipeline tracking in BigTable. BCS-encoded into the `w`
/// column. The `BigTableConnection` write paths keep this column in sync alongside the new
/// per-field schema (see `WatermarkV1`) so existing readers continue to work.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatermarkV0 {
    pub epoch_hi_inclusive: u64,
    pub checkpoint_hi_inclusive: u64,
    pub tx_hi: u64,
    pub timestamp_ms_hi_inclusive: u64,
}

/// New watermark for per-pipeline tracking in BigTable. Written as per-field u64 BE cells,
/// tagged by a schema-version cell `v = 1`.
///
/// `checkpoint_hi_inclusive` is `Option<u64>` so the post-`init_watermark(None)` state ("pipeline
/// initialised but no checkpoint observed yet") can be persisted directly (the `chi` column is
/// absent in that state).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WatermarkV1 {
    pub epoch_hi_inclusive: u64,
    pub checkpoint_hi_inclusive: Option<u64>,
    pub tx_hi: u64,
    pub timestamp_ms_hi_inclusive: u64,
    pub reader_lo: u64,
    pub pruner_hi: u64,
    pub pruner_timestamp_ms: u64,
    /// Bitmap-only replay-floor checkpoint for the active bucket. `None` for
    /// non-bitmap pipelines and rows written before the column existed.
    #[serde(default)]
    pub bucket_start_cp: Option<u64>,
}

impl WatermarkV1 {
    /// The committer watermark this row records, or `None` if readers treat the row as missing:
    /// it has no checkpoint, or its checkpoint is below `reader_lo`.
    pub fn readable(&self) -> Option<sui_indexer_alt_framework_store_traits::CommitterWatermark> {
        let checkpoint_hi_inclusive = self
            .checkpoint_hi_inclusive
            .filter(|checkpoint| *checkpoint >= self.reader_lo)?;
        Some(sui_indexer_alt_framework_store_traits::CommitterWatermark {
            epoch_hi_inclusive: self.epoch_hi_inclusive,
            checkpoint_hi_inclusive,
            tx_hi: self.tx_hi,
            timestamp_ms_hi_inclusive: self.timestamp_ms_hi_inclusive,
        })
    }
}

#[async_trait]
pub trait KeyValueStoreReader {
    /// The live objects among `objects`. Keys with no object at that version, including keys at
    /// which the object was deleted or wrapped, are left out.
    async fn get_objects(&mut self, objects: &[ObjectKey]) -> Result<Vec<Object>>;
    async fn get_transactions(
        &mut self,
        transactions: &[TransactionDigest],
    ) -> Result<Vec<TransactionData>>;
    /// The checkpoints in `sequence_numbers` that exist, with every column. Their `contents` are
    /// rebuilt from each row's contents column and its transactions' user signatures, and
    /// checked against the summary's `content_digest`. Their `contents_without_signatures` is
    /// empty. A checkpoint whose transactions the transactions pipeline has not yet written is
    /// an error, so callers should stay at or below that pipeline's watermark.
    async fn get_checkpoints(
        &mut self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Result<Vec<CheckpointData>>;
    /// The checkpoint with `digest`, if it exists, read as by [`Self::get_checkpoints`].
    async fn get_checkpoint_by_digest(
        &mut self,
        digest: CheckpointDigest,
    ) -> Result<Option<CheckpointData>>;
    /// Return the minimum watermark across the given pipelines, selecting the whole
    /// watermark with the lowest `checkpoint_hi_inclusive`. Returns `None` if any
    /// pipeline is missing a watermark or has `checkpoint_hi_inclusive < reader_lo`.
    async fn get_watermark_for_pipelines(
        &mut self,
        pipelines: &[&str],
    ) -> Result<Option<WatermarkV1>>;
    /// The object's newest version. `None` if the object has no versions, or if it was deleted or
    /// wrapped at its newest version. Deletions and wraps are only recorded where the alpha
    /// [`OBJECT_TOMBSTONES_PIPELINE`] has run; elsewhere a removed object resolves to its last
    /// live version.
    async fn get_latest_object(&mut self, object_id: &ObjectID) -> Result<Option<Object>>;
    /// The object's newest version at or below `version`, like the fullnode's
    /// `find_object_lt_or_eq_version`. `None` if the object has no version at or below `version`,
    /// or if it was deleted or wrapped at the newest one. Deletions and wraps are only recorded
    /// where the alpha [`OBJECT_TOMBSTONES_PIPELINE`] has run.
    async fn get_object_lt_or_eq_version(
        &mut self,
        object_id: ObjectID,
        version: SequenceNumber,
    ) -> Result<Option<Object>>;
    /// Up to `limit` live versions of `object_id` whose version is in `versions`, in ascending
    /// version order, or descending if `descending`. Versions at which the object was deleted or
    /// wrapped are skipped by the server and do not count toward `limit`, so a short page means
    /// the range is exhausted.
    async fn get_live_object_versions(
        &mut self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<Object>>;
    /// The version and status `object_id` had at the end of `checkpoint`, written by the latest
    /// checkpoint at or before `checkpoint` that changed the object. `None` if no such checkpoint
    /// exists. Served by the alpha [`OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE`].
    async fn get_object_version_at_checkpoint(
        &mut self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<(SequenceNumber, ObjectStatus)>>;
    /// The contents of `object_id` at the end of `checkpoint`. `None` if the object did not exist
    /// yet, was deleted or wrapped, or its contents are not yet in the `objects` table. Callers
    /// should bound `checkpoint` by the watermarks of both the alpha
    /// [`OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE`] and [`OBJECTS_PIPELINE`].
    async fn get_object_at_checkpoint(
        &mut self,
        object_id: ObjectID,
        checkpoint: CheckpointSequenceNumber,
    ) -> Result<Option<Object>>;
    async fn get_epoch(&mut self, epoch_id: EpochId) -> Result<Option<EpochData>>;
    async fn get_latest_epoch(&mut self) -> Result<Option<EpochData>>;
    async fn get_protocol_configs(
        &mut self,
        protocol_version: u64,
    ) -> Result<Option<ProtocolConfigData>>;
    /// The attributes and feature flags of `protocol_version`. `None` if the chain never ran that
    /// version, or if the alpha [`PROTOCOL_CONFIGS_V2_PIPELINE`] has not yet indexed the
    /// checkpoint that started it.
    async fn get_protocol_configs_v2(
        &mut self,
        protocol_version: u64,
    ) -> Result<Option<ProtocolConfigV2Data>>;
    async fn get_events_for_transactions(
        &mut self,
        keys: &[TransactionDigest],
    ) -> Result<Vec<(TransactionDigest, TransactionEventsData)>>;
    /// Fetch only the checkpoint timestamp for each transaction, avoiding a read of the full
    /// transaction row.
    async fn get_transaction_timestamps(
        &mut self,
        keys: &[TransactionDigest],
    ) -> Result<Vec<(TransactionDigest, u64)>>;

    /// Resolve package_ids to their original_ids.
    async fn get_package_original_ids(
        &mut self,
        package_ids: &[ObjectID],
    ) -> Result<Vec<(ObjectID, ObjectID)>>;

    /// Get packages by (original_id, version) pairs.
    async fn get_packages_by_version(
        &mut self,
        keys: &[(ObjectID, u64)],
    ) -> Result<Vec<PackageData>>;

    /// Get the latest version of a package at or before `cp_bound`.
    async fn get_package_latest(
        &mut self,
        original_id: ObjectID,
        cp_bound: u64,
    ) -> Result<Option<PackageData>>;

    /// Paginate the versions in `versions` of an original_id, keeping those published at or
    /// before `cp_bound`. Versions along one lineage are published in non-decreasing checkpoint
    /// order, so an ascending scan ends at the first version published after `cp_bound`.
    async fn get_package_versions(
        &mut self,
        original_id: ObjectID,
        cp_bound: u64,
        versions: Range<u64>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<PackageData>>;

    /// Get the versions of every package whose `packages_by_checkpoint` keys lie between `lower`
    /// and `upper`, in key order (publish checkpoint, then original id, then version), or in
    /// reverse when `descending` is set, at most `limit` of them. A listed version with no
    /// `packages` row is an error rather than skipped.
    async fn get_packages_by_checkpoint_range(
        &mut self,
        lower: Bound<PackagePublishKey>,
        upper: Bound<PackagePublishKey>,
        limit: usize,
        descending: bool,
    ) -> Result<Vec<PackageData>>;

    /// The original IDs of the system packages recorded in the `system_packages` table, in
    /// ascending order. A package gets its row when a transaction sent by `0x0` first outputs one
    /// of its versions, and rows are never removed, so the IDs include every system package
    /// created at or below the [`SYSTEM_PACKAGES_PIPELINE`] watermark read before this call. They
    /// may also include packages created above it.
    async fn get_system_package_ids(&mut self) -> Result<Vec<ObjectID>>;
}

impl BigTableIndexer {
    /// Registers every pipeline in [`ALL_PIPELINE_NAMES`], plus the alpha pipelines named in
    /// `alpha_pipelines`, which must all be in [`ALPHA_PIPELINE_NAMES`].
    pub async fn new(
        client: BigTableClient,
        indexer_args: IndexerArgs,
        client_args: ClientArgs,
        ingestion_config: IngestionConfig,
        committer: CommitterConfig,
        config: IndexerConfig,
        pipeline: PipelineLayer,
        alpha_pipelines: &[&str],
        chain: Chain,
        registry: &Registry,
    ) -> Result<Self> {
        if let Some(name) = alpha_pipelines
            .iter()
            .find(|name| !ALPHA_PIPELINE_NAMES.contains(name))
        {
            anyhow::bail!(
                "`{name}` is not an alpha pipeline; alpha pipelines: {}",
                ALPHA_PIPELINE_NAMES.join(", ")
            );
        }

        let ingestion_config: FrameworkIngestionConfig = ingestion_config.into();
        let ingestion_metrics = IngestionMetrics::new(Some("kvstore_alt_indexer"), registry);
        let gap_fill_client = client_args
            .streaming
            .gap_fill_client(
                ingestion_config.streaming_connection_timeout(),
                ingestion_metrics.clone(),
            )
            .await?;
        let ingestion_client = IngestionClient::new(client_args.ingestion, ingestion_metrics)?;
        let streaming_client = client_args.streaming.streaming_url.map(|uri| {
            Arc::new(GrpcStreamingClient::new(
                uri,
                ingestion_config.streaming_connection_timeout(),
                ingestion_config.streaming_statement_timeout(),
            )) as ArcStreamingClient
        });
        let latest_checkpoint_at_startup = ingestion_client.latest_checkpoint_number().await?;
        let object_version_updates = config
            .enable_object_version_stream
            .then(|| ObjectVersionUpdates::new(registry))
            .transpose()?;
        let min_cohort_boundary = ingestion_config.min_cohort_boundary;
        let store = BigTableStore::new(client, latest_checkpoint_at_startup);
        let mut indexer = Indexer::with_ingestion_clients(
            store.clone(),
            indexer_args,
            ingestion_client,
            streaming_client,
            gap_fill_client,
            ingestion_config,
            Some("kvstore_alt_indexer"),
            registry,
        )
        .await?;

        let global = config.total_max_rows_per_second.map(RateLimiter::new);
        let base_rps = config.max_rows_per_second;

        fn build_rate_limiter(
            layer_rps: Option<u64>,
            base_rps: Option<u64>,
            global: &Option<Arc<RateLimiter>>,
        ) -> Arc<CompositeRateLimiter> {
            let mut limiters = Vec::new();
            if let Some(rps) = layer_rps.or(base_rps) {
                limiters.push(RateLimiter::new(rps));
            }
            if let Some(g) = global {
                limiters.push(g.clone());
            }
            Arc::new(CompositeRateLimiter::new(limiters))
        }

        let base = ConcurrentConfig {
            committer,
            pruner: None,
            ..Default::default()
        };
        let mut store_runtime_builder = store.runtime_builder();

        store_runtime_builder = add_bitmap_pipeline(
            &mut indexer,
            store_runtime_builder,
            TransactionBitmapProcessor,
            &pipeline.transaction_bitmap_index,
            &base,
            build_rate_limiter(
                pipeline.transaction_bitmap_index.max_rows_per_second,
                base_rps,
                &global,
            ),
            registry,
        )
        .await?;
        // The V2 pipeline shares the configuration of the V1 pipeline for the same index.
        if alpha_pipelines.contains(&BITMAP_INDEX_V2_PIPELINE) {
            store_runtime_builder = add_bitmap_pipeline(
                &mut indexer,
                store_runtime_builder,
                TransactionBitmapV2Processor,
                &pipeline.transaction_bitmap_index,
                &base,
                build_rate_limiter(
                    pipeline.transaction_bitmap_index.max_rows_per_second,
                    base_rps,
                    &global,
                ),
                registry,
            )
            .await?;
        }
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    CheckpointsPipeline,
                    &pipeline.checkpoints,
                    build_rate_limiter(pipeline.checkpoints.max_rows_per_second, base_rps, &global),
                ),
                pipeline.checkpoints.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    CheckpointsByDigestPipeline,
                    &pipeline.checkpoints_by_digest,
                    build_rate_limiter(
                        pipeline.checkpoints_by_digest.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.checkpoints_by_digest.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    TransactionsPipeline,
                    &pipeline.transactions,
                    build_rate_limiter(
                        pipeline.transactions.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.transactions.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    ObjectsPipeline,
                    &pipeline.objects,
                    build_rate_limiter(pipeline.objects.max_rows_per_second, base_rps, &global),
                ),
                pipeline.objects.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    EpochStartPipeline,
                    &pipeline.epoch_start,
                    build_rate_limiter(pipeline.epoch_start.max_rows_per_second, base_rps, &global),
                ),
                pipeline.epoch_start.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    EpochEndPipeline,
                    &pipeline.epoch_end,
                    build_rate_limiter(pipeline.epoch_end.max_rows_per_second, base_rps, &global),
                ),
                pipeline.epoch_end.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    ProtocolConfigsPipeline(chain),
                    &pipeline.protocol_configs,
                    build_rate_limiter(
                        pipeline.protocol_configs.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.protocol_configs.clone().finish(base.clone()),
            )
            .await?;
        // The V2 pipeline shares the configuration of the V1 pipeline.
        if alpha_pipelines.contains(&PROTOCOL_CONFIGS_V2_PIPELINE) {
            indexer
                .concurrent_pipeline(
                    BigTableHandler::new(
                        ProtocolConfigsV2Pipeline(chain),
                        &pipeline.protocol_configs,
                        build_rate_limiter(
                            pipeline.protocol_configs.max_rows_per_second,
                            base_rps,
                            &global,
                        ),
                    ),
                    pipeline.protocol_configs.finish(base.clone()),
                )
                .await?;
        }
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    PackagesPipeline,
                    &pipeline.packages,
                    build_rate_limiter(pipeline.packages.max_rows_per_second, base_rps, &global),
                ),
                pipeline.packages.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    PackagesByIdPipeline,
                    &pipeline.packages_by_id,
                    build_rate_limiter(
                        pipeline.packages_by_id.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.packages_by_id.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    PackagesByCheckpointPipeline,
                    &pipeline.packages_by_checkpoint,
                    build_rate_limiter(
                        pipeline.packages_by_checkpoint.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.packages_by_checkpoint.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    SystemPackagesPipeline,
                    &pipeline.system_packages,
                    build_rate_limiter(
                        pipeline.system_packages.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.system_packages.finish(base.clone()),
            )
            .await?;
        indexer
            .concurrent_pipeline(
                BigTableHandler::new(
                    TxSeqDigestPipeline,
                    &pipeline.tx_seq_digest,
                    build_rate_limiter(
                        pipeline.tx_seq_digest.max_rows_per_second,
                        base_rps,
                        &global,
                    ),
                ),
                pipeline.tx_seq_digest.finish(base.clone()),
            )
            .await?;
        store_runtime_builder = add_bitmap_pipeline(
            &mut indexer,
            store_runtime_builder,
            EventBitmapProcessor,
            &pipeline.event_bitmap_index,
            &base,
            build_rate_limiter(
                pipeline.event_bitmap_index.max_rows_per_second,
                base_rps,
                &global,
            ),
            registry,
        )
        .await?;
        if alpha_pipelines.contains(&EVENT_BITMAP_INDEX_V2_PIPELINE) {
            store_runtime_builder = add_bitmap_pipeline(
                &mut indexer,
                store_runtime_builder,
                EventBitmapV2Processor,
                &pipeline.event_bitmap_index,
                &base,
                build_rate_limiter(
                    pipeline.event_bitmap_index.max_rows_per_second,
                    base_rps,
                    &global,
                ),
                registry,
            )
            .await?;
        }
        if alpha_pipelines.contains(&OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE) {
            indexer
                .concurrent_pipeline(
                    BigTableHandler::new(
                        ObjectVersionsByCheckpointPipeline {
                            updates: object_version_updates.clone(),
                        },
                        &pipeline.object_versions_by_checkpoint,
                        build_rate_limiter(
                            pipeline.object_versions_by_checkpoint.max_rows_per_second,
                            base_rps,
                            &global,
                        ),
                    ),
                    pipeline.object_versions_by_checkpoint.finish(base.clone()),
                )
                .await?;
        }
        if alpha_pipelines.contains(&OBJECT_TOMBSTONES_PIPELINE) {
            indexer
                .concurrent_pipeline(
                    BigTableHandler::new(
                        ObjectTombstonesPipeline,
                        &pipeline.object_tombstones,
                        build_rate_limiter(
                            pipeline.object_tombstones.max_rows_per_second,
                            base_rps,
                            &global,
                        ),
                    ),
                    pipeline.object_tombstones.finish(base.clone()),
                )
                .await?;
        }
        if alpha_pipelines.contains(&OBJECTS_V2_PIPELINE) {
            indexer
                .concurrent_pipeline(
                    BigTableHandler::new(
                        ObjectsV2Pipeline,
                        &pipeline.objects_v2,
                        build_rate_limiter(
                            pipeline.objects_v2.max_rows_per_second,
                            base_rps,
                            &global,
                        ),
                    ),
                    pipeline.objects_v2.finish(base.clone()),
                )
                .await?;
        }
        let pipeline_tasks = store.pipeline_tasks();
        anyhow::ensure!(
            !config.enable_object_version_stream
                || pipeline_tasks
                    .iter()
                    .any(|key| key == OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE),
            "`enable-object-version-stream` requires the main `{OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE}` pipeline"
        );
        store.finalize_backfill_through(latest_checkpoint_at_startup, min_cohort_boundary);
        Ok(Self {
            indexer,
            store_service: store_runtime_builder.into_service(),
            object_version_updates,
            pipeline_tasks,
        })
    }

    pub fn pipeline_names(&self) -> Vec<&'static str> {
        self.indexer.pipelines().collect()
    }

    /// The watermark row key of every enabled pipeline, as recorded by `init_watermark` during
    /// pipeline registration. These are the keys of [`Self::durable_progress`] and of the stored
    /// watermark rows.
    pub fn pipeline_tasks(&self) -> &[String] {
        &self.pipeline_tasks
    }

    /// Per pipeline, the highest committer watermark through which this process's data rows are
    /// durable, recorded before the watermark row itself is written. Subscribers observe each
    /// pipeline's entry as it advances.
    pub fn durable_progress(&self) -> DurableProgress {
        self.indexer.store().durable_progress()
    }

    /// Run the indexer and return a composed [`Service`] that supervises
    /// both the framework's pipeline tasks and every bitmap handler's
    /// background tasks (shards, generation, write loop, watermark
    /// writer). Panics in any supervised task propagate through the
    /// Service's `main()`; shutdown is coordinated across both groups.
    pub async fn run(self) -> Result<Service> {
        Ok(self.indexer.run().await?.merge(self.store_service))
    }
}

/// Registers the bitmap index pipeline `P`, configured by `layer`, together with its
/// store-owned committer. A pipeline the indexer skips, because `--pipeline` excludes it, gets no
/// committer: nothing would feed it, and its idle tasks would keep a bounded run from finishing.
async fn add_bitmap_pipeline<P>(
    indexer: &mut Indexer<BigTableStore>,
    store_runtime_builder: BigTableStoreRuntimeBuilder,
    processor: P,
    layer: &SequentialLayer,
    base: &ConcurrentConfig,
    rate_limiter: Arc<CompositeRateLimiter>,
    registry: &Registry,
) -> Result<BigTableStoreRuntimeBuilder>
where
    P: BitmapIndexProcessor + Send + Sync + 'static,
{
    indexer
        .sequential_pipeline(
            BitmapIndexHandler::new(processor),
            layer.clone().finish(base.clone()),
        )
        .await?;
    if !indexer.pipelines().any(|p| p == P::NAME) {
        return Ok(store_runtime_builder);
    }
    Ok(store_runtime_builder.with_bitmap_committer::<P>(
        layer.max_rows_or_default(),
        layer
            .write_concurrency
            .unwrap_or(base.committer.write_concurrency),
        rate_limiter,
        Some(registry),
    ))
}

impl From<WatermarkV0> for sui_indexer_alt_framework_store_traits::CommitterWatermark {
    fn from(w: WatermarkV0) -> Self {
        Self {
            epoch_hi_inclusive: w.epoch_hi_inclusive,
            checkpoint_hi_inclusive: w.checkpoint_hi_inclusive,
            tx_hi: w.tx_hi,
            timestamp_ms_hi_inclusive: w.timestamp_ms_hi_inclusive,
        }
    }
}
