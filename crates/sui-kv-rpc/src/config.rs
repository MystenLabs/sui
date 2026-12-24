// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Archival (BigTable) KV RPC configuration.

use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use serde::Deserialize;
use serde::Serialize;
use sui_inverted_index::SkipPolicy;
use sui_kvstore::BitmapSchema;
use sui_kvstore::PoolConfig;
use sui_kvstore::ReadRowsRetryConfig;
use sui_types::traffic_control::ClientIdSource;

use crate::SimulateTransactionConfig;
use crate::WatermarkSource;

const DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS: u64 = 30_000;
/// Most render tasks one request runs at once, unless its endpoint configures `render_ahead`.
pub(crate) const DEFAULT_RENDER_AHEAD: usize = 4;
const DEFAULT_BITMAP_BUCKET_BUDGET_TX: u64 = 4_000;
const DEFAULT_BITMAP_BUCKET_BUDGET_EVENT: u64 = 4_000;
const DEFAULT_MAX_BITMAP_FILTER_LITERALS: usize = 10;
// Comfortably above how far a replica's served checkpoint trails other replicas': up to one 10ms
// watermark refresh when polling Bigtable, or the delivery delay of the indexers' watermark streams
// when following them. A replica slower than this is genuinely behind, and the client is better
// off retrying elsewhere.
const DEFAULT_MONOTONIC_READ_WAIT_TIMEOUT_MS: u64 = 100;
// The fullnode's default wait for finality, so that a transaction gets as long on kv-rpc as on a
// fullnode.
const DEFAULT_EXECUTE_TRANSACTION_FINALITY_TIMEOUT_MS: u64 = 90_000;
// Each simulation holds a thread of tokio's blocking pool while it runs, and the pool has 512
// threads by default. This leaves most of the pool to other blocking work.
const DEFAULT_SIMULATE_TRANSACTION_MAX_CONCURRENCY: usize = 64;
// It matches the timeout of the ledger-history methods.
const DEFAULT_SIMULATE_TRANSACTION_TIMEOUT_MS: u64 = 30_000;
// A simulation's reads are point reads and short scans, which take milliseconds. One that takes
// seconds is stuck, and the request fails rather than wait for the whole simulate timeout.
const DEFAULT_SIMULATE_TRANSACTION_READ_TIMEOUT_MS: u64 = 5_000;
// It holds the system packages of a few epochs and a few thousand user packages.
const DEFAULT_SIMULATE_TRANSACTION_PACKAGE_CACHE_BYTES: u64 = 128 * 1024 * 1024;
const DEFAULT_BITMAP_DRAIN_PROBE_ROWS: u32 = 50;
const DEFAULT_WATERMARK_BEACON_BUCKETS: NonZeroU64 = NonZeroU64::new(256).unwrap();
const DEFAULT_REQUEST_BIGTABLE_CONCURRENCY: usize = 50;
// Largest `tx_seq_digest` read size measured: reads of up to 100 keys within
// one or two buckets cost about one seek.
const DEFAULT_MAX_KEYS_PER_READ: usize = 100;
// BigTable channels kv-rpc opens at startup and keeps however idle it gets. Each channel is one
// HTTP/2 connection, which BigTable's frontend limits to about 100 concurrent streams, and the pool
// grows by only 2 channels a minute, so a burst larger than the open channels queues reads on the
// client for minutes. Measured with the full read mix on a 16-core host at CPU saturation (about
// 1,400 req/s): up to ~950 reads in flight; 40 channels served it as fast as 64, 20 added ~15%
// latency, and 10 cut throughput 7% with kv's CPU still at 80% busy.
const DEFAULT_BIGTABLE_CHANNEL_FLOOR: usize = 40;

/// Built-in per-endpoint defaults. These differ per endpoint (e.g. checkpoints
/// page smaller than transactions).
struct LedgerHistoryMethodDefaults {
    default_limit_items: u32,
    max_limit_items: u32,
    render_ahead: usize,
}

const LIST_TRANSACTIONS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    default_limit_items: 50,
    max_limit_items: 500,
    render_ahead: DEFAULT_RENDER_AHEAD,
};
const LIST_EVENTS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    default_limit_items: 50,
    max_limit_items: 1_000,
    render_ahead: DEFAULT_RENDER_AHEAD,
};
const LIST_CHECKPOINTS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    default_limit_items: 10,
    max_limit_items: 50,
    render_ahead: DEFAULT_RENDER_AHEAD,
};
const LIST_OBJECT_VERSIONS_DEFAULTS: LedgerHistoryMethodDefaults = LedgerHistoryMethodDefaults {
    default_limit_items: 50,
    max_limit_items: 1_000,
    render_ahead: DEFAULT_RENDER_AHEAD,
};

/// Per-endpoint tunables for one ledger-history list API. Every field is
/// optional and falls back to a built-in default; see
/// [`ResolvedLedgerHistoryMethodConfig`].
#[derive(Clone, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct LedgerHistoryMethodConfig {
    /// Wall-clock budget covering computation and response delivery. Defaults
    /// to `30000`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,

    /// Page size used when a request omits `limit_items`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_limit_items: Option<u32>,

    /// Upper bound a request's `limit_items` is clamped to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_limit_items: Option<u32>,

    /// Bounds admitted render tasks and retained rendered responses for this
    /// endpoint's render-ahead stage. Defaults to `4`; `1` serializes rendering
    /// with emission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub render_ahead: Option<usize>,
}

/// A [`LedgerHistoryMethodConfig`] with all defaults applied.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedLedgerHistoryMethodConfig {
    pub timeout: Duration,
    pub default_limit_items: u32,
    pub max_limit_items: u32,
    pub render_ahead: usize,
}

impl LedgerHistoryMethodConfig {
    fn resolve(
        this: Option<&LedgerHistoryMethodConfig>,
        defaults: LedgerHistoryMethodDefaults,
    ) -> ResolvedLedgerHistoryMethodConfig {
        ResolvedLedgerHistoryMethodConfig {
            timeout: Duration::from_millis(
                this.and_then(|c| c.timeout_ms)
                    .unwrap_or(DEFAULT_LEDGER_HISTORY_METHOD_TIMEOUT_MS),
            ),
            default_limit_items: this
                .and_then(|c| c.default_limit_items)
                .unwrap_or(defaults.default_limit_items),
            max_limit_items: this
                .and_then(|c| c.max_limit_items)
                .unwrap_or(defaults.max_limit_items),
            render_ahead: this
                .and_then(|c| c.render_ahead)
                .unwrap_or(defaults.render_ahead),
        }
    }
}

/// One read pipeline stage. Most stages are identified by the BigTable table
/// they read and are shared by every method that reads that table, so their
/// cost is a property of the table (e.g. object rows are large,
/// `tx_seq_digest` rows tiny) rather than the calling method. `TxCpResolve`
/// also reads `tx_seq_digest`, but has its own settings because its reads run
/// ahead of a limit they cannot see (see [`StagesConfig::tx_cp_resolve`]).
#[derive(Clone, Copy, Debug)]
pub enum PipelineStage {
    TxSeqDigest,
    TxCpResolve,
    Transactions,
    Objects,
    Checkpoints,
}

impl PipelineStage {
    /// Whether a seek on this stage is a bucket of 1,000 consecutive
    /// transactions rather than a key. Both stages read `tx_seq_digest`, whose
    /// rows for one bucket sit next to each other, so a read pays about one
    /// seek per bucket, however many of its keys it carries; they cap keys
    /// separately (`max-keys-per-read`).
    pub fn counts_buckets(self) -> bool {
        matches!(
            self,
            PipelineStage::TxSeqDigest | PipelineStage::TxCpResolve
        )
    }
}

/// Per-stage tunables. Every field is optional and falls back to a built-in
/// default; see [`ResolvedStageConfig`].
#[derive(Clone, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct StageConfig {
    /// Most seeks one read of this stage may cost. A seek is one jump to a
    /// place in the table: one per key looked up, except on `tx-seq-digest`
    /// and `tx-cp-resolve`, where the `tx_seq_digest` rows of a bucket of
    /// 1,000 consecutive transactions sit next to each other, so one seek
    /// covers a bucket however many of its keys the read carries (those
    /// stages cap keys with `max-keys-per-read`). Defaults to `25` on
    /// `tx-seq-digest`, `tx-cp-resolve` and `transactions`, `100` elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_seeks_per_read: Option<usize>,

    /// Max in-flight reads for this stage. Independent of
    /// `request_bigtable_concurrency`, which still caps total concurrent reads
    /// across all stages within a request. Defaults are stage-specific; see
    /// [`StagesConfig`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<usize>,

    /// When set, the work this stage has ready at once (a burst) is split over
    /// its free `concurrency` slots: up to one read per free slot, each
    /// costing at least this many seeks (unless the whole burst costs less)
    /// and at most `max-seeks-per-read`, so a small burst is fetched by
    /// parallel reads instead of one long multi-get. Unset, a burst goes out as
    /// the fewest reads of at most `max-seeks-per-read` seeks, except where
    /// `max-keys-per-read` ends reads early. Defaults to `4` on
    /// `tx-seq-digest`, `tx-cp-resolve` and `transactions`, unset elsewhere;
    /// on a stage with a default, set it to at least `max-seeks-per-read` to
    /// stop splitting. Applies to every stage. On `objects`, a seek is an
    /// object key the request has not already read or started reading, and
    /// one transaction's or checkpoint's objects can be divided between reads.
    /// On `transactions` it also covers the transaction reads of full-mask
    /// `list_checkpoints` and `get_checkpoint`, one key per transaction, so a
    /// checkpoint's transactions are split like any other burst, and those of
    /// `list_events`, where a seek is a transaction the request has not
    /// already read or started reading. On `checkpoints` it applies to
    /// filtered `list_checkpoints`. A read never spans a watermark, and a read
    /// that finds no free slot waits for one with its planned size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_seeks_per_split_read: Option<usize>,

    /// Most keys one read may carry, on `tx-seq-digest` and `tx-cp-resolve`
    /// only; rejected on other stages, where every key is its own seek and
    /// `max-seeks-per-read` already caps keys. A key is one `tx_seq_digest`
    /// row: one transaction, however many of its events `list_events` returns.
    /// A read ends at the last bucket boundary before this cap; a bucket is
    /// divided between reads only when it alone holds more keys, and then only
    /// between transactions. Reads aim at near-equal shares of a burst's
    /// seeks, so when this cap ends reads early, a burst can take more reads
    /// than the fewest possible, some of them costing fewer seeks than
    /// `min-seeks-per-split-read`. Defaults to `100`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_keys_per_read: Option<usize>,
}

/// A [`StageConfig`] with all defaults applied.
#[derive(Clone, Copy, Debug)]
pub struct ResolvedStageConfig {
    pub max_seeks_per_read: usize,
    pub concurrency: usize,
    pub min_seeks_per_split_read: Option<usize>,
    /// Set only on the stages whose seeks are buckets
    /// ([`PipelineStage::counts_buckets`]); elsewhere every key is a seek.
    pub max_keys_per_read: Option<usize>,
}

/// Built-in settings of one stage, used for every field its config leaves
/// unset.
struct StageDefaults {
    max_seeks_per_read: usize,
    concurrency: usize,
    min_seeks_per_split_read: Option<usize>,
}

impl StageConfig {
    fn resolve(
        this: Option<&StageConfig>,
        defaults: StageDefaults,
        counts_buckets: bool,
    ) -> ResolvedStageConfig {
        ResolvedStageConfig {
            max_seeks_per_read: this
                .and_then(|c| c.max_seeks_per_read)
                .unwrap_or(defaults.max_seeks_per_read),
            concurrency: this
                .and_then(|c| c.concurrency)
                .unwrap_or(defaults.concurrency),
            min_seeks_per_split_read: this
                .and_then(|c| c.min_seeks_per_split_read)
                .or(defaults.min_seeks_per_split_read),
            max_keys_per_read: counts_buckets.then(|| {
                this.and_then(|c| c.max_keys_per_read)
                    .unwrap_or(DEFAULT_MAX_KEYS_PER_READ)
            }),
        }
    }
}

/// Per-stage pipeline tunables, shared across the methods that run each stage.
#[derive(Clone, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct StagesConfig {
    /// Batched reads of the `tx_seq_digest` table by filtered `list_transactions`
    /// and `list_events` (sequence number -> digest). Defaults:
    /// `max-seeks-per-read` 25 (buckets), `max-keys-per-read` 100,
    /// `concurrency` 20, `min-seeks-per-split-read` 4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_seq_digest: Option<StageConfig>,

    /// Batched transaction -> checkpoint lookups of filtered `list_checkpoints`,
    /// which read the `tx_seq_digest` table (metric stage label
    /// `tx_cp_resolve`). The page limit counts checkpoints, not the
    /// transactions looked up, so lookups run ahead of it and those still in
    /// flight when the page fills are cancelled; this stage's concurrency
    /// bounds that overshoot independently of `tx_seq_digest`. The
    /// per-watermark lookups of `list_events`, `list_transactions` and filtered
    /// `list_checkpoints` share the metric label but are issued one at a time
    /// and do not use this stage.
    /// Defaults: `max-seeks-per-read` 25 (buckets), `max-keys-per-read` 100,
    /// `concurrency` 4, `min-seeks-per-split-read` 4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_cp_resolve: Option<StageConfig>,

    /// Reads of the `transactions` table (digest -> transaction body).
    /// `list_events` reads a transaction once however many of its events it
    /// returns, so its reads are sized on the transactions still to read.
    /// Defaults: `max-seeks-per-read` 25, `concurrency` 25,
    /// `min-seeks-per-split-read` 4.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transactions: Option<StageConfig>,

    /// Multi-get reads of the object rows table, `objects`, or `objects_v2` with
    /// `enable-objects-v2`. A key the request has already read, or is reading,
    /// is not read again, so reads are sized on the object keys still to read.
    /// Defaults: `max-seeks-per-read` 100, `concurrency` 50.
    ///
    /// Before those multi-gets, `BatchGetObjects` scans: one scan of the rows
    /// table per latest or `max_version` lookup, and one
    /// `object_versions_by_checkpoint` read per `at_checkpoint` lookup alone.
    /// The scans run in groups of at most `max-seeks-per-read` lookups, at most
    /// `concurrency` groups at a time. Groups are taken in order, and within
    /// the group being taken each lookup's answer moves on as its scan ends.
    /// `GetObject`'s reads use only `request-bigtable-concurrency`. Reads of
    /// `objects` share this stage's `objects` metric label, and reads of
    /// `objects_v2` have their own, `objects_v2`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub objects: Option<StageConfig>,

    /// Reads of the `checkpoints` table. Defaults: `max-seeks-per-read` 100,
    /// `concurrency` 10.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoints: Option<StageConfig>,
}

impl StagesConfig {
    fn get(&self, stage: PipelineStage) -> Option<&StageConfig> {
        match stage {
            PipelineStage::TxSeqDigest => self.tx_seq_digest.as_ref(),
            PipelineStage::TxCpResolve => self.tx_cp_resolve.as_ref(),
            PipelineStage::Transactions => self.transactions.as_ref(),
            PipelineStage::Objects => self.objects.as_ref(),
            PipelineStage::Checkpoints => self.checkpoints.as_ref(),
        }
    }

    /// Resolved tunables for one pipeline stage: each unset field takes the
    /// stage's default (see the fields of [`StagesConfig`]), and
    /// `max-keys-per-read` defaults to `100` on the two stages whose seeks are
    /// buckets.
    pub fn stage(&self, stage: PipelineStage) -> ResolvedStageConfig {
        let defaults = match stage {
            PipelineStage::TxSeqDigest => StageDefaults {
                max_seeks_per_read: 25,
                concurrency: 20,
                min_seeks_per_split_read: Some(4),
            },
            PipelineStage::TxCpResolve => StageDefaults {
                max_seeks_per_read: 25,
                concurrency: 4,
                min_seeks_per_split_read: Some(4),
            },
            PipelineStage::Transactions => StageDefaults {
                max_seeks_per_read: 25,
                concurrency: 25,
                min_seeks_per_split_read: Some(4),
            },
            PipelineStage::Objects => StageDefaults {
                max_seeks_per_read: 100,
                concurrency: 50,
                min_seeks_per_split_read: None,
            },
            PipelineStage::Checkpoints => StageDefaults {
                max_seeks_per_read: 100,
                concurrency: 10,
                min_seeks_per_split_read: None,
            },
        };
        StageConfig::resolve(self.get(stage), defaults, stage.counts_buckets())
    }
}

/// Tunables for the ledger-history list APIs. Per-endpoint knobs live in
/// the `list-*` fields; the remaining knobs are global across the filtered
/// list APIs. Every field is optional and falls back to a built-in default.
#[derive(Clone, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct LedgerHistoryConfig {
    /// Per-endpoint tunables for `list_transactions`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_transactions: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_events`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_events: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_checkpoints`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_checkpoints: Option<LedgerHistoryMethodConfig>,

    /// Per-endpoint tunables for `list_object_versions`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_object_versions: Option<LedgerHistoryMethodConfig>,

    /// Per-request evaluated-bucket budget for filtered tx-bitmap scans, shared
    /// across all DNF dimensions of one query. A query with more unique leaves
    /// than this budget is granted one bucket per leaf, so the effective budget
    /// is the larger of this value and the query's unique leaf count. It caps
    /// how many fetched buckets the eval evaluates, NOT how many bucket reads
    /// BigTable receives — at exhaustion each Bigtable-backed leaf stream may
    /// have fetched one additional bucket that is discarded rather than
    /// evaluated, so observed reads can exceed the effective budget by up to the
    /// number of Bigtable-backed leaves (at most twice
    /// `max_bitmap_filter_literals`; the synthetic tx universe key is generated
    /// in memory). Exhausting it ends the query with `SCAN_LIMIT` and a resume
    /// cursor.
    ///
    /// Defaults to `4000` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitmap_bucket_budget_tx: Option<u64>,

    /// Per-request evaluated-bucket budget for filtered event-bitmap scans. Event
    /// buckets cover far fewer source-domain positions than tx buckets, so this
    /// is tuned separately even though both default to the same number. Same
    /// fetched-vs-evaluated semantics as `bitmap_bucket_budget_tx`.
    ///
    /// Defaults to `4000` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitmap_bucket_budget_event: Option<u64>,

    /// Dead bucket rows drained from an open leaf scan per lag episode before
    /// abandoning the stream and reopening it past the gap. A fresh reopen is
    /// disabled by `0`; provably dead gaps still advance the resume cursor.
    /// This is also what a reopen counts as toward `watermark-beacon-buckets`.
    ///
    /// Defaults to `50` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitmap_drain_probe_rows: Option<u32>,

    /// How much a filtered List scan may scan without finding an item before
    /// the bitmap evaluator emits its newest scan watermark, which becomes a
    /// progress beacon. Scan work is counted in bucket rows: the rows charged
    /// to the scan budget (`bitmap-bucket-budget-*`), plus
    /// `bitmap-drain-probe-rows` for every gap catch-up step that reopened a
    /// leaf scan, since each reopen is a new BigTable read. Each beacon costs
    /// one BigTable read (`tx_cp_resolve`); items carry their own cursors, so
    /// beacons only flow while a scan crosses stretches without matches. The
    /// evaluator emits a watermark once this much work has been done since
    /// its last item or watermark; the scan's first watermark is not held
    /// back. A client cut off mid-scan can rescan more than this when it
    /// resumes: later stages merge watermarks that arrive while they still
    /// have frames ready, and items leave in chunks, so frames can trail the
    /// scan.
    ///
    /// Defaults to `256` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watermark_beacon_buckets: Option<NonZeroU64>,

    /// Maximum total filter literals (bitmap dimensions) accepted in one filtered
    /// request, across all DNF terms. Each literal becomes one bitmap leaf (a
    /// transaction filter's `AffectedAddress` literal also scans the `Sender`
    /// dimension, so it becomes two), so this bounds a single filter's scan
    /// fanout. Must not exceed either bitmap budget (see
    /// [`LedgerHistoryConfig::validate`]).
    ///
    /// Defaults to `10` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_bitmap_filter_literals: Option<usize>,

    /// Which bitmap index tables the filtered List APIs read. `v1` reads
    /// `transaction_bitmap_index` and `event_bitmap_index`, written by the
    /// `kvstore_transaction_dimensions` and `kvstore_event_dimensions` pipelines. `v2` reads
    /// `transaction_bitmap_index_v2` and `event_bitmap_index_v2`, written by the
    /// `kvstore_transaction_dimensions_v2` and `kvstore_event_dimensions_v2` pipelines. The
    /// watermarks of the pipelines that write the chosen tables bound the height of the filtered
    /// List APIs.
    ///
    /// Defaults to `v1` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitmap_schema: Option<BitmapSchema>,
}

impl LedgerHistoryConfig {
    pub fn list_transactions(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_transactions.as_ref(),
            LIST_TRANSACTIONS_DEFAULTS,
        )
    }

    pub fn list_events(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(self.list_events.as_ref(), LIST_EVENTS_DEFAULTS)
    }

    pub fn list_checkpoints(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_checkpoints.as_ref(),
            LIST_CHECKPOINTS_DEFAULTS,
        )
    }

    pub fn list_object_versions(&self) -> ResolvedLedgerHistoryMethodConfig {
        LedgerHistoryMethodConfig::resolve(
            self.list_object_versions.as_ref(),
            LIST_OBJECT_VERSIONS_DEFAULTS,
        )
    }

    pub fn bitmap_bucket_budget_tx(&self) -> u64 {
        self.bitmap_bucket_budget_tx
            .unwrap_or(DEFAULT_BITMAP_BUCKET_BUDGET_TX)
    }

    pub fn bitmap_bucket_budget_event(&self) -> u64 {
        self.bitmap_bucket_budget_event
            .unwrap_or(DEFAULT_BITMAP_BUCKET_BUDGET_EVENT)
    }
    pub fn bitmap_skip_policy(&self) -> SkipPolicy {
        SkipPolicy {
            drain_probe_rows: NonZeroU32::new(
                self.bitmap_drain_probe_rows
                    .unwrap_or(DEFAULT_BITMAP_DRAIN_PROBE_ROWS),
            ),
        }
    }

    pub fn watermark_beacon_buckets(&self) -> NonZeroU64 {
        self.watermark_beacon_buckets
            .unwrap_or(DEFAULT_WATERMARK_BEACON_BUCKETS)
    }

    pub fn max_bitmap_filter_literals(&self) -> usize {
        self.max_bitmap_filter_literals
            .unwrap_or(DEFAULT_MAX_BITMAP_FILTER_LITERALS)
    }

    pub fn bitmap_schema(&self) -> BitmapSchema {
        self.bitmap_schema.unwrap_or(BitmapSchema::V1)
    }

    /// Reject configurations that cannot make forward progress. Each filter
    /// literal becomes one bitmap leaf that must fetch at least one bucket to
    /// emit its first watermark; if a per-request budget is below the literal
    /// cap a `SCAN_LIMIT` can fire before any merged watermark reaches the wire,
    /// leaving the client a cursorless `QueryEnd` it cannot resume from. Mirrors
    /// the fullnode side's `LedgerHistoryConfig::validate`.
    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, endpoint) in [
            ("list_transactions", self.list_transactions()),
            ("list_events", self.list_events()),
            ("list_checkpoints", self.list_checkpoints()),
            ("list_object_versions", self.list_object_versions()),
        ] {
            anyhow::ensure!(
                endpoint.render_ahead > 0,
                "ledger_history.{name}.render_ahead must be greater than zero",
            );
        }
        // A limit cannot be clamped into an empty range.
        anyhow::ensure!(
            self.list_object_versions().max_limit_items > 0,
            "ledger_history.list_object_versions.max_limit_items must be greater than zero",
        );
        anyhow::ensure!(
            self.max_bitmap_filter_literals() > 0,
            "ledger_history.max_bitmap_filter_literals must be greater than zero",
        );
        anyhow::ensure!(
            self.bitmap_bucket_budget_tx() >= self.max_bitmap_filter_literals() as u64,
            "ledger_history.bitmap_bucket_budget_tx ({}) must be >= \
             max_bitmap_filter_literals ({}) so every leaf stream gets at least \
             one bucket before SCAN_LIMIT",
            self.bitmap_bucket_budget_tx(),
            self.max_bitmap_filter_literals(),
        );
        anyhow::ensure!(
            self.bitmap_bucket_budget_event() >= self.max_bitmap_filter_literals() as u64,
            "ledger_history.bitmap_bucket_budget_event ({}) must be >= \
             max_bitmap_filter_literals ({}) so every leaf stream gets at least \
             one bucket before SCAN_LIMIT",
            self.bitmap_bucket_budget_event(),
            self.max_bitmap_filter_literals(),
        );
        Ok(())
    }
}

const DEFAULT_ADDRESS: &str = "[::1]:8000";
const DEFAULT_METRICS_HOST: &str = "127.0.0.1";
const DEFAULT_METRICS_PORT: u16 = 9184;

/// Features served from alpha kvstore pipelines, which the indexer runs only when asked to.
/// Operators enable each one with its `enable-*` setting once its pipelines have been backfilled
/// from genesis. Each enabled feature adds its pipelines to the served pipelines, whose watermarks
/// bound the height of every method that reads them. A row missing below that height then means
/// the chain has no such data, rather than that the pipeline has not reached it yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlphaFeatures {
    /// Serve `GetProtocolConfig`, and `GetEpoch`'s `protocol_config`, from the
    /// [`sui_kvstore::PROTOCOL_CONFIGS_V2_PIPELINE`] table (see
    /// [`KvRpcConfig::enable_protocol_configs_v2`]).
    pub protocol_configs_v2: bool,
    /// Serve object reads bounded by a checkpoint or a version, every `ListObjectVersions`
    /// request and the running epoch's `GetEpoch.system_state` from the
    /// [`sui_kvstore::OBJECTS_V2_PIPELINE`] and
    /// [`sui_kvstore::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE`] tables, and read every other
    /// object, packages included, from `objects_v2` rather than `objects` (see
    /// [`KvRpcConfig::enable_objects_v2`]).
    pub objects_v2: bool,
}

impl AlphaFeatures {
    /// Every feature enabled.
    pub fn all() -> Self {
        Self {
            protocol_configs_v2: true,
            objects_v2: true,
        }
    }
}

/// The process-local Bigtable read cache shared by requests.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(default, rename_all = "kebab-case")]
pub struct ReadCacheConfig {
    /// Byte limit on resident rows and coverage, not on in-flight reads or response buffers.
    /// The cache uses one shard per full MiB, with a minimum of one and a maximum of 256.
    /// Shards divide the budget evenly. A row larger than its shard's share is served uncached.
    /// A partition (e.g. one object's versions or one bitmap dimension and value) is confined
    /// to a single shard. For `checkpoints`, `packages_by_checkpoint` and `system_packages`,
    /// a partition is the whole table. At 256 MiB each shard has just 1 MiB.
    /// After an in-place repair of immutable data or a certified gap, restart
    /// all affected readers once the corrected data is visible.
    /// Zero (the default) disables the cache. Without `consistent-reads`, a nonzero
    /// capacity enables immutable row reuse only, not sharing in-flight reads.
    pub capacity_bytes: usize,

    /// Assert that every read, including retries, sees every write certified by the served
    /// watermarks. Set this only when reads and all indexer writes route to the same Bigtable
    /// cluster, without failover. Neither polling watermark rows nor an app profile ID alone
    /// guarantees this. Without this guarantee (the default), a scan may reuse immutable
    /// rows, but must read the gaps between them from Bigtable.
    /// When enabled, admission and GetServiceInfo keep the highest published writer
    /// progress. Restart the reader after a watermark rewind. This setting
    /// has no effect when `capacity-bytes` is zero.
    pub consistent_reads: bool,
}

/// Root archival KV RPC config, deserialized from TOML by `--config`.
///
/// Every field is optional and falls back to a built-in default via the
/// accessors below; `instance_id` is the sole required field and is resolved by
/// the binary (it may also still be supplied by the deprecated CLI flag).
#[derive(Clone, Debug, Default, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub struct KvRpcConfig {
    /// BigTable instance id to read from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,

    /// GCP project id for the BigTable instance (defaults to the token
    /// provider's project).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_project: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_profile_id: Option<String>,

    /// Path to a GCP service account JSON key file. If unset, Application
    /// Default Credentials are used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<String>,

    /// Channel-level timeout in milliseconds for BigTable gRPC calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_channel_timeout_ms: Option<u64>,

    /// Address the gRPC server listens on. Defaults to `[::1]:8000`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,

    /// Host the Prometheus metrics server binds to. Defaults to `127.0.0.1`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_host: Option<String>,

    /// Port the Prometheus metrics server binds to. Defaults to `9184`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_port: Option<u16>,

    /// PEM TLS certificate path. TLS is enabled only when both cert and key are
    /// set and non-empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_cert: Option<String>,

    /// PEM TLS private key path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_key: Option<String>,

    /// Address a second, unencrypted gRPC listener binds to. Serves the same
    /// services as `address`, without TLS — for trusted internal callers
    /// (e.g. other in-cluster services) that should not need to negotiate
    /// TLS. A full socket address, so it can be bound to a narrower, private
    /// network interface than `address`. Unset disables this listener.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plaintext_address: Option<String>,

    /// How the `address` listener identifies each request's client IP for its `grpc_access` log
    /// lines (`RUST_LOG=info,grpc_access=debug`): `"socket-addr"` (the TCP peer, the default) or
    /// `{ x-forwarded-for = <hops> }`, where `<hops>` counts the operator's own proxies in front of
    /// this server. With `x-forwarded-for`, a request whose header is missing, has fewer entries
    /// than `<hops>`, or does not parse logs no client IP. Every line logs the raw header as
    /// `forwarded_for`, so the hop count can be read from lines logged with `"socket-addr"`. The
    /// `plaintext-address` listener always uses `"socket-addr"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id_source: Option<ClientIdSource>,

    /// BigTable channels opened at startup. Defaults to the larger of 40 and
    /// `bigtable-min-pool-size`, but at most `bigtable-max-pool-size`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_initial_pool_size: Option<usize>,

    /// Fewest BigTable channels the pool keeps when load is low. Defaults to 40, or
    /// `bigtable-initial-pool-size` or `bigtable-max-pool-size` if either is lower.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_min_pool_size: Option<usize>,

    /// Most BigTable channels the pool grows to. Defaults to 200.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_max_pool_size: Option<usize>,

    /// Detect stalled BigTable channels, quarantine them (cancelling their open
    /// requests so reads retry on other channels), and replace ones that stay
    /// unhealthy. Defaults to `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_channel_health_check: Option<bool>,

    /// Longest a BigTable ReadRows attempt may wait for its response headers
    /// or its next response message before it is retried on another channel,
    /// in milliseconds. Defaults to `5000`. It bounds each wait, not the whole
    /// read. When the final attempt exceeds it, the read fails with
    /// `DeadlineExceeded`, unless every requested row was already delivered.
    /// A stall before the headers is retried only while
    /// `bigtable-channel-timeout-ms`, which ends that wait on every attempt, is
    /// longer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_read_rows_gap_timeout_ms: Option<u64>,

    /// Attempts per BigTable ReadRows call, including the first. Defaults to
    /// `3`; `1` turns off retries, and the gap timeout still applies.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_read_rows_max_attempts: Option<u32>,

    /// Shared Bigtable read cache. Disabled by default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_read_cache: Option<ReadCacheConfig>,

    /// HTTP/2 receive window of each BigTable response stream, in bytes: the
    /// most unread data one read can hold. Defaults to `262144` (256 KiB).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_http2_stream_window_bytes: Option<u32>,

    /// HTTP/2 receive window of each BigTable connection, in bytes: the most
    /// unread data all reads on one channel can hold together. While unread
    /// data fills it, no read on that channel receives anything, so it should
    /// be at least `bigtable-http2-stream-window-bytes` times the most reads a
    /// channel carries at once. Defaults to `268435456` (256 MiB).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_http2_connection_window_bytes: Option<u32>,

    /// Most locally reset HTTP/2 streams each BigTable channel remembers so late
    /// frames on cancelled reads are ignored instead of answered with another
    /// RST_STREAM. Defaults to `2000`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_http2_max_concurrent_reset_streams: Option<usize>,

    /// How long each BigTable channel remembers a locally reset HTTP/2 stream, in
    /// milliseconds. Defaults to `10000` (10 s).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_http2_reset_stream_duration_ms: Option<u64>,

    /// Maximum library-initiated HTTP/2 error resets a BigTable channel allows
    /// over its lifetime before closing with GOAWAY (`too_many_internal_resets`).
    /// `0` disables the limit. Defaults to disabled (`0`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bigtable_http2_max_local_error_reset_streams: Option<usize>,

    /// Deprecated and ignored: the `GetServiceInfo` watermark set is the pipelines the served
    /// methods read, as the `enable-*` alpha settings choose them. Still parsed so existing
    /// config files keep loading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub watermark_pipeline: Option<Vec<String>>,

    /// Deprecated: `enable-objects-v2` serves the reads this setting once enabled. Setting it to
    /// `true` without `enable-objects-v2` fails validation, because those reads take their rows
    /// from `objects_v2`. Without this field, serde would ignore the key and such a config would
    /// start with the reads turned off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_object_at_checkpoint: Option<bool>,

    /// Serve `GetProtocolConfig`, and the `protocol_config` of `GetEpoch`, from the alpha
    /// `kvstore_protocol_configs_v2` pipeline's table, and fold that pipeline into the heights of
    /// `GetProtocolConfig` and `GetEpoch` and into the `GetServiceInfo` checkpoint height.
    /// Defaults to `false`, which rejects `GetProtocolConfig`
    /// with `Unimplemented` (`NOT_SERVED_HERE`, cause `disabled_by_config`) and computes
    /// `GetEpoch`'s `protocol_config` from the protocol configs compiled into this binary.
    ///
    /// Enable this only after `kvstore_protocol_configs_v2` has been backfilled from genesis. A
    /// protocol version below the one in force without a row is answered as one the chain never
    /// ran (`NotFound` from `GetProtocolConfig`). The version in force without a row fails
    /// `GetProtocolConfig` with `Internal`, and so does `GetEpoch` for an epoch whose version has
    /// no row when its `protocol_config.feature_flags`, `attributes` or `configs` are requested;
    /// `protocol_config.protocol_version` alone comes from the `epochs` row. Setting this flag is
    /// the operator's statement that the table is complete.
    ///
    /// If this is on but the pipeline is not running, the pipeline has no watermark and the
    /// `GetServiceInfo` height cannot be computed: `/health` reports this replica not ready, and
    /// every request bounded by the served height fails with `Unavailable`.
    ///
    /// The kvstore indexer must run a binary that supports the next protocol version before the
    /// epoch that adopts it. Otherwise the pipeline cannot write that version's row at the
    /// end-of-epoch checkpoint that decides it, and the heights of `GetProtocolConfig`,
    /// `GetEpoch` and `GetServiceInfo` stop at the checkpoint before it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_protocol_configs_v2: Option<bool>,

    /// Serve object reads from the alpha `kvstore_objects_v2` pipeline's table, whose cells are
    /// timestamped with the checkpoint that wrote them, and the reads by checkpoint from the alpha
    /// `kvstore_object_versions_by_checkpoint` index. Folds both pipelines into the heights of the
    /// methods that read them and into the `GetServiceInfo` checkpoint height. Defaults to
    /// `false`, which serves only latest and exact-version `GetObject` and `BatchGetObjects`
    /// reads, from the `objects` table, and rejects the rest of the requests listed here with
    /// `Unimplemented` (`NOT_SERVED_HERE`, cause `disabled_by_config`).
    ///
    /// With this on, every object row `GetObject`, `BatchGetObjects` and `ListObjectVersions` read
    /// comes from `objects_v2`, and every read that resolves to a deletion or wrap describes it
    /// with `OBJECT_REMOVED`. A `max_version` read, with or without `at_checkpoint`, is one scan
    /// whose timestamp-range filter hides rows written above the served height, followed by a
    /// check that the selected row was written by `at_checkpoint`. A `version` read with
    /// `at_checkpoint` is one multi-get, followed by a check of the checkpoint that wrote the
    /// row. A read with `at_checkpoint` alone finds its version in the versions index, then reads
    /// that row: a scan of `objects_v2` would read every version written after the checkpoint.
    /// `ListObjectVersions` (bounded by `end_checkpoint - 1`, or by the served height when it is
    /// unset) finds its window's edges in the versions index and lists the rows between them.
    /// The running epoch's `GetEpoch.system_state` is read from `objects_v2`, one read per object.
    /// The objects of every other method, and the packages that `GetPackage` and the package
    /// resolver load, come from `objects_v2` too. kv-rpc then neither reads the `objects` table
    /// nor waits for `kvstore_objects`, so that pipeline can stop and its table can be dropped.
    /// Latest and exact-version reads are bounded by the served height too, one read of
    /// `objects_v2` each, so no answer holds a version written above its
    /// `x-sui-checkpoint-height`. Without this flag, they read the newest rows of `objects`.
    ///
    /// A latest or `max_version` read scans, on the BigTable server, every version of its object
    /// written above the served height before the row that answers it. `GetObject`'s served
    /// height is the lower watermark of `kvstore_objects_v2` and
    /// `kvstore_object_versions_by_checkpoint`, so while the index lags, each such read of an
    /// object that changes every checkpoint, like the Clock, scans one row per checkpoint of lag.
    /// Alert on lag between the two pipelines.
    ///
    /// Enable this only after both pipelines have been backfilled from genesis. A version missing
    /// from `objects_v2` reads as one that does not exist (`NotFound`), and a missing tombstone
    /// makes a read resolve to the version before the removal. An `at_checkpoint` read whose
    /// version the index names but `objects_v2` lacks is `Internal`. The versions index has no restore
    /// floor, so an object unchanged since before its first checkpoint would wrongly read as
    /// `NotFound` at a checkpoint. The server cannot check this: a backfill run as a separate
    /// task writes its own watermark row, so a main pipeline's `reader_lo` does not say whether
    /// history is complete. Setting this flag is the operator's statement that it is.
    ///
    /// If this is on but either pipeline is not running, that pipeline has no watermark and the
    /// `GetServiceInfo` height cannot be computed: `/health` reports this replica not ready, and
    /// every request bounded by the served height fails with `Unavailable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_objects_v2: Option<bool>,

    /// Serve `ExecuteTransaction` by submitting each transaction to validators with a transaction
    /// driver. Startup reads the system state of the genesis epoch and of the latest epoch from
    /// the `epochs` table, and fails if either is missing. The driver connects to the latest
    /// epoch's validators and moves to the committee of each later epoch once this instance serves
    /// it. It also pings every validator about every 15 seconds to rank them by latency, so this
    /// instance must be able to reach every validator.
    ///
    /// When off, `ExecuteTransaction` answers `Unimplemented` (`NOT_SERVED_HERE`, cause
    /// `disabled_by_config`). Defaults to `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_execute_transaction: Option<bool>,

    /// How long `ExecuteTransaction` waits for a transaction to reach finality, across every
    /// submission attempt, before it answers `Unavailable`. Must be greater than zero.
    ///
    /// Defaults to `90000` (90 seconds), as on a fullnode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execute_transaction_finality_timeout_ms: Option<u64>,

    /// Serve `SimulateTransaction`, which runs each transaction in the Move VM against the objects
    /// in BigTable at the request's served checkpoint. It needs `enable-objects-v2`: latest reads
    /// scan `objects_v2` with contents, bounded by the served checkpoint. Even with caching
    /// off, the table must include all versions and tombstones through that checkpoint, and
    /// every read must see those writes. Route reads and writers to the same cluster without
    /// failover: a lagging replica can return a spent version instead of its deletion.
    /// Gas selection from owned coins is not served: a request that needs it answers
    /// `Unimplemented` (`NOT_SERVED_HERE`, cause `no_rpc_indexes`). This binary must support the
    /// protocol version of the served epoch. A config that turns it on without
    /// `enable-objects-v2` fails validation.
    ///
    /// When off, `SimulateTransaction` answers `Unimplemented` (`NOT_SERVED_HERE`, cause
    /// `disabled_by_config`). Defaults to `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_simulate_transaction: Option<bool>,

    /// How many `SimulateTransaction` requests may run at once. Each holds a thread of tokio's
    /// blocking pool while it runs, and later requests wait for one to finish. Must be greater
    /// than zero and at most `usize::MAX >> 3`, the most permits a tokio semaphore holds.
    ///
    /// Defaults to `64`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulate_transaction_max_concurrency: Option<usize>,

    /// How long a `SimulateTransaction` request may take, from the time it starts to wait for its
    /// turn to run. A request that does not start in that time answers `Unavailable`, and one that
    /// runs past it answers `DeadlineExceeded`. Must be greater than zero.
    ///
    /// Defaults to `30000` (30 seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulate_transaction_timeout_ms: Option<u64>,

    /// How long one BigTable read of a simulation may take before the request answers
    /// `Unavailable`. Must be greater than zero.
    ///
    /// Defaults to `5000` (5 seconds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulate_transaction_read_timeout_ms: Option<u64>,

    /// The size, in bytes of module bytecode, of the shared cache of immutable user packages.
    /// System packages can change in place and use the checkpoint-bounded latest object path.
    /// Without a reusable version mapping, a scan at a higher checkpoint fetches the full
    /// package again even if its version is unchanged.
    ///
    /// Defaults to `134217728` (128 MiB).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulate_transaction_package_cache_bytes: Option<u64>,

    /// Separate byte budget for simulation latest-version mappings, tombstones, negative
    /// results and recent change history. Contents use the Bigtable read cache's budget.
    /// Zero or unset disables it. Requires simulation, a nonzero consistent Bigtable read
    /// cache and `indexer-urls`. Enable `enable-object-version-stream` on the writers.
    /// All writers must index the same complete, immutable history. Disable and clear
    /// affected caches before a rewind, repair, or change of chain or index semantics.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulate_transaction_version_cache_bytes: Option<usize>,

    /// Whether a `SimulateTransaction` request reads the objects and packages that it names
    /// concurrently, before its simulation runs, instead of one at a time as the simulation needs
    /// them. Turning it off changes no answer, only how long a request takes and which BigTable
    /// reads it makes.
    ///
    /// Defaults to `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub simulate_transaction_prefetch: Option<bool>,

    /// Tunables for the ledger-history list APIs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ledger_history: Option<LedgerHistoryConfig>,

    /// Per-request semaphore capacity gating downstream BigTable reads, shared by
    /// the point-get and list APIs. Bitmap scans are not gated by this; their
    /// fanout is bounded by `ledger_history.max_bitmap_filter_literals`.
    ///
    /// Defaults to `50` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_bigtable_concurrency: Option<usize>,

    /// How long a request carrying `x-sui-min-checkpoint` waits for this replica's watermark to
    /// reach the requested checkpoint before being told to retry elsewhere. Applies to every method;
    /// requests without that header never wait.
    ///
    /// Defaults to `100` if not specified.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monotonic_read_wait_timeout_ms: Option<u64>,

    /// gRPC URLs of kvstore indexers (for example `http://kvstore-1-grpc:7001`, the address an
    /// indexer serves with `--rpc-listen-address`) whose watermark streams set the checkpoint this
    /// instance serves. Each must be a plaintext `http://` URL with a host; startup fails
    /// otherwise. Follow every indexer concurrently. When `simulate-transaction-version-cache-bytes`
    /// is enabled, apply changes from any writer covering the next checkpoint before advancing
    /// version progress. Each method is served up to the lowest of the highest durable watermarks
    /// across the served pipelines it reads. Bigtable's watermark rows are then never read: while
    /// every stream is down, the served watermarks keep their last values until a stream delivers
    /// again. Unset or empty polls Bigtable's watermark rows instead.
    ///
    /// This instance must read from the same Bigtable cluster that every listed indexer writes to:
    /// its app profile must route reads to the cluster the indexers' app profile writes to. A
    /// streamed watermark means the indexer's rows are durable in the cluster it wrote them to, and
    /// Bigtable replicates them to other clusters only later, so a read routed to another cluster
    /// can miss rows below the served checkpoint. Polling reads the watermark rows through this
    /// instance's own app profile, but that alone does not ensure visibility of the indexed rows.
    ///
    /// Requests that depend on the served checkpoint are answered `Unavailable`, and `/health`
    /// answers 503, until every served pipeline has a watermark. An indexer's first response holds
    /// every pipeline it runs that had a readable stored watermark row when it started or has
    /// advanced since, so the first response from an indexer that runs every served pipeline is
    /// enough, even during a chain halt. A served pipeline that no listed indexer runs keeps this
    /// instance unavailable, and is named in a warning. In either mode `/health` reports readiness,
    /// answering 503 until the instance knows its served checkpoint: use it for a readiness probe,
    /// not a liveness probe, which would restart an instance that is still waiting for watermarks.
    ///
    /// Streamed watermarks carry no `reader_lo`, so this mode assumes no pipeline has pruned past
    /// its watermark; the kvstore does not prune.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indexer_urls: Option<Vec<String>>,

    /// Per-table-stage read pipeline tunables (read sizes and fan-out
    /// concurrency), shared by the point-get and list APIs. Bounded by
    /// `request_bigtable_concurrency` at runtime, which remains the request-wide
    /// read ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stages: Option<StagesConfig>,
}

impl KvRpcConfig {
    /// Deserialize a [`KvRpcConfig`] from a TOML file.
    pub fn load_toml(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        toml::from_str(&contents)
            .with_context(|| format!("failed to parse TOML config file {}", path.display()))
    }

    /// Deserialize a [`KvRpcConfig`] from a YAML file accepted by the deprecated
    /// `--config-path` flag.
    pub fn load_yaml(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        serde_yaml::from_str(&contents)
            .with_context(|| format!("failed to parse YAML config file {}", path.display()))
    }

    /// Render the JSON Schema for the config file (backs the `--config-schema`
    /// flag). Field descriptions are pulled from the `///` doc comments above,
    /// so this is the single source of truth for the file format.
    pub fn schema_json() -> anyhow::Result<String> {
        let schema = schemars::schema_for!(KvRpcConfig);
        Ok(serde_json::to_string_pretty(&schema)?)
    }

    pub fn address(&self) -> &str {
        self.address.as_deref().unwrap_or(DEFAULT_ADDRESS)
    }

    pub fn plaintext_address(&self) -> Option<&str> {
        self.plaintext_address.as_deref()
    }

    pub fn client_id_source(&self) -> ClientIdSource {
        self.client_id_source.clone().unwrap_or_default()
    }

    pub fn metrics_host(&self) -> &str {
        self.metrics_host.as_deref().unwrap_or(DEFAULT_METRICS_HOST)
    }

    pub fn metrics_port(&self) -> u16 {
        self.metrics_port.unwrap_or(DEFAULT_METRICS_PORT)
    }

    pub fn channel_timeout(&self) -> Option<Duration> {
        self.bigtable_channel_timeout_ms.map(Duration::from_millis)
    }

    /// The alpha-pipeline features the `enable-*` settings turn on.
    pub fn alpha_features(&self) -> AlphaFeatures {
        AlphaFeatures {
            protocol_configs_v2: self.enable_protocol_configs_v2.unwrap_or(false),
            objects_v2: self.enable_objects_v2.unwrap_or(false),
        }
    }

    /// Whether to serve `ExecuteTransaction` (see `enable-execute-transaction`).
    pub fn enable_execute_transaction(&self) -> bool {
        self.enable_execute_transaction.unwrap_or(false)
    }

    pub fn execute_transaction_finality_timeout(&self) -> Duration {
        Duration::from_millis(
            self.execute_transaction_finality_timeout_ms
                .unwrap_or(DEFAULT_EXECUTE_TRANSACTION_FINALITY_TIMEOUT_MS),
        )
    }

    /// Whether to serve `SimulateTransaction` (see `enable-simulate-transaction`).
    pub fn enable_simulate_transaction(&self) -> bool {
        self.enable_simulate_transaction.unwrap_or(false)
    }

    pub fn simulate_transaction_max_concurrency(&self) -> usize {
        self.simulate_transaction_max_concurrency
            .unwrap_or(DEFAULT_SIMULATE_TRANSACTION_MAX_CONCURRENCY)
    }

    pub fn simulate_transaction_timeout(&self) -> Duration {
        Duration::from_millis(
            self.simulate_transaction_timeout_ms
                .unwrap_or(DEFAULT_SIMULATE_TRANSACTION_TIMEOUT_MS),
        )
    }

    pub fn simulate_transaction_read_timeout(&self) -> Duration {
        Duration::from_millis(
            self.simulate_transaction_read_timeout_ms
                .unwrap_or(DEFAULT_SIMULATE_TRANSACTION_READ_TIMEOUT_MS),
        )
    }

    pub fn simulate_transaction_package_cache_bytes(&self) -> u64 {
        self.simulate_transaction_package_cache_bytes
            .unwrap_or(DEFAULT_SIMULATE_TRANSACTION_PACKAGE_CACHE_BYTES)
    }

    pub fn simulate_transaction_prefetch(&self) -> bool {
        self.simulate_transaction_prefetch.unwrap_or(true)
    }

    /// How [`crate::KvRpcServer::start_service`] serves `SimulateTransaction`, or `None` if this
    /// replica does not serve it.
    pub fn simulate_transaction_config(&self) -> Option<SimulateTransactionConfig> {
        self.enable_simulate_transaction()
            .then(|| SimulateTransactionConfig {
                max_concurrency: self.simulate_transaction_max_concurrency(),
                timeout: self.simulate_transaction_timeout(),
                read_timeout: self.simulate_transaction_read_timeout(),
                package_cache_bytes: self.simulate_transaction_package_cache_bytes(),
                prefetch: self.simulate_transaction_prefetch(),
            })
    }

    /// TLS identity, when both cert and key are set and non-empty.
    pub fn tls_identity(&self) -> anyhow::Result<Option<tonic::transport::Identity>> {
        let (Some(cert), Some(key)) = (self.tls_cert.as_deref(), self.tls_key.as_deref()) else {
            return Ok(None);
        };
        if cert.is_empty() || key.is_empty() {
            return Ok(None);
        }
        Ok(Some(tonic::transport::Identity::from_pem(
            std::fs::read(cert)?,
            std::fs::read(key)?,
        )))
    }

    pub fn pool_config(&self) -> PoolConfig {
        let base = PoolConfig::default();
        let max_pool_size = self.bigtable_max_pool_size.unwrap_or(base.max_pool_size);
        let channel_floor = DEFAULT_BIGTABLE_CHANNEL_FLOOR.min(max_pool_size);
        let min_pool_size = self.bigtable_min_pool_size.unwrap_or_else(|| {
            self.bigtable_initial_pool_size
                .map_or(channel_floor, |initial| initial.min(channel_floor))
        });
        PoolConfig {
            initial_pool_size: self
                .bigtable_initial_pool_size
                .unwrap_or(channel_floor.max(min_pool_size).min(max_pool_size)),
            min_pool_size,
            max_pool_size,
            health_check: base
                .health_check
                .filter(|_| self.bigtable_channel_health_check.unwrap_or(true)),
            http2_stream_window_bytes: self
                .bigtable_http2_stream_window_bytes
                .unwrap_or(base.http2_stream_window_bytes),
            http2_connection_window_bytes: self
                .bigtable_http2_connection_window_bytes
                .unwrap_or(base.http2_connection_window_bytes),
            http2_max_concurrent_reset_streams: self
                .bigtable_http2_max_concurrent_reset_streams
                .unwrap_or(base.http2_max_concurrent_reset_streams),
            http2_reset_stream_duration: self
                .bigtable_http2_reset_stream_duration_ms
                .map(Duration::from_millis)
                .unwrap_or(base.http2_reset_stream_duration),
            http2_max_local_error_reset_streams: match self
                .bigtable_http2_max_local_error_reset_streams
            {
                None => base.http2_max_local_error_reset_streams,
                Some(0) => None,
                Some(limit) => Some(limit),
            },
            ..base
        }
    }

    pub fn read_cache(&self) -> ReadCacheConfig {
        self.bigtable_read_cache.unwrap_or_default()
    }

    pub fn read_rows_retry(&self) -> ReadRowsRetryConfig {
        let base = ReadRowsRetryConfig::default();
        ReadRowsRetryConfig {
            gap_timeout: self
                .bigtable_read_rows_gap_timeout_ms
                .map_or(base.gap_timeout, Duration::from_millis),
            max_attempts: self
                .bigtable_read_rows_max_attempts
                .unwrap_or(base.max_attempts),
        }
    }

    pub fn ledger_history(&self) -> LedgerHistoryConfig {
        self.ledger_history.clone().unwrap_or_default()
    }

    pub fn request_bigtable_concurrency(&self) -> usize {
        self.request_bigtable_concurrency
            .unwrap_or(DEFAULT_REQUEST_BIGTABLE_CONCURRENCY)
    }

    pub fn monotonic_read_wait_timeout(&self) -> Duration {
        Duration::from_millis(
            self.monotonic_read_wait_timeout_ms
                .unwrap_or(DEFAULT_MONOTONIC_READ_WAIT_TIMEOUT_MS),
        )
    }

    pub fn stages(&self) -> StagesConfig {
        self.stages.clone().unwrap_or_default()
    }

    /// Where this instance learns how far the data in Bigtable goes: the watermark streams of the
    /// indexers in `indexer-urls` when it lists any, else Bigtable's watermark rows.
    pub fn watermark_source(&self) -> WatermarkSource {
        match self.indexer_urls.as_deref() {
            Some(urls) if !urls.is_empty() => {
                match self
                    .simulate_transaction_version_cache_bytes
                    .unwrap_or_default()
                {
                    0 => WatermarkSource::IndexerStreams(urls.to_vec()),
                    capacity_bytes => WatermarkSource::ObjectVersionStreams {
                        urls: urls.to_vec(),
                        capacity_bytes,
                    },
                }
            }
            _ => WatermarkSource::Bigtable,
        }
    }

    /// Reject configurations that cannot make forward progress. Validates the
    /// shared read-pipeline knobs (concurrency and per-stage chunk/fan-out) and
    /// delegates to [`LedgerHistoryConfig::validate`] for the list-API knobs.
    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(plaintext) = self.plaintext_address() {
            anyhow::ensure!(
                plaintext != self.address(),
                "plaintext_address must differ from address",
            );
        }
        anyhow::ensure!(
            self.request_bigtable_concurrency() > 0,
            "request_bigtable_concurrency must be greater than zero",
        );
        anyhow::ensure!(
            !self.execute_transaction_finality_timeout().is_zero(),
            "execute_transaction_finality_timeout_ms must be greater than zero",
        );
        anyhow::ensure!(
            self.simulate_transaction_max_concurrency() > 0,
            "simulate_transaction_max_concurrency must be greater than zero",
        );
        // A tokio semaphore panics when it is given more permits.
        anyhow::ensure!(
            self.simulate_transaction_max_concurrency() <= tokio::sync::Semaphore::MAX_PERMITS,
            "simulate_transaction_max_concurrency must be at most {}",
            tokio::sync::Semaphore::MAX_PERMITS,
        );
        anyhow::ensure!(
            !self.simulate_transaction_timeout().is_zero(),
            "simulate_transaction_timeout_ms must be greater than zero",
        );
        anyhow::ensure!(
            !self.simulate_transaction_read_timeout().is_zero(),
            "simulate_transaction_read_timeout_ms must be greater than zero",
        );
        anyhow::ensure!(
            !self.enable_simulate_transaction() || self.alpha_features().objects_v2,
            "enable_simulate_transaction requires enable_objects_v2, whose tables hold each object \
             a simulation reads and its version at each checkpoint",
        );
        self.read_rows_retry().validate(self.channel_timeout())?;
        self.pool_config().validate()?;
        if let Some(bytes) = self
            .simulate_transaction_version_cache_bytes
            .filter(|n| *n > 0)
        {
            anyhow::ensure!(
                self.enable_simulate_transaction(),
                "simulate-transaction-version-cache-bytes requires enable-simulate-transaction"
            );
            crate::indexer_streams::validate_version_streams(
                self.indexer_urls.as_deref().unwrap_or_default(),
                bytes,
                &self.read_cache(),
                self.alpha_features(),
            )?;
        }
        let stages = self.stages();
        for stage in [
            PipelineStage::TxSeqDigest,
            PipelineStage::TxCpResolve,
            PipelineStage::Transactions,
            PipelineStage::Objects,
            PipelineStage::Checkpoints,
        ] {
            let resolved = stages.stage(stage);
            anyhow::ensure!(
                resolved.max_seeks_per_read > 0,
                "stages.{stage:?} max_seeks_per_read must be greater than zero",
            );
            anyhow::ensure!(
                resolved.concurrency > 0,
                "stages.{stage:?} concurrency must be greater than zero",
            );
            anyhow::ensure!(
                resolved.min_seeks_per_split_read != Some(0),
                "stages.{stage:?} min_seeks_per_split_read must be greater than zero",
            );
            anyhow::ensure!(
                resolved.max_keys_per_read != Some(0),
                "stages.{stage:?} max_keys_per_read must be greater than zero",
            );
            anyhow::ensure!(
                stage.counts_buckets()
                    || stages
                        .get(stage)
                        .is_none_or(|c| c.max_keys_per_read.is_none()),
                "stages.{stage:?} max_keys_per_read applies only to stages whose seeks are \
                 buckets (TxSeqDigest, TxCpResolve)",
            );
        }
        anyhow::ensure!(
            self.enable_object_at_checkpoint != Some(true) || self.alpha_features().objects_v2,
            "enable-object-at-checkpoint is deprecated: set enable-objects-v2, which serves reads \
             by checkpoint from the objects_v2 table, once kvstore_objects_v2 and \
             kvstore_object_versions_by_checkpoint are backfilled",
        );
        self.ledger_history().validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::served_watermarks::ServedPipelines;
    use sui_kvstore::PROTOCOL_CONFIGS_V2_PIPELINE;

    /// The names of the pipelines a replica configured by `cfg` serves.
    fn served_names(cfg: &KvRpcConfig) -> Vec<&'static str> {
        ServedPipelines::new(cfg.ledger_history().bitmap_schema(), cfg.alpha_features())
            .names()
            .collect()
    }

    #[test]
    fn validate_rejects_budget_below_literal_cap() {
        // Per-request budgets must be at least the accepted-literal cap, so
        // every leaf bitmap stream gets a bucket fetch before SCAN_LIMIT.
        let mut cfg = LedgerHistoryConfig {
            max_bitmap_filter_literals: Some(10),
            bitmap_bucket_budget_tx: Some(5),
            bitmap_bucket_budget_event: Some(10),
            ..Default::default()
        };
        let err = cfg.validate().expect_err("budget < literal cap must fail");
        assert!(
            err.to_string().contains("bitmap_bucket_budget_tx"),
            "error mentions the tx budget: {err}"
        );

        cfg.bitmap_bucket_budget_tx = Some(10);
        cfg.bitmap_bucket_budget_event = Some(9);
        let err = cfg.validate().expect_err("budget < literal cap must fail");
        assert!(
            err.to_string().contains("bitmap_bucket_budget_event"),
            "error mentions the event budget: {err}"
        );

        cfg.bitmap_bucket_budget_event = Some(10);
        cfg.validate()
            .expect("equal budget and literal cap is valid");
    }

    #[test]
    fn validate_accepts_defaults() {
        LedgerHistoryConfig::default().validate().unwrap();
        assert_eq!(
            LedgerHistoryConfig::default()
                .list_checkpoints()
                .render_ahead,
            4
        );
        assert_eq!(
            LedgerHistoryConfig::default()
                .list_transactions()
                .render_ahead,
            4
        );
        assert_eq!(LedgerHistoryConfig::default().list_events().render_ahead, 4);
    }

    #[test]
    fn stage_override_wins_and_siblings_default() {
        let yaml = r#"
stages:
  objects:
    concurrency: 4
  transactions:
    max-seeks-per-read: 50
  tx-cp-resolve:
    concurrency: 3
  tx-seq-digest:
    max-keys-per-read: 40
"#;
        let cfg: KvRpcConfig = serde_yaml::from_str(yaml).unwrap();
        let stages = cfg.stages();

        let objects = stages.stage(PipelineStage::Objects);
        assert_eq!(objects.concurrency, 4);
        // Unset sibling fields on the same stage fall back to its defaults.
        assert_eq!(objects.max_seeks_per_read, 100);
        assert_eq!(objects.min_seeks_per_split_read, None);

        let transactions = stages.stage(PipelineStage::Transactions);
        assert_eq!(transactions.max_seeks_per_read, 50);
        assert_eq!(transactions.concurrency, 25);
        assert_eq!(transactions.min_seeks_per_split_read, Some(4));

        // Untouched stage is fully default.
        let checkpoints = stages.stage(PipelineStage::Checkpoints);
        assert_eq!(checkpoints.max_seeks_per_read, 100);
        assert_eq!(checkpoints.concurrency, 10);

        // ListCheckpoints' lookup stage is configured apart from the
        // `tx_seq_digest` stage that reads the same table.
        let tx_cp_resolve = stages.stage(PipelineStage::TxCpResolve);
        assert_eq!(tx_cp_resolve.concurrency, 3);
        assert_eq!(tx_cp_resolve.max_seeks_per_read, 25);
        assert_eq!(tx_cp_resolve.min_seeks_per_split_read, Some(4));
        assert_eq!(stages.stage(PipelineStage::TxSeqDigest).concurrency, 20);

        // Stages whose seeks are buckets cap the keys per read (default 100);
        // on the others every key is a seek, so there is no separate key cap.
        assert_eq!(tx_cp_resolve.max_keys_per_read, Some(100));
        assert_eq!(
            stages.stage(PipelineStage::TxSeqDigest).max_keys_per_read,
            Some(40)
        );
        assert_eq!(transactions.max_keys_per_read, None);

        cfg.validate().unwrap();
    }

    #[test]
    fn validate_rejects_zero_stage_knob() {
        let cfg = KvRpcConfig {
            stages: Some(StagesConfig {
                objects: Some(StageConfig {
                    max_seeks_per_read: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("zero max_seeks_per_read must fail");
        assert!(err.to_string().contains("max_seeks_per_read"), "{err}");

        let cfg = KvRpcConfig {
            stages: Some(StagesConfig {
                transactions: Some(StageConfig {
                    concurrency: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg.validate().expect_err("zero concurrency must fail");
        assert!(err.to_string().contains("concurrency"), "{err}");

        let cfg = KvRpcConfig {
            stages: Some(StagesConfig {
                tx_seq_digest: Some(StageConfig {
                    min_seeks_per_split_read: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("zero min_seeks_per_split_read must fail");
        assert!(
            err.to_string().contains("min_seeks_per_split_read"),
            "{err}"
        );

        let cfg = KvRpcConfig {
            stages: Some(StagesConfig {
                tx_cp_resolve: Some(StageConfig {
                    max_keys_per_read: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("zero max_keys_per_read must fail");
        assert!(err.to_string().contains("max_keys_per_read"), "{err}");
    }

    #[test]
    fn validate_rejects_max_keys_per_read_on_stage_counting_keys() {
        let cfg = KvRpcConfig {
            stages: Some(StagesConfig {
                transactions: Some(StageConfig {
                    max_keys_per_read: Some(50),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("max_keys_per_read on a stage whose seeks are keys must fail");
        assert!(err.to_string().contains("max_keys_per_read"), "{err}");
    }

    #[test]
    fn validate_accepts_min_seeks_per_split_read_on_objects() {
        let cfg = KvRpcConfig {
            stages: Some(StagesConfig {
                objects: Some(StageConfig {
                    min_seeks_per_split_read: Some(4),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        cfg.validate().unwrap();
        assert_eq!(
            cfg.stages()
                .stage(PipelineStage::Objects)
                .min_seeks_per_split_read,
            Some(4)
        );
    }

    #[test]
    fn validate_rejects_zero_render_ahead() {
        let cfg = LedgerHistoryConfig {
            list_events: Some(LedgerHistoryMethodConfig {
                render_ahead: Some(0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("zero render_ahead must fail validation");
        assert!(
            err.to_string()
                .contains("ledger_history.list_events.render_ahead"),
            "{err}"
        );
    }

    #[test]
    fn plaintext_address_disabled_by_default() {
        let cfg = KvRpcConfig::default();
        assert_eq!(cfg.plaintext_address(), None);
        cfg.validate().unwrap();
    }

    #[test]
    fn plaintext_address_parses_from_toml() {
        let config_toml = r#"
instance-id = "my-instance"
address = "[::]:8000"
plaintext-address = "127.0.0.1:8001"
"#;
        let cfg: KvRpcConfig = toml::from_str(config_toml).unwrap();
        assert_eq!(cfg.plaintext_address(), Some("127.0.0.1:8001"));
        cfg.validate().unwrap();
    }

    #[test]
    fn client_id_source_parses_from_toml() {
        let cfg = KvRpcConfig::default();
        assert!(matches!(cfg.client_id_source(), ClientIdSource::SocketAddr));

        let config_toml = r#"
instance-id = "my-instance"
client-id-source = { x-forwarded-for = 2 }
"#;
        let cfg: KvRpcConfig = toml::from_str(config_toml).unwrap();
        assert!(matches!(
            cfg.client_id_source(),
            ClientIdSource::XForwardedFor(2)
        ));
    }

    #[test]
    fn schema_describes_client_id_source() {
        let schema = KvRpcConfig::schema_json().unwrap();
        assert!(schema.contains("\"socket-addr\""), "{schema}");
        assert!(schema.contains("\"x-forwarded-for\""), "{schema}");
    }

    #[test]
    fn validate_rejects_plaintext_address_equal_to_address() {
        let cfg = KvRpcConfig {
            address: Some("[::]:8000".to_string()),
            plaintext_address: Some("[::]:8000".to_string()),
            ..Default::default()
        };
        let err = cfg
            .validate()
            .expect_err("plaintext_address == address must fail");
        assert!(err.to_string().contains("plaintext_address"), "{err}");
    }

    #[test]
    fn bigtable_channel_floor_defaults_yield_to_configured_sizes() {
        let pool = KvRpcConfig::default().pool_config();
        assert_eq!((pool.initial_pool_size, pool.min_pool_size), (40, 40));
        assert_eq!(pool.max_pool_size, 200);

        let config_toml = r#"
bigtable-initial-pool-size = 8
bigtable-min-pool-size = 4
"#;
        let pool = toml::from_str::<KvRpcConfig>(config_toml)
            .unwrap()
            .pool_config();
        assert_eq!((pool.initial_pool_size, pool.min_pool_size), (8, 4));

        // A minimum above the default floor also sets where the pool starts.
        let pool = toml::from_str::<KvRpcConfig>("bigtable-min-pool-size = 60")
            .unwrap()
            .pool_config();
        assert_eq!((pool.initial_pool_size, pool.min_pool_size), (60, 60));

        // A smaller starting size also sets the minimum, and a smaller minimum leaves the start
        // at the floor.
        let pool = toml::from_str::<KvRpcConfig>("bigtable-initial-pool-size = 8")
            .unwrap()
            .pool_config();
        assert_eq!((pool.initial_pool_size, pool.min_pool_size), (8, 8));
        let pool = toml::from_str::<KvRpcConfig>("bigtable-min-pool-size = 4")
            .unwrap()
            .pool_config();
        assert_eq!((pool.initial_pool_size, pool.min_pool_size), (40, 4));

        // A pool capped below the default floor starts and stays at its cap.
        let pool = toml::from_str::<KvRpcConfig>("bigtable-max-pool-size = 16")
            .unwrap()
            .pool_config();
        assert_eq!(
            (
                pool.initial_pool_size,
                pool.min_pool_size,
                pool.max_pool_size
            ),
            (16, 16, 16)
        );
    }

    #[test]
    fn bigtable_http2_reset_stream_config_overrides_defaults() {
        let defaults = KvRpcConfig::default().pool_config();
        assert_eq!(defaults.http2_max_concurrent_reset_streams, 2_000);
        assert_eq!(
            defaults.http2_reset_stream_duration,
            Duration::from_secs(10)
        );
        assert_eq!(defaults.http2_max_local_error_reset_streams, None);

        let cfg: KvRpcConfig = toml::from_str(
            r#"
bigtable-http2-max-concurrent-reset-streams = 500
bigtable-http2-reset-stream-duration-ms = 2500
bigtable-http2-max-local-error-reset-streams = 1024
"#,
        )
        .unwrap();
        let pool = cfg.pool_config();
        assert_eq!(pool.http2_max_concurrent_reset_streams, 500);
        assert_eq!(
            pool.http2_reset_stream_duration,
            Duration::from_millis(2_500)
        );
        assert_eq!(pool.http2_max_local_error_reset_streams, Some(1024));

        let disabled: KvRpcConfig =
            toml::from_str("bigtable-http2-max-local-error-reset-streams = 0").unwrap();
        assert_eq!(
            disabled.pool_config().http2_max_local_error_reset_streams,
            None
        );
    }

    #[test]
    fn partial_toml_falls_back_to_defaults() {
        // Only one endpoint is customized; everything else must resolve to defaults.
        let config_toml = r#"
instance-id = "my-instance"

[ledger-history]
bitmap-bucket-budget-tx = 2048

[ledger-history.list-transactions]
max-limit-items = 7
render-ahead = 3
"#;
        let cfg: KvRpcConfig = toml::from_str(config_toml).unwrap();
        assert_eq!(cfg.instance_id.as_deref(), Some("my-instance"));
        assert_eq!(cfg.address(), DEFAULT_ADDRESS);
        assert_eq!(cfg.metrics_port(), DEFAULT_METRICS_PORT);

        let lh = cfg.ledger_history();
        assert_eq!(lh.list_transactions().max_limit_items, 7);
        // Untouched sibling falls back to the per-endpoint default.
        assert_eq!(lh.list_transactions().default_limit_items, 50);
        assert_eq!(lh.bitmap_bucket_budget_tx(), 2048);
        assert_eq!(lh.list_transactions().render_ahead, 3);
        assert_eq!(lh.list_events().render_ahead, 4);
        assert_eq!(lh.bitmap_bucket_budget_event(), 4000);
        lh.validate().unwrap();
    }

    #[test]
    fn bitmap_schema_selects_the_bitmap_pipelines_that_bound_the_height() {
        let v1 = KvRpcConfig::default();
        v1.validate().unwrap();
        let v1_pipelines = served_names(&v1);

        let v2: KvRpcConfig =
            serde_yaml::from_str("ledger-history:\n  bitmap-schema: v2\n").unwrap();
        v2.validate().unwrap();
        let v2_pipelines = served_names(&v2);

        for (pipeline, in_v1, in_v2) in [
            ("kvstore_tx_seq_digest", true, true),
            // `ListSystemPackages` reads the `system_packages` table.
            (sui_kvstore::SYSTEM_PACKAGES_PIPELINE, true, true),
            ("kvstore_transaction_dimensions", true, false),
            ("kvstore_event_dimensions", true, false),
            ("kvstore_transaction_dimensions_v2", false, true),
            ("kvstore_event_dimensions_v2", false, true),
        ] {
            assert_eq!(v1_pipelines.contains(&pipeline), in_v1, "{pipeline} in v1");
            assert_eq!(v2_pipelines.contains(&pipeline), in_v2, "{pipeline} in v2");
        }
    }

    #[test]
    fn object_at_checkpoint_needs_objects_v2() {
        let cfg: KvRpcConfig = serde_yaml::from_str("enable-object-at-checkpoint: true\n").unwrap();
        assert_eq!(cfg.alpha_features(), AlphaFeatures::default());
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("enable-objects-v2"), "{error}");

        let yaml = "enable-object-at-checkpoint: true\nenable-objects-v2: true\n";
        let cfg: KvRpcConfig = serde_yaml::from_str(yaml).unwrap();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.alpha_features(),
            AlphaFeatures {
                objects_v2: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn protocol_configs_v2_off_by_default_and_bounds_the_watermark_set() {
        let cfg = KvRpcConfig::default();
        assert_eq!(cfg.alpha_features(), AlphaFeatures::default());
        assert!(!served_names(&cfg).contains(&PROTOCOL_CONFIGS_V2_PIPELINE));

        let cfg: KvRpcConfig = toml::from_str("enable-protocol-configs-v2 = true\n").unwrap();
        assert_eq!(
            cfg.alpha_features(),
            AlphaFeatures {
                protocol_configs_v2: true,
                ..Default::default()
            }
        );
        assert!(
            served_names(&cfg).contains(&PROTOCOL_CONFIGS_V2_PIPELINE),
            "the protocol configs v2 pipeline must bound the height",
        );
    }

    #[test]
    fn objects_v2_off_by_default_and_bounds_the_watermark_set() {
        let object_pipelines = [
            sui_kvstore::OBJECTS_V2_PIPELINE,
            sui_kvstore::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE,
        ];
        let cfg = KvRpcConfig::default();
        assert!(!cfg.alpha_features().objects_v2);
        let pipelines = served_names(&cfg);
        assert!(pipelines.contains(&sui_kvstore::OBJECTS_PIPELINE));
        for pipeline in object_pipelines {
            assert!(!pipelines.contains(&pipeline), "{pipeline}");
        }

        let cfg: KvRpcConfig = toml::from_str("enable-objects-v2 = true\n").unwrap();
        assert_eq!(
            cfg.alpha_features(),
            AlphaFeatures {
                objects_v2: true,
                ..Default::default()
            }
        );
        let pipelines = served_names(&cfg);
        for pipeline in object_pipelines {
            assert!(
                pipelines.contains(&pipeline),
                "{pipeline} must bound the height"
            );
        }
        // Nothing reads the `objects` table, so it can stop and be dropped.
        assert!(
            !pipelines.contains(&sui_kvstore::OBJECTS_PIPELINE),
            "the objects pipeline must not bound the height"
        );
    }

    #[test]
    fn execute_transaction_off_by_default() {
        assert!(!KvRpcConfig::default().enable_execute_transaction());

        let cfg: KvRpcConfig = toml::from_str("enable-execute-transaction = true\n").unwrap();
        assert!(cfg.enable_execute_transaction());
    }

    #[test]
    fn execute_transaction_finality_timeout_defaults_to_the_fullnodes() {
        assert_eq!(
            KvRpcConfig::default().execute_transaction_finality_timeout(),
            Duration::from_secs(90)
        );

        let cfg: KvRpcConfig =
            toml::from_str("execute-transaction-finality-timeout-ms = 2500\n").unwrap();
        assert_eq!(
            cfg.execute_transaction_finality_timeout(),
            Duration::from_millis(2_500)
        );
        cfg.validate().unwrap();
    }

    #[test]
    fn validate_rejects_zero_execute_transaction_finality_timeout() {
        let cfg: KvRpcConfig =
            toml::from_str("execute-transaction-finality-timeout-ms = 0\n").unwrap();
        let error = cfg.validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("execute_transaction_finality_timeout_ms must be greater than zero"),
            "{error:#}"
        );
    }

    #[test]
    fn simulate_transaction_off_by_default_with_its_defaults() {
        let cfg = KvRpcConfig::default();
        assert!(!cfg.enable_simulate_transaction());
        assert_eq!(cfg.simulate_transaction_max_concurrency(), 64);
        assert_eq!(cfg.simulate_transaction_timeout(), Duration::from_secs(30));
        assert_eq!(
            cfg.simulate_transaction_read_timeout(),
            Duration::from_secs(5)
        );
        assert_eq!(cfg.simulate_transaction_package_cache_bytes(), 128 << 20);
        assert!(cfg.simulate_transaction_prefetch());
        assert_eq!(cfg.simulate_transaction_config(), None);

        let cfg: KvRpcConfig = toml::from_str(
            "enable-simulate-transaction = true\n\
             enable-objects-v2 = true\n\
             simulate-transaction-max-concurrency = 3\n\
             simulate-transaction-timeout-ms = 2500\n\
             simulate-transaction-read-timeout-ms = 250\n\
             simulate-transaction-package-cache-bytes = 1024\n\
             simulate-transaction-prefetch = false\n",
        )
        .unwrap();
        assert!(cfg.enable_simulate_transaction());
        assert_eq!(cfg.simulate_transaction_max_concurrency(), 3);
        assert_eq!(
            cfg.simulate_transaction_timeout(),
            Duration::from_millis(2_500)
        );
        assert_eq!(
            cfg.simulate_transaction_read_timeout(),
            Duration::from_millis(250)
        );
        assert_eq!(cfg.simulate_transaction_package_cache_bytes(), 1024);
        assert!(!cfg.simulate_transaction_prefetch());
        assert_eq!(
            cfg.simulate_transaction_config(),
            Some(SimulateTransactionConfig {
                max_concurrency: 3,
                timeout: Duration::from_millis(2_500),
                read_timeout: Duration::from_millis(250),
                package_cache_bytes: 1024,
                prefetch: false,
            })
        );
        cfg.validate().unwrap();
    }

    #[test]
    fn validate_requires_objects_v2_for_simulate_transaction() {
        let cfg: KvRpcConfig = toml::from_str("enable-simulate-transaction = true\n").unwrap();
        let error = cfg.validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("enable_simulate_transaction requires enable_objects_v2"),
            "{error:#}"
        );

        let cfg: KvRpcConfig =
            toml::from_str("enable-simulate-transaction = true\nenable-objects-v2 = true\n")
                .unwrap();
        cfg.validate().expect("simulation with objects_v2 is valid");
    }

    #[test]
    fn validate_rejects_out_of_range_simulate_transaction_limits() {
        let too_many = tokio::sync::Semaphore::MAX_PERMITS + 1;
        for (setting, message) in [
            (
                "simulate-transaction-max-concurrency = 0\n".to_owned(),
                "simulate_transaction_max_concurrency must be greater than zero",
            ),
            (
                format!("simulate-transaction-max-concurrency = {too_many}\n"),
                "simulate_transaction_max_concurrency must be at most",
            ),
            (
                "simulate-transaction-timeout-ms = 0\n".to_owned(),
                "simulate_transaction_timeout_ms must be greater than zero",
            ),
            (
                "simulate-transaction-read-timeout-ms = 0\n".to_owned(),
                "simulate_transaction_read_timeout_ms must be greater than zero",
            ),
        ] {
            let cfg: KvRpcConfig = toml::from_str(&setting).unwrap();
            let error = cfg.validate().unwrap_err();
            assert!(error.to_string().contains(message), "{setting}: {error:#}");
        }
    }

    #[test]
    fn deprecated_keys_load_but_are_ignored() {
        // Existing configs pinning a pipeline set or switching the List APIs
        // off must still load. Nothing reads these keys.
        let yaml = r#"
watermark-pipeline:
  - kvstore_checkpoints
  - a_pipeline_that_no_longer_exists
enable-list-apis: false
enable-experimental-query-apis: false
"#;
        let cfg: KvRpcConfig = serde_yaml::from_str(yaml).expect("stale key must not hard-fail");
        cfg.validate().unwrap();
    }

    #[test]
    fn simulation_version_cache_requires_streamed_consistent_reads() {
        let mut cfg: KvRpcConfig = toml::from_str(
            r#"
            enable-simulate-transaction = true
            enable-objects-v2 = true
            simulate-transaction-version-cache-bytes = 1048576
            indexer-urls = ["http://writer:7001"]
            [bigtable-read-cache]
            consistent-reads = true
            capacity-bytes = 1048576
        "#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert!(matches!(
            cfg.watermark_source(),
            WatermarkSource::ObjectVersionStreams {
                capacity_bytes: 1048576,
                ..
            }
        ));
        for invalid in [
            KvRpcConfig {
                indexer_urls: None,
                ..cfg.clone()
            },
            KvRpcConfig {
                enable_objects_v2: Some(false),
                ..cfg.clone()
            },
            KvRpcConfig {
                enable_simulate_transaction: Some(false),
                ..cfg.clone()
            },
            KvRpcConfig {
                simulate_transaction_version_cache_bytes: Some(1),
                ..cfg.clone()
            },
            KvRpcConfig {
                bigtable_read_cache: None,
                ..cfg.clone()
            },
        ] {
            assert!(invalid.validate().is_err());
        }
        cfg.bigtable_read_cache.as_mut().unwrap().consistent_reads = false;
        assert!(cfg.validate().is_err());
        cfg.simulate_transaction_version_cache_bytes = Some(0);
        cfg.validate().unwrap();
        assert!(matches!(
            cfg.watermark_source(),
            WatermarkSource::IndexerStreams(_)
        ));
    }

    #[test]
    fn watermark_source_polls_bigtable_unless_indexer_urls_lists_any() {
        assert_eq!(
            KvRpcConfig::default().watermark_source(),
            WatermarkSource::Bigtable
        );

        let cfg: KvRpcConfig = toml::from_str("indexer-urls = []\n").unwrap();
        assert_eq!(cfg.watermark_source(), WatermarkSource::Bigtable);

        let config_toml = r#"
indexer-urls = ["http://kvstore-0-grpc:7001", "http://kvstore-1-grpc:7001"]
"#;
        let cfg: KvRpcConfig = toml::from_str(config_toml).unwrap();
        assert_eq!(
            cfg.watermark_source(),
            WatermarkSource::IndexerStreams(vec![
                "http://kvstore-0-grpc:7001".to_string(),
                "http://kvstore-1-grpc:7001".to_string(),
            ])
        );
    }
}
