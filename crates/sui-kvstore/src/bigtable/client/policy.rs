// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The typed reader certifies the semantics of the requests it builds. Raw ReadRows requests
//! and tables without a known writer and row layout go directly to the transport.

use std::sync::Arc;
use std::sync::LazyLock;

use anyhow::Context as _;
use anyhow::Result;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use prost::Message;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_types::base_types::ObjectID;

use super::BigTableClient;
use super::EndKey;
use super::Filter;
use super::ReadRowsRequest;
use super::RowFilter;
use super::StartKey;
use super::TimestampedRow;
use super::cache::Cache;
use super::cache::Facts;
use super::cache::LAZY_RETENTION;
use super::cache::Partition;
use super::cache::Policy;
use super::cache::Projection;
use super::cache::Refresh;
use super::cache::Stamp;
use crate::tables;

/// Disk tier for immutable point reads that miss the in-memory read cache.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct DiskCacheConfig {
    /// `shadow` estimates hits without storing values, accessing a volume or serving reads.
    pub mode: DiskCacheMode,

    /// Existing absolute directory on a provisioned local volume. Required only for
    /// `serve`. Each client allocates a fresh private file; no contents survive restart.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<std::path::PathBuf>,

    /// File size in bytes, including record overhead and padding. Must be a
    /// multiple of 64 between 64 bytes and 1 TiB inclusive.
    pub capacity_bytes: u64,

    /// RAM budget for the directory at 8 bytes per slot, with at least one 64-byte set.
    /// Shadow mode uses 16 bytes per slot for stronger tags, so allow twice this much RAM
    /// in addition to the in-memory read cache.
    pub index_capacity_bytes: usize,
}

#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DiskCacheMode {
    Shadow,
    Serve,
}

pub(super) type Progress = Arc<dyn Fn(&str) -> Option<CommitterWatermark> + Send + Sync>;

pub(super) enum Read {
    Points,
    /// Inclusive checkpoint, or exclusive transaction sequence number for tx_seq_digest.
    Scan(Option<u64>),
    NewestObject {
        written_by: Option<u64>,
        with_contents: bool,
    },
}

impl BigTableClient {
    /// Share one process-local read cache among clones of this client. Zero disables caching.
    /// Keep the Tokio runtime driving the client and its subscribers alive for the lifetime
    /// of shared reads. Each opening runs on the runtime of the subscriber that starts it.
    pub fn with_read_cache(mut self, capacity_bytes: usize) -> Self {
        self.cache = (capacity_bytes != 0)
            .then(|| Arc::new(Cache::new(capacity_bytes, self.metrics.as_deref())));
        self
    }

    /// Configure the disk tier after [`Self::with_read_cache`] and before sharing the cache.
    pub fn with_disk_cache(mut self, config: DiskCacheConfig) -> Result<Self> {
        let cache = self
            .cache
            .as_mut()
            .context("disk cache requires a nonzero read cache capacity")?;
        let cache = Arc::get_mut(cache)
            .context("configure the disk cache before sharing the read cache")?;
        cache.enable_disk(config, self.metrics.as_deref())?;
        Ok(self)
    }

    /// Supply monotonically advancing writer samples by pipeline name. Only supply samples
    /// when reads on this client's app profile can see all the writes they certify.
    pub fn with_cache_progress(
        mut self,
        sample: impl Fn(&str) -> Option<CommitterWatermark> + Send + Sync + 'static,
    ) -> Self {
        self.progress = Some(Arc::new(sample));
        self
    }

    /// Certify that this request excludes point results written after `checkpoint`.
    /// Without that promise, immutable point lookups cannot reuse a missing row:
    /// it may appear ahead of the sampled writer. Epoch lookups use both writers'
    /// samples independently of this bound and may not reflect unpublished writes.
    pub fn with_point_read_bound(mut self, checkpoint: u64) -> Self {
        self.point_read_bound = Some(checkpoint);
        self
    }

    pub(super) fn cache_progress(&self, pipeline: &str) -> Option<CommitterWatermark> {
        self.progress.as_ref()?(pipeline)
    }

    /// Callers using `Projection::Columns` must discard the timestamp. It
    /// can be the maximum across a cached superset of the requested cells.
    pub(super) async fn typed_read(
        &mut self,
        table: &str,
        request: ReadRowsRequest,
        read: Read,
    ) -> Result<impl Stream<Item = Result<TimestampedRow>> + use<>> {
        if let Some(cache) = &self.cache
            && let Some((policy, refresh)) = self.read_policy(table, &request, read)
        {
            return Ok(cache
                .read_with_refresh(self, table, request, policy, refresh)
                .left_stream());
        }
        let stats = super::cache::Stats::bypass(self, table, &request);
        Ok(self
            .timestamped_read_rows_stream_with_stats(request, table, stats)
            .await?
            .right_stream())
    }

    fn read_policy(
        &self,
        table: &str,
        request: &ReadRowsRequest,
        read: Read,
    ) -> Option<(Policy, Option<Refresh>)> {
        // Bigtable validates the serialized filter before matching any rows.
        // A local projection can be much smaller than its original expression.
        if request
            .filter
            .as_ref()
            .is_some_and(|filter| filter.encoded_len() > 20_480)
        {
            return None;
        }
        let rows = request.rows.as_ref()?;
        match read {
            Read::Points if !rows.row_keys.is_empty() && rows.row_ranges.is_empty() => {}
            Read::Scan(_) | Read::NewestObject { .. }
                if rows.row_keys.is_empty() && rows.row_ranges.len() == 1 => {}
            _ => return None,
        }
        let by_object_id = Partition::Prefix(ObjectID::LENGTH);
        let (pipeline, partition) = match table {
            tables::epochs::NAME if matches!(read, Read::Points) => {
                return Some((self.epoch_policy(request)?, None));
            }
            tables::checkpoints::NAME => (crate::CHECKPOINTS_PIPELINE, Partition::Table),
            tables::checkpoints_by_digest::NAME => {
                (crate::CHECKPOINTS_BY_DIGEST_PIPELINE, Partition::Key)
            }
            tables::transactions::NAME => (crate::TRANSACTIONS_PIPELINE, Partition::Key),
            // Each physical scan stays in one bucket. Its bit-reversed ID is the
            // fixed-width hex field after the version, before the decimal ID and sequence.
            tables::tx_seq_digest::NAME => (
                crate::TX_SEQ_DIGEST_PIPELINE,
                Partition::Prefix(tables::tx_seq_digest::BUCKET_PREFIX_LEN),
            ),
            tables::objects_v2::NAME => (crate::OBJECTS_V2_PIPELINE, by_object_id),
            tables::object_versions_by_checkpoint::NAME => {
                (crate::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE, by_object_id)
            }
            tables::packages::NAME => (crate::PACKAGES_PIPELINE, by_object_id),
            tables::packages_by_id::NAME if matches!(read, Read::Points) => {
                // A storage ID published above the served height can still resolve
                // to an older package version. Only a found mapping is immutable.
                // In-place system upgrades repeat the same mapping at a
                // different timestamp. A filter before the latest-cell limit
                // can distinguish one stored revision from several.
                let projection = projection(request, table)?;
                if !matches!(projection, Projection::All | Projection::Columns(_)) {
                    return None;
                }
                let mut policy = Policy::immutable(projection);
                policy.partition = Partition::Key;
                policy.facts.gap = Stamp::Volatile;
                return Some((policy, None));
            }
            tables::packages_by_checkpoint::NAME => {
                (crate::PACKAGES_BY_CHECKPOINT_PIPELINE, Partition::Table)
            }
            tables::system_packages::NAME if matches!(read, Read::Scan(None)) => {
                // Upgrades rewrite the checkpoint cell. Only the stripped ID is immutable.
                let Filter::Chain(chain) = request.filter.as_ref()?.filter.as_ref()? else {
                    return None;
                };
                if chain.filters.first() != Some(&Self::keys_only_filter()) {
                    return None;
                }
                (crate::SYSTEM_PACKAGES_PIPELINE, Partition::Table)
            }
            _ => return None,
        };
        // A generic range can share a shard with points only if every key it can
        // return has the same partition identity.
        let singleton = match (&partition, &read) {
            (_, Read::Points) | (Partition::Table, _) => false,
            (Partition::Key, _) => return None,
            (Partition::Prefix(len), _) => {
                let range = &rows.row_ranges[0];
                let (StartKey::StartKeyClosed(start) | StartKey::StartKeyOpen(start)) =
                    range.start_key.as_ref()?;
                let (EndKey::EndKeyClosed(end) | EndKey::EndKeyOpen(end)) =
                    range.end_key.as_ref()?;
                if !end.starts_with(start.get(..*len)?) {
                    return None;
                }
                start == end
            }
        };
        // Digest scans certify gaps in transaction sequence space. Point
        // subscriptions compare only with other points at the served checkpoint.
        let tx_sequences = table == tables::tx_seq_digest::NAME && matches!(read, Read::Scan(_));
        let progress = move |sample: CommitterWatermark| {
            if tx_sequences {
                sample.tx_hi
            } else {
                sample.checkpoint_hi_inclusive
            }
        };
        let sample = self.cache_progress(pipeline);
        let observed = sample.map(progress);
        let (projection, required) = match read {
            Read::NewestObject {
                written_by,
                with_contents,
            } => {
                // Every cell of a version has one writing timestamp. The same search with a
                // lower cutoff can reuse the match only while that timestamp still passes.
                let checkpoint = written_by?;
                let end_micros = tables::checkpoint_cell_timestamps_end_micros(checkpoint);
                if end_micros == 0 || observed? < checkpoint {
                    return None;
                }
                let mut identity = request.rows.as_ref()?.row_ranges.first()?.encode_to_vec();
                identity.push(u8::from(with_contents));
                (
                    Projection::AsOf {
                        identity,
                        end_micros,
                    },
                    Some(checkpoint),
                )
            }
            Read::Points => (projection(request, table)?, self.point_read_bound),
            // Only the system ID set is read as of the sampled progress. Other unbounded
            // listings must include writes that are visible ahead of the sample.
            Read::Scan(None) if table != tables::system_packages::NAME => return None,
            Read::Scan(bound) => (projection(request, table)?, bound),
        };
        // These writers insert whole immutable rows, including any omitted qualifiers. A
        // missing key or an empty interval, however, can change as the writer advances.
        let mut policy = Policy::immutable(projection);
        policy.partition = partition;
        // Consecutive keys leave no space for another valid row, independent
        // of writer progress. Transaction scans stay within a single bucket.
        if tx_sequences {
            policy.adjacent = Some(|a, b| {
                matches!(
                    (tables::tx_seq_digest::decode_key(a), tables::tx_seq_digest::decode_key(b)),
                    (Ok(a), Ok(b)) if a.checked_add(1) == Some(b)
                )
            });
        } else if matches!(read, Read::Scan(_)) {
            match table {
                tables::checkpoints::NAME => policy.adjacent = Some(consecutive_u64),
                // Both suffixes are big-endian u64s. Inverting object versions
                // reverses their order but preserves adjacency.
                tables::packages::NAME | tables::objects_v2::NAME => {
                    policy.adjacent = Some(|a, b| {
                        matches!((a.split_at_checked(ObjectID::LENGTH), b.split_at_checked(ObjectID::LENGTH)),
                            (Some((id, x)), Some((other, y))) if id == other && consecutive_u64(x, y))
                    });
                }
                _ => {}
            }
        }
        policy.facts.gap = match (observed, required) {
            (Some(observed), Some(required)) if observed >= required => {
                Stamp::Bounded { observed, required }
            }
            (Some(observed), None) if matches!(read, Read::Scan(None)) => {
                Stamp::Through(observed, 0)
            }
            _ => Stamp::Volatile,
        };
        if matches!(read, Read::Scan(_))
            && matches!(
                table,
                tables::objects_v2::NAME | tables::packages_by_checkpoint::NAME
            )
        {
            // Without a committed bound an object scan cannot replay, and
            // rechecking every gap costs more than reading the package markers.
            if policy.facts.gap == Stamp::Volatile {
                return None;
            }
            // Publication keys begin with the checkpoint. Object listings
            // cap versions at the newest visible one. Later writes in either
            // table cannot fill holes within these committed intervals.
            if !singleton {
                policy.facts.gap = Stamp::Immutable;
            }
            if table == tables::objects_v2::NAME {
                // A singleton can also join an in-flight point read whose
                // absence is certified only through the request's bound.
                policy.retention = Some(LAZY_RETENTION);
                policy.share_singletons = true;
            }
        }
        if matches!(read, Read::Scan(_)) && table == tables::packages::NAME && !request.reversed {
            // Stop at a cached version above the checkpoint bound before opening the wire.
            // With volatile gaps this bounded Vec read cannot share or replay: retain its
            // planned matches because a different replica might not return them.
            policy.retention = Some(LAZY_RETENTION);
        }
        let refresh = if let Read::Scan(Some(required)) = read
            && matches!(policy.facts.gap, Stamp::Bounded { .. })
        {
            Some(Arc::new(move |client: &BigTableClient, policy: &Policy| {
                let observed = progress(client.cache_progress(pipeline)?);
                let gap = Stamp::Bounded { observed, required };
                if matches!(policy.facts.gap, Stamp::Bounded { observed: previous, .. } if previous >= observed)
                {
                    return None;
                }
                let mut updated = policy.clone();
                updated.facts.gap = gap;
                Some(updated)
            }) as Refresh)
        } else {
            None
        };
        Some((policy, refresh))
    }

    fn epoch_policy(&self, request: &ReadRowsRequest) -> Option<Policy> {
        let start = self.cache_progress(crate::EPOCH_START_PIPELINE)?;
        let end = self.cache_progress(crate::EPOCH_END_PIPELINE)?;
        let sealed_before = start.epoch_hi_inclusive.min(end.epoch_hi_inclusive);
        let active = Stamp::Through(start.checkpoint_hi_inclusive, end.checkpoint_hi_inclusive);
        let mut policy = Policy::immutable(projection(request, tables::epochs::NAME)?);
        policy.partition = Partition::Key;
        for key in &request.rows.as_ref()?.row_keys {
            let epoch = u64::from_be_bytes(key.as_ref().try_into().ok()?);
            if epoch >= sealed_before {
                let started = epoch <= start.epoch_hi_inclusive;
                // Transaction error rendering can run ahead of EpochStart.
                // Even a present row may be missing its protocol version.
                if !started
                    && self
                        .point_read_bound
                        .is_some_and(|height| height > start.checkpoint_hi_inclusive)
                {
                    return None;
                }
                policy.overrides.insert(
                    key.clone(),
                    Facts {
                        row: active,
                        gap: if started { active } else { Stamp::Volatile },
                    },
                );
            }
        }
        Some(policy)
    }
}

fn consecutive_u64(a: &[u8], b: &[u8]) -> bool {
    matches!((a.try_into(), b.try_into()), (Ok(a), Ok(b))
        if u64::from_be_bytes(a).checked_add(1) == Some(u64::from_be_bytes(b)))
}

/// Both typed request builders append a latest-cell filter. Only literal qualifier lists can
/// be projected locally; all other deterministic filters require an identical wire filter.
fn projection(request: &ReadRowsRequest, table: &str) -> Option<Projection> {
    let filter = request.filter.as_ref()?;
    match filter.filter.as_ref()? {
        Filter::CellsPerColumnLimitFilter(1) => return Some(Projection::All),
        Filter::Chain(chain) => {
            if let [selector, latest] = chain.filters.as_slice()
                && matches!(latest.filter, Some(Filter::CellsPerColumnLimitFilter(1)))
                && let Some(Filter::ColumnQualifierRegexFilter(pattern)) = &selector.filter
                && let Some(columns) = literal_columns(pattern)
            {
                return Some(Projection::Columns(columns));
            }
        }
        _ => {}
    }
    deterministic(filter, table == tables::objects_v2::NAME)
        .then(|| Projection::Exact(filter.encode_to_vec()))
}

fn literal_columns(pattern: &Bytes) -> Option<Vec<Bytes>> {
    let anchored = pattern.strip_prefix(b"^")?.strip_suffix(b"$")?;
    let alternatives = if let Some(group) = anchored.strip_prefix(b"(") {
        group.strip_suffix(b")")?
    } else if anchored.contains(&b'|') {
        return None;
    } else {
        anchored
    };
    let mut columns = Vec::new();
    for column in alternatives.split(|byte| *byte == b'|') {
        if !column
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            return None;
        }
        columns.push(pattern.slice_ref(column));
    }
    columns.sort_unstable();
    columns.dedup();
    Some(columns)
}

fn deterministic(filter: &RowFilter, stable_timestamps: bool) -> bool {
    let supported = |f: &RowFilter| deterministic(f, stable_timestamps);
    match filter.filter.as_ref() {
        Some(Filter::Chain(chain)) => chain.filters.iter().all(supported),
        Some(Filter::Interleave(_)) => {
            // Bigtable leaves ties at the same qualifier and timestamp unordered.
            // The object reader selects disjoint live and tombstone qualifiers.
            static STRIPPED_OBJECT: LazyLock<RowFilter> =
                LazyLock::new(BigTableClient::object_contents_stripped_filter);
            filter == &*STRIPPED_OBJECT
        }
        Some(Filter::Condition(condition)) => {
            condition.predicate_filter.as_deref().is_some_and(supported)
                && condition.true_filter.as_deref().is_none_or(supported)
                && condition.false_filter.as_deref().is_none_or(supported)
        }
        Some(Filter::TimestampRangeFilter(_)) => stable_timestamps,
        Some(Filter::CellsPerColumnLimitFilter(n)) => *n == 1,
        Some(
            Filter::PassAllFilter(_)
            | Filter::BlockAllFilter(_)
            | Filter::RowKeyRegexFilter(_)
            | Filter::FamilyNameRegexFilter(_)
            | Filter::ColumnQualifierRegexFilter(_)
            | Filter::ColumnRangeFilter(_)
            | Filter::ValueRegexFilter(_)
            | Filter::ValueRangeFilter(_)
            | Filter::StripValueTransformer(_),
        ) => true,
        // Row offsets and limits count versions before the trailing latest-cell filter.
        Some(
            Filter::CellsPerRowOffsetFilter(_)
            | Filter::CellsPerRowLimitFilter(_)
            | Filter::RowSampleFilter(_)
            | Filter::Sink(_)
            | Filter::ApplyLabelTransformer(_),
        )
        | None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disk_cache_requires_exclusive_access_to_the_read_cache() {
        let mock = crate::bigtable::mock_server::MockBigtableServer::new();
        let (addr, _server) = mock.start().await.unwrap();
        let client = BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .unwrap()
            .with_read_cache(1024);
        let config = DiskCacheConfig {
            mode: DiskCacheMode::Shadow,
            path: None,
            capacity_bytes: 4096,
            index_capacity_bytes: 64,
        };
        let error = client
            .clone()
            .with_disk_cache(config.clone())
            .err()
            .expect("cannot configure a shared cache");
        assert!(error.to_string().contains("before sharing"), "{error}");
        client.with_disk_cache(config).unwrap();
    }

    #[test]
    fn a_trailing_latest_cell_filter_cannot_make_version_counts_reusable() {
        for filter in [
            Filter::CellsPerRowOffsetFilter(1),
            Filter::CellsPerRowLimitFilter(1),
        ] {
            let request = ReadRowsRequest {
                filter: Some(super::super::latest_cell_filter(Some(RowFilter {
                    filter: Some(filter),
                }))),
                ..Default::default()
            };
            assert!(projection(&request, tables::transactions::NAME).is_none());
        }
    }

    #[test]
    fn overlapping_stripped_and_unmodified_cells_are_not_reusable() {
        let mut filter = BigTableClient::object_contents_stripped_filter();
        assert!(deterministic(&filter, true));
        let Some(Filter::Interleave(branches)) = filter.filter.as_mut() else {
            unreachable!()
        };
        branches.filters[1] = BigTableClient::column_filter(&[tables::objects::col::OBJECT]);
        assert!(!deterministic(&filter, true));
    }
}
