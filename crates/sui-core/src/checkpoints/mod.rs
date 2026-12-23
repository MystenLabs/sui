// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

pub(crate) mod causal_order;
pub mod checkpoint_executor;
mod checkpoint_output;
mod locally_built_checkpoints;
mod metrics;

use crate::accumulators::{self, AccumulatorSettlementTxBuilder};
use crate::authority::AuthorityState;
use crate::authority_client::{
    AuthorityAPI, make_network_authority_clients_with_tls, tls_options, with_client_identity,
};
use crate::checkpoints::causal_order::CausalOrder;
use crate::checkpoints::checkpoint_output::CertifiedCheckpointOutput;
pub use crate::checkpoints::checkpoint_output::{
    CheckpointOutput, LogCheckpointOutput, SendCheckpointToStateSync, SubmitCheckpointToConsensus,
};
pub use crate::checkpoints::locally_built_checkpoints::{
    LocallyBuiltCheckpointPublisher, LocallyExecutedTransactionPublisher,
};
pub use crate::checkpoints::metrics::CheckpointMetrics;
use crate::consensus_manager::ReplayWaiter;
use crate::execution_cache::TransactionCacheRead;

use crate::global_state_hasher::GlobalStateHasher;
use crate::stake_aggregator::{InsertResult, StakeAggregator};
use consensus_core::CommitRef;
use diffy::create_patch;
use itertools::Itertools;
use mysten_common::ZipDebugEqIteratorExt;
use mysten_common::random::get_rng;
use mysten_common::sync::notify_read::{CHECKPOINT_BUILDER_NOTIFY_READ_TASK_NAME, NotifyRead};
use mysten_common::{assert_reachable, debug_fatal, fatal, in_antithesis};
use mysten_metrics::{MonitoredFutureExt, monitored_scope, spawn_monitored_task};
use parking_lot::Mutex;
use pin_project_lite::pin_project;
use serde::{Deserialize, Serialize};
use sui_macros::fail_point_arg;
use sui_network::client_identity::{ClientIdentity, ClientType};
use sui_network::default_mysten_network_config;
use sui_types::accumulator_metadata;
use sui_types::base_types::{ConciseableName, SequenceNumber};
use sui_types::execution::ExecutionTimeObservationKey;
use sui_types::messages_checkpoint::{
    CheckpointArtifacts, CheckpointCommitment, VersionedFullCheckpointContents,
};
use sui_types::pq_sign_info::PqQuorumSignInfo;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;
use tokio::sync::{mpsc, watch};
#[cfg(not(tidehunter))]
use typed_store::rocks::{DBOptions, ReadWriteOptions, default_db_options};

use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use crate::authority::authority_store_pruner::PrunerWatermarks;
use crate::consensus_handler::SequencedConsensusTransactionKey;
use consensus_types::block::Round;
use rand::seq::SliceRandom;
use shared_crypto::intent::Intent;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::future::Future;
use std::io::Write;
use std::ops::Range;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};
use sui_protocol_config::ProtocolVersion;
use sui_types::base_types::{AuthorityName, EpochId, TransactionDigest};
use sui_types::committee::{Committee, CommitteeTrait, StakeUnit};
use sui_types::crypto::{
    AuthoritySignInfo, AuthorityStrongQuorumSignInfo, SignaturesOverOneMessage,
};
use sui_types::digests::{
    CheckpointContentsDigest, CheckpointDigest, Digest, TransactionEffectsDigest,
};
use sui_types::effects::{TransactionEffects, TransactionEffectsAPI};
use sui_types::error::{SuiErrorKind, SuiResult};
use sui_types::gas::GasCostSummary;
use sui_types::message_envelope::Message;
use sui_types::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointContents, CheckpointResponseV2, CheckpointSequenceNumber,
    CheckpointSignatureMessage, CheckpointSignatureMessageV3, CheckpointSummary,
    CheckpointSummaryResponse, CheckpointTimestamp, EndOfEpochData, FullCheckpointContents,
    TrustedCheckpoint, VerifiedCheckpoint, VerifiedCheckpointContents,
};
use sui_types::messages_checkpoint::{CheckpointRequestV2, SignedCheckpointSummary};
use sui_types::messages_consensus::ConsensusTransactionKey;
use sui_types::signature::GenericSignature;
use sui_types::sui_system_state::{SuiSystemState, SuiSystemStateTrait};
use sui_types::transaction::{
    TransactionDataAPI, TransactionKey, TransactionKind, VerifiedTransaction,
};
use tokio::sync::Notify;
use tracing::{debug, error, info, instrument, trace, warn};
use typed_store::DBMapUtils;
use typed_store::Map;
use typed_store::{
    TypedStoreError,
    rocks::{DBMap, MetricConf},
};

const TRANSACTION_FORK_DETECTED_KEY: u8 = 0;
const CHECKPOINT_FORK_DETECTED_KEY: u8 = 0;

pub type CheckpointHeight = u64;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransactionForkInfo {
    pub tx_digest: TransactionDigest,
    pub expected_effects_digest: TransactionEffectsDigest,
    pub actual_effects_digest: TransactionEffectsDigest,
    /// Sequence of the certified checkpoint whose contents supplied `expected_effects_digest`,
    /// when the fork was detected while executing a synced checkpoint. None when the
    /// expectation came from a non-certified source (e.g. this validator's own previously
    /// signed effects), in which case automatic recovery is never allowed: nothing proves the
    /// network certified the outcome.
    pub certified_checkpoint_seq: Option<CheckpointSequenceNumber>,
    /// The binary version that produced the fork (the node sets the store's version at startup,
    /// before any fork can be recorded). Automatic recovery refuses to clear a marker carrying
    /// the currently running version: re-deriving with the binary that forked would
    /// deterministically fork again, so the node hangs until a corrected binary is deployed.
    pub binary_version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointForkInfo {
    pub checkpoint_seq: CheckpointSequenceNumber,
    /// Digest of the locally computed checkpoint that diverged.
    pub checkpoint_digest: CheckpointDigest,
    /// Digest of the certified checkpoint the local one diverged from, when the fork was
    /// detected against a certified checkpoint. None when the builder re-derived a previously
    /// computed sequence with a different result (e.g. after a binary upgrade): nothing proves
    /// the network certified this sequence, so automatic recovery is never allowed.
    pub certified_checkpoint_digest: Option<CheckpointDigest>,
    /// See [`TransactionForkInfo::binary_version`].
    pub binary_version: String,
}

pub struct EpochStats {
    pub checkpoint_count: u64,
    pub transaction_count: u64,
    pub total_gas_reward: u64,
}

#[derive(Clone, Debug)]
pub struct PendingCheckpointInfo {
    pub timestamp_ms: CheckpointTimestamp,
    pub last_of_epoch: bool,
    pub checkpoint_height: CheckpointHeight,
    // Consensus commit ref and rejected transactions digest which corresponds to this checkpoint.
    pub consensus_commit_ref: CommitRef,
    pub rejected_transactions_digest: Digest,
    // Pre-assigned checkpoint sequence number from consensus handler.
    pub checkpoint_seq: CheckpointSequenceNumber,
}

#[derive(Clone, Debug, Default)]
pub struct CheckpointRoots {
    pub tx_roots: Vec<TransactionKey>,
    pub settlement_root: Option<TransactionKey>,
    pub height: CheckpointHeight,
}

/// Consensus commits are merged and split into PendingCheckpoints in ConsensusHandler.
/// Each CheckpointRoots represents a group of transactions settled together.
#[derive(Clone, Debug)]
pub struct PendingCheckpoint {
    pub roots: Vec<CheckpointRoots>,
    pub details: PendingCheckpointInfo,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuilderCheckpointSummary {
    pub summary: CheckpointSummary,
    // Height at which this checkpoint summary was built. None for genesis checkpoint
    pub checkpoint_height: Option<CheckpointHeight>,
    // Always 0: each height now maps to exactly one checkpoint. Kept for DB format
    // compatibility; old rows may contain nonzero values from builder-side splitting.
    pub position_in_commit: usize,
}

#[derive(DBMapUtils)]
#[cfg_attr(tidehunter, tidehunter)]
pub struct CheckpointStoreTables {
    /// Maps checkpoint contents digest to checkpoint contents
    pub(crate) checkpoint_content: DBMap<CheckpointContentsDigest, CheckpointContents>,

    /// Maps checkpoint contents digest to checkpoint sequence number
    pub(crate) checkpoint_sequence_by_contents_digest:
        DBMap<CheckpointContentsDigest, CheckpointSequenceNumber>,

    /// Stores entire checkpoint contents from state sync, indexed by sequence number, for
    /// efficient reads of full checkpoints. Entries from this table are deleted after state
    /// accumulation has completed.
    #[default_options_override_fn = "full_checkpoint_content_table_default_config"]
    // TODO: Once the switch to `full_checkpoint_content_v2` is fully active on mainnet,
    // deprecate this table (and remove when possible).
    full_checkpoint_content: DBMap<CheckpointSequenceNumber, FullCheckpointContents>,

    /// Stores certified checkpoints
    pub(crate) certified_checkpoints: DBMap<CheckpointSequenceNumber, TrustedCheckpoint>,
    /// Map from checkpoint digest to certified checkpoint
    pub(crate) checkpoint_by_digest: DBMap<CheckpointDigest, TrustedCheckpoint>,

    /// Store locally computed checkpoint summaries so that we can detect forks and log useful
    /// information. Can be pruned as soon as we verify that we are in agreement with the latest
    /// certified checkpoint.
    pub(crate) locally_computed_checkpoints: DBMap<CheckpointSequenceNumber, CheckpointSummary>,

    /// A map from epoch ID to the sequence number of the last checkpoint in that epoch.
    epoch_last_checkpoint_map: DBMap<EpochId, CheckpointSequenceNumber>,

    /// Watermarks used to determine the highest verified, fully synced, and
    /// fully executed checkpoints
    pub(crate) watermarks: DBMap<CheckpointWatermark, (CheckpointSequenceNumber, CheckpointDigest)>,

    /// Stores transaction fork detection information, including the certified checkpoint (if
    /// any) that supplied the expected effects digest and the binary version that forked.
    /// Automatic fork recovery is gated on both: it may only proceed once the network has
    /// certified the forked outcome, and only under a different binary version.
    pub(crate) transaction_fork_detected_v2: DBMap<u8, TransactionForkInfo>,
    #[default_options_override_fn = "full_checkpoint_content_table_default_config"]
    full_checkpoint_content_v2: DBMap<CheckpointSequenceNumber, VersionedFullCheckpointContents>,

    /// Stores checkpoint fork detection information, including the binary version that forked.
    pub(crate) checkpoint_fork_detected: DBMap<u8, CheckpointForkInfo>,

    /// Stores the verified post-quantum signatures of certified checkpoints. Entries are pruned
    /// with checkpoint contents.
    pub(crate) checkpoint_pq_signatures: DBMap<CheckpointSequenceNumber, PqQuorumSignInfo>,
}

#[cfg(not(tidehunter))]
fn full_checkpoint_content_table_default_config() -> DBOptions {
    DBOptions {
        options: default_db_options().options,
        // We have seen potential data corruption issues in this table after forced shutdowns
        // so we enable value hash logging to help with debugging.
        // TODO: remove this once we have a better understanding of the root cause.
        rw_options: ReadWriteOptions::default().set_log_value_hash(true),
    }
}

impl CheckpointStoreTables {
    #[cfg(not(tidehunter))]
    pub fn new(path: &Path, metric_name: &'static str, _: Arc<PrunerWatermarks>) -> Self {
        Self::open_tables_read_write(path.to_path_buf(), MetricConf::new(metric_name), None, None)
    }

    #[cfg(tidehunter)]
    pub fn new(
        path: &Path,
        metric_name: &'static str,
        pruner_watermarks: Arc<PrunerWatermarks>,
    ) -> Self {
        tracing::warn!("Checkpoint DB using tidehunter");
        use crate::authority::authority_store_pruner::apply_relocation_filter;
        use typed_store::tidehunter_util::{
            Decision, KeySpaceConfig, KeyType, ThConfig, default_cells_per_mutex,
            default_max_dirty_keys, default_mutex_count, default_value_cache_size,
        };
        let mutexes = default_mutex_count();
        let u64_sequence_key = KeyType::from_prefix_bits(6 * 8);
        let override_dirty_keys_config = KeySpaceConfig::new()
            .with_max_dirty_keys(16 * default_max_dirty_keys())
            .with_value_cache_size(default_value_cache_size());
        let config_u64 = ThConfig::new_with_config(
            8,
            mutexes,
            u64_sequence_key,
            override_dirty_keys_config.clone(),
        );
        let digest_config = ThConfig::new_with_rm_prefix(
            32,
            mutexes,
            KeyType::uniform(default_cells_per_mutex()),
            KeySpaceConfig::default(),
            vec![0, 0, 0, 0, 0, 0, 0, 32],
        );
        let watermarks_config = KeySpaceConfig::new()
            .with_value_cache_size(10)
            .disable_unload();
        let lru_config = KeySpaceConfig::new().with_value_cache_size(100);
        let configs = vec![
            (
                "checkpoint_content",
                digest_config.clone().with_config(
                    KeySpaceConfig::new().with_relocation_filter(|_, _| Decision::Remove),
                ),
            ),
            (
                "checkpoint_sequence_by_contents_digest",
                digest_config.clone().with_config(apply_relocation_filter(
                    KeySpaceConfig::default(),
                    pruner_watermarks.checkpoint_id.clone(),
                    |sequence_number: CheckpointSequenceNumber| sequence_number,
                    false,
                )),
            ),
            (
                "full_checkpoint_content",
                config_u64.clone().with_config(apply_relocation_filter(
                    override_dirty_keys_config.clone(),
                    pruner_watermarks.checkpoint_id.clone(),
                    |sequence_number: CheckpointSequenceNumber| sequence_number,
                    true,
                )),
            ),
            ("certified_checkpoints", config_u64.clone()),
            (
                "checkpoint_by_digest",
                digest_config.clone().with_config(apply_relocation_filter(
                    lru_config,
                    pruner_watermarks.epoch_id.clone(),
                    |checkpoint: TrustedCheckpoint| checkpoint.inner().epoch,
                    false,
                )),
            ),
            (
                "locally_computed_checkpoints",
                config_u64.clone().with_config(apply_relocation_filter(
                    override_dirty_keys_config.clone(),
                    pruner_watermarks.checkpoint_id.clone(),
                    |checkpoint_id: CheckpointSequenceNumber| checkpoint_id,
                    true,
                )),
            ),
            ("epoch_last_checkpoint_map", config_u64.clone()),
            (
                "watermarks",
                ThConfig::new_with_config(4, 1, KeyType::uniform(1), watermarks_config.clone()),
            ),
            (
                "transaction_fork_detected_v2",
                ThConfig::new_with_config(
                    1,
                    1,
                    KeyType::uniform(1),
                    watermarks_config
                        .clone()
                        .with_relocation_filter(|_, _| Decision::Remove),
                ),
            ),
            (
                "checkpoint_fork_detected",
                ThConfig::new_with_config(
                    1,
                    1,
                    KeyType::uniform(1),
                    watermarks_config.with_relocation_filter(|_, _| Decision::Remove),
                ),
            ),
            (
                "full_checkpoint_content_v2",
                config_u64.clone().with_config(apply_relocation_filter(
                    override_dirty_keys_config.clone(),
                    pruner_watermarks.checkpoint_id.clone(),
                    |sequence_number: CheckpointSequenceNumber| sequence_number,
                    true,
                )),
            ),
            (
                "checkpoint_pq_signatures",
                config_u64.clone().with_config(apply_relocation_filter(
                    KeySpaceConfig::default(),
                    pruner_watermarks.checkpoint_id.clone(),
                    |sequence_number: CheckpointSequenceNumber| sequence_number,
                    true,
                )),
            ),
        ];
        Self::open_tables_read_write(
            path.to_path_buf(),
            MetricConf::new(metric_name),
            configs
                .into_iter()
                .map(|(cf, config)| (cf.to_string(), config))
                .collect(),
        )
    }

    #[cfg(not(tidehunter))]
    pub fn open_readonly(path: &Path) -> CheckpointStoreTablesReadOnly {
        Self::get_read_only_handle(
            path.to_path_buf(),
            None,
            None,
            MetricConf::new("checkpoint_readonly"),
        )
    }

    #[cfg(tidehunter)]
    pub fn open_readonly(path: &Path) -> Self {
        Self::new(path, "checkpoint", Arc::new(PrunerWatermarks::default()))
    }
}

pub struct CheckpointStore {
    pub(crate) tables: CheckpointStoreTables,
    synced_checkpoint_notify_read: NotifyRead<CheckpointSequenceNumber, VerifiedCheckpoint>,
    executed_checkpoint_notify_read: NotifyRead<CheckpointSequenceNumber, VerifiedCheckpoint>,
    highest_verified_checkpoint_tx: watch::Sender<CheckpointSequenceNumber>,
    highest_executed_checkpoint_tx: watch::Sender<CheckpointSequenceNumber>,
    /// The running binary's version, set once at node startup. Embedded in fork markers so
    /// recovery can refuse to clear a fork with the same binary version that produced it.
    binary_version: OnceLock<String>,
}

impl CheckpointStore {
    pub fn new(path: &Path, pruner_watermarks: Arc<PrunerWatermarks>) -> Arc<Self> {
        let tables = CheckpointStoreTables::new(path, "checkpoint", pruner_watermarks);
        Self::from_tables(tables)
    }

    fn from_tables(tables: CheckpointStoreTables) -> Arc<Self> {
        let highest_verified = match tables.watermarks.get(&CheckpointWatermark::HighestVerified) {
            Ok(watermark) => watermark.map(|(seq, _)| seq).unwrap_or_default(),
            Err(e) => {
                error!("Failed to read highest verified checkpoint watermark: {e:?}");
                0
            }
        };
        let highest_executed = match tables.watermarks.get(&CheckpointWatermark::HighestExecuted) {
            Ok(watermark) => watermark.map(|(seq, _)| seq).unwrap_or_default(),
            Err(e) => {
                error!("Failed to read highest executed checkpoint watermark: {e:?}");
                0
            }
        };
        Arc::new(Self {
            tables,
            synced_checkpoint_notify_read: NotifyRead::new(),
            executed_checkpoint_notify_read: NotifyRead::new(),
            highest_verified_checkpoint_tx: watch::channel(highest_verified).0,
            highest_executed_checkpoint_tx: watch::channel(highest_executed).0,
            binary_version: OnceLock::new(),
        })
    }

    pub fn new_for_tests() -> Arc<Self> {
        let ckpt_dir = mysten_common::tempdir().unwrap();
        CheckpointStore::new(ckpt_dir.path(), Arc::new(PrunerWatermarks::default()))
    }

    pub fn new_for_db_checkpoint_handler(path: &Path) -> Arc<Self> {
        let tables = CheckpointStoreTables::new(
            path,
            "db_checkpoint",
            Arc::new(PrunerWatermarks::default()),
        );
        Self::from_tables(tables)
    }

    /// Watches the sequence number of the highest checkpoint whose summary is verified, which
    /// can run ahead of the checkpoints whose contents are synced or executed.
    pub fn subscribe_highest_verified_checkpoint(
        &self,
    ) -> watch::Receiver<CheckpointSequenceNumber> {
        self.highest_verified_checkpoint_tx.subscribe()
    }

    /// Watches the sequence number of the highest executed checkpoint, 0 before any is. It changes
    /// after the watermark [`Self::get_highest_executed_checkpoint_seq_number`] reads is written.
    pub fn subscribe_highest_executed_checkpoint(
        &self,
    ) -> watch::Receiver<CheckpointSequenceNumber> {
        self.highest_executed_checkpoint_tx.subscribe()
    }

    pub fn set_binary_version(&self, version: &str) {
        let _ = self.binary_version.set(version.to_string());
    }

    #[cfg(not(tidehunter))]
    pub fn open_readonly(path: &Path) -> CheckpointStoreTablesReadOnly {
        CheckpointStoreTables::open_readonly(path)
    }

    #[cfg(tidehunter)]
    pub fn open_readonly(path: &Path) -> CheckpointStoreTables {
        CheckpointStoreTables::open_readonly(path)
    }

    #[instrument(level = "info", skip_all)]
    pub fn insert_genesis_checkpoint(
        &self,
        checkpoint: VerifiedCheckpoint,
        contents: CheckpointContents,
        epoch_store: &AuthorityPerEpochStore,
    ) {
        assert_eq!(
            checkpoint.epoch(),
            0,
            "can't call insert_genesis_checkpoint with a checkpoint not in epoch 0"
        );
        assert_eq!(
            *checkpoint.sequence_number(),
            0,
            "can't call insert_genesis_checkpoint with a checkpoint that doesn't have a sequence number of 0"
        );

        // Only insert the genesis checkpoint if the DB is empty and doesn't have it already
        match self.get_checkpoint_by_sequence_number(0).unwrap() {
            Some(existing_checkpoint) => {
                assert_eq!(existing_checkpoint.digest(), checkpoint.digest())
            }
            None => {
                if epoch_store.epoch() == checkpoint.epoch {
                    epoch_store
                        .put_genesis_checkpoint_in_builder(checkpoint.data())
                        .unwrap();
                } else {
                    debug!(
                        validator_epoch =% epoch_store.epoch(),
                        genesis_epoch =% checkpoint.epoch(),
                        "Not inserting checkpoint builder data for genesis checkpoint",
                    );
                }
                self.insert_checkpoint_contents(contents).unwrap();
                self.insert_verified_checkpoint(&checkpoint).unwrap();
                self.update_highest_synced_checkpoint(&checkpoint).unwrap();
            }
        }
    }

    pub fn get_checkpoint_by_digest(
        &self,
        digest: &CheckpointDigest,
    ) -> Result<Option<VerifiedCheckpoint>, TypedStoreError> {
        self.tables
            .checkpoint_by_digest
            .get(digest)
            .map(|maybe_checkpoint| maybe_checkpoint.map(|c| c.into()))
    }

    pub fn get_checkpoint_by_sequence_number(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<VerifiedCheckpoint>, TypedStoreError> {
        self.tables
            .certified_checkpoints
            .get(&sequence_number)
            .map(|maybe_checkpoint| maybe_checkpoint.map(|c| c.into()))
    }

    pub fn get_locally_computed_checkpoint(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<CheckpointSummary>, TypedStoreError> {
        self.tables
            .locally_computed_checkpoints
            .get(&sequence_number)
    }

    pub fn multi_get_locally_computed_checkpoints(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Result<Vec<Option<CheckpointSummary>>, TypedStoreError> {
        let checkpoints = self
            .tables
            .locally_computed_checkpoints
            .multi_get(sequence_numbers)?;

        Ok(checkpoints)
    }

    pub fn get_sequence_number_by_contents_digest(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        self.tables
            .checkpoint_sequence_by_contents_digest
            .get(digest)
    }

    pub fn delete_contents_digest_sequence_number_mapping(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<(), TypedStoreError> {
        self.tables
            .checkpoint_sequence_by_contents_digest
            .remove(digest)
    }

    pub fn get_latest_certified_checkpoint(
        &self,
    ) -> Result<Option<VerifiedCheckpoint>, TypedStoreError> {
        Ok(self
            .tables
            .certified_checkpoints
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
            .transpose()?
            .map(|(_, v)| v.into()))
    }

    pub fn get_latest_locally_computed_checkpoint(
        &self,
    ) -> Result<Option<CheckpointSummary>, TypedStoreError> {
        Ok(self
            .tables
            .locally_computed_checkpoints
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
            .transpose()?
            .map(|(_, v)| v))
    }

    pub fn multi_get_checkpoint_by_sequence_number(
        &self,
        sequence_numbers: &[CheckpointSequenceNumber],
    ) -> Result<Vec<Option<VerifiedCheckpoint>>, TypedStoreError> {
        let checkpoints = self
            .tables
            .certified_checkpoints
            .multi_get(sequence_numbers)?
            .into_iter()
            .map(|maybe_checkpoint| maybe_checkpoint.map(|c| c.into()))
            .collect();

        Ok(checkpoints)
    }

    pub fn multi_get_checkpoint_content(
        &self,
        contents_digest: &[CheckpointContentsDigest],
    ) -> Result<Vec<Option<CheckpointContents>>, TypedStoreError> {
        self.tables.checkpoint_content.multi_get(contents_digest)
    }

    pub fn get_highest_verified_checkpoint(
        &self,
    ) -> Result<Option<VerifiedCheckpoint>, TypedStoreError> {
        let highest_verified = if let Some(highest_verified) = self
            .tables
            .watermarks
            .get(&CheckpointWatermark::HighestVerified)?
        {
            highest_verified
        } else {
            return Ok(None);
        };
        self.get_checkpoint_by_digest(&highest_verified.1)
    }

    pub fn get_highest_synced_checkpoint(
        &self,
    ) -> Result<Option<VerifiedCheckpoint>, TypedStoreError> {
        let highest_synced = if let Some(highest_synced) = self
            .tables
            .watermarks
            .get(&CheckpointWatermark::HighestSynced)?
        {
            highest_synced
        } else {
            return Ok(None);
        };
        self.get_checkpoint_by_digest(&highest_synced.1)
    }

    pub fn get_highest_synced_checkpoint_seq_number(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        if let Some(highest_synced) = self
            .tables
            .watermarks
            .get(&CheckpointWatermark::HighestSynced)?
        {
            Ok(Some(highest_synced.0))
        } else {
            Ok(None)
        }
    }

    pub fn get_highest_executed_checkpoint_seq_number(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        if let Some(highest_executed) = self
            .tables
            .watermarks
            .get(&CheckpointWatermark::HighestExecuted)?
        {
            Ok(Some(highest_executed.0))
        } else {
            Ok(None)
        }
    }

    pub fn get_highest_executed_checkpoint(
        &self,
    ) -> Result<Option<VerifiedCheckpoint>, TypedStoreError> {
        let highest_executed = if let Some(highest_executed) = self
            .tables
            .watermarks
            .get(&CheckpointWatermark::HighestExecuted)?
        {
            highest_executed
        } else {
            return Ok(None);
        };
        self.get_checkpoint_by_digest(&highest_executed.1)
    }

    pub fn get_highest_pruned_checkpoint_seq_number(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        self.tables
            .watermarks
            .get(&CheckpointWatermark::HighestPruned)
            .map(|watermark| watermark.map(|w| w.0))
    }

    pub fn get_checkpoint_contents(
        &self,
        digest: &CheckpointContentsDigest,
    ) -> Result<Option<CheckpointContents>, TypedStoreError> {
        self.tables.checkpoint_content.get(digest)
    }

    pub fn get_full_checkpoint_contents_by_sequence_number(
        &self,
        seq: CheckpointSequenceNumber,
    ) -> Result<Option<VersionedFullCheckpointContents>, TypedStoreError> {
        self.tables.full_checkpoint_content_v2.get(&seq)
    }

    fn prune_local_summaries(&self) -> SuiResult {
        if let Some((last_local_summary, _)) = self
            .tables
            .locally_computed_checkpoints
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
            .transpose()?
        {
            let mut batch = self.tables.locally_computed_checkpoints.batch();
            batch.schedule_delete_range(
                &self.tables.locally_computed_checkpoints,
                &0,
                &last_local_summary,
            )?;
            batch.write()?;
            info!("Pruned local summaries up to {:?}", last_local_summary);
        }
        Ok(())
    }

    pub fn clear_locally_computed_checkpoints_from(
        &self,
        from_seq: CheckpointSequenceNumber,
    ) -> SuiResult {
        let keys: Vec<_> = self
            .tables
            .locally_computed_checkpoints
            .safe_iter_with_bounds(Some(from_seq), None)
            .map(|r| r.map(|(k, _)| k))
            .collect::<Result<_, _>>()?;
        if let Some(&last_local_summary) = keys.last() {
            let mut batch = self.tables.locally_computed_checkpoints.batch();
            batch
                .delete_batch(&self.tables.locally_computed_checkpoints, keys.iter())
                .expect("Failed to delete locally computed checkpoints");
            batch
                .write()
                .expect("Failed to delete locally computed checkpoints");
            warn!(
                from_seq,
                last_local_summary,
                "Cleared locally_computed_checkpoints from {} (inclusive) through {} (inclusive)",
                from_seq,
                last_local_summary
            );
        }
        Ok(())
    }

    fn check_for_checkpoint_fork(
        &self,
        local_checkpoint: &CheckpointSummary,
        verified_checkpoint: &VerifiedCheckpoint,
    ) {
        if local_checkpoint != verified_checkpoint.data() {
            let verified_contents = self
                .get_checkpoint_contents(&verified_checkpoint.content_digest)
                .map(|opt_contents| {
                    opt_contents
                        .map(|contents| format!("{:?}", contents))
                        .unwrap_or_else(|| {
                            format!(
                                "Verified checkpoint contents not found, digest: {:?}",
                                verified_checkpoint.content_digest,
                            )
                        })
                })
                .map_err(|e| {
                    format!(
                        "Failed to get verified checkpoint contents, digest: {:?} error: {:?}",
                        verified_checkpoint.content_digest, e
                    )
                })
                .unwrap_or_else(|err_msg| err_msg);

            let local_contents = self
                .get_checkpoint_contents(&local_checkpoint.content_digest)
                .map(|opt_contents| {
                    opt_contents
                        .map(|contents| format!("{:?}", contents))
                        .unwrap_or_else(|| {
                            format!(
                                "Local checkpoint contents not found, digest: {:?}",
                                local_checkpoint.content_digest
                            )
                        })
                })
                .map_err(|e| {
                    format!(
                        "Failed to get local checkpoint contents, digest: {:?} error: {:?}",
                        local_checkpoint.content_digest, e
                    )
                })
                .unwrap_or_else(|err_msg| err_msg);

            // checkpoint contents may be too large for panic message.
            error!(
                verified_checkpoint = ?verified_checkpoint.data(),
                ?verified_contents,
                ?local_checkpoint,
                ?local_contents,
                "Local checkpoint fork detected!",
            );

            // Record the fork in the database before crashing
            if let Err(e) = self.record_checkpoint_fork_detected(
                *local_checkpoint.sequence_number(),
                local_checkpoint.digest(),
                Some(*verified_checkpoint.digest()),
            ) {
                error!("Failed to record checkpoint fork in database: {:?}", e);
            }

            fail_point_arg!(
                "kill_checkpoint_fork_node",
                |checkpoint_overrides: std::sync::Arc<
                    std::sync::Mutex<std::collections::BTreeMap<u64, String>>,
                >| {
                    #[cfg(msim)]
                    {
                        if let Ok(mut overrides) = checkpoint_overrides.lock() {
                            overrides.insert(
                                local_checkpoint.sequence_number,
                                verified_checkpoint.digest().to_string(),
                            );
                        }
                        tracing::error!(
                            fatal = true,
                            "Fork recovery test: killing node due to checkpoint fork for sequence number: {}, using verified digest: {}",
                            local_checkpoint.sequence_number(),
                            verified_checkpoint.digest()
                        );
                        sui_simulator::task::shutdown_current_node();
                    }
                }
            );

            fatal!(
                "Local checkpoint fork detected for sequence number: {}",
                local_checkpoint.sequence_number()
            );
        }
    }

    // Called by consensus (ConsensusAggregator).
    // Different from `insert_verified_checkpoint`, it does not touch
    // the highest_verified_checkpoint watermark such that state sync
    // will have a chance to process this checkpoint and perform some
    // state-sync only things.
    pub fn insert_certified_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        debug!(
            checkpoint_seq = checkpoint.sequence_number(),
            "Inserting certified checkpoint",
        );
        let mut batch = self.tables.certified_checkpoints.batch();
        batch
            .insert_batch(
                &self.tables.certified_checkpoints,
                [(checkpoint.sequence_number(), checkpoint.serializable_ref())],
            )?
            .insert_batch(
                &self.tables.checkpoint_by_digest,
                [(checkpoint.digest(), checkpoint.serializable_ref())],
            )?;
        if checkpoint.next_epoch_committee().is_some() {
            batch.insert_batch(
                &self.tables.epoch_last_checkpoint_map,
                [(&checkpoint.epoch(), checkpoint.sequence_number())],
            )?;
        }
        batch.write()?;

        if let Some(local_checkpoint) = self
            .tables
            .locally_computed_checkpoints
            .get(checkpoint.sequence_number())?
        {
            self.check_for_checkpoint_fork(&local_checkpoint, checkpoint);
        }

        Ok(())
    }

    // Called by state sync, apart from inserting the checkpoint and updating
    // related tables, it also bumps the highest_verified_checkpoint watermark.
    #[instrument(level = "debug", skip_all)]
    pub fn insert_verified_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        self.insert_certified_checkpoint(checkpoint)?;
        self.update_highest_verified_checkpoint(checkpoint)
    }

    pub fn update_highest_verified_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        if Some(*checkpoint.sequence_number())
            > self
                .get_highest_verified_checkpoint()?
                .map(|x| *x.sequence_number())
        {
            debug!(
                checkpoint_seq = checkpoint.sequence_number(),
                "Updating highest verified checkpoint",
            );
            self.tables.watermarks.insert(
                &CheckpointWatermark::HighestVerified,
                &(*checkpoint.sequence_number(), *checkpoint.digest()),
            )?;
            self.highest_verified_checkpoint_tx
                .send_if_modified(|highest| {
                    if *checkpoint.sequence_number() > *highest {
                        *highest = *checkpoint.sequence_number();
                        true
                    } else {
                        false
                    }
                });
        }

        Ok(())
    }

    pub fn update_highest_synced_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        let seq = *checkpoint.sequence_number();
        debug!(checkpoint_seq = seq, "Updating highest synced checkpoint",);
        self.tables.watermarks.insert(
            &CheckpointWatermark::HighestSynced,
            &(seq, *checkpoint.digest()),
        )?;
        self.synced_checkpoint_notify_read.notify(&seq, checkpoint);
        Ok(())
    }

    async fn notify_read_checkpoint_watermark<F>(
        &self,
        notify_read: &NotifyRead<CheckpointSequenceNumber, VerifiedCheckpoint>,
        seq: CheckpointSequenceNumber,
        get_watermark: F,
    ) -> VerifiedCheckpoint
    where
        F: Fn() -> Option<CheckpointSequenceNumber>,
    {
        notify_read
            .read("notify_read_checkpoint_watermark", &[seq], |seqs| {
                let seq = seqs[0];
                let Some(highest) = get_watermark() else {
                    return vec![None];
                };
                if highest < seq {
                    return vec![None];
                }
                let checkpoint = self
                    .get_checkpoint_by_sequence_number(seq)
                    .expect("db error")
                    .expect("checkpoint not found");
                vec![Some(checkpoint)]
            })
            .await
            .into_iter()
            .next()
            .unwrap()
    }

    pub async fn notify_read_synced_checkpoint(
        &self,
        seq: CheckpointSequenceNumber,
    ) -> VerifiedCheckpoint {
        self.notify_read_checkpoint_watermark(&self.synced_checkpoint_notify_read, seq, || {
            self.get_highest_synced_checkpoint_seq_number()
                .expect("db error")
        })
        .await
    }

    pub async fn notify_read_executed_checkpoint(
        &self,
        seq: CheckpointSequenceNumber,
    ) -> VerifiedCheckpoint {
        self.notify_read_checkpoint_watermark(&self.executed_checkpoint_notify_read, seq, || {
            self.get_highest_executed_checkpoint_seq_number()
                .expect("db error")
        })
        .await
    }

    pub fn update_highest_executed_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        if let Some(seq_number) = self.get_highest_executed_checkpoint_seq_number()? {
            if seq_number >= *checkpoint.sequence_number() {
                return Ok(());
            }
            assert_eq!(
                seq_number + 1,
                *checkpoint.sequence_number(),
                "Cannot update highest executed checkpoint to {} when current highest executed checkpoint is {}",
                checkpoint.sequence_number(),
                seq_number
            );
        }
        let seq = *checkpoint.sequence_number();
        debug!(checkpoint_seq = seq, "Updating highest executed checkpoint",);
        self.tables.watermarks.insert(
            &CheckpointWatermark::HighestExecuted,
            &(seq, *checkpoint.digest()),
        )?;
        self.highest_executed_checkpoint_tx.send_replace(seq);
        self.executed_checkpoint_notify_read
            .notify(&seq, checkpoint);
        Ok(())
    }

    pub fn update_highest_pruned_checkpoint(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        self.tables.watermarks.insert(
            &CheckpointWatermark::HighestPruned,
            &(*checkpoint.sequence_number(), *checkpoint.digest()),
        )
    }

    /// Sets highest executed checkpoint to any value.
    ///
    /// WARNING: This method is very subtle and can corrupt the database if used incorrectly.
    /// It should only be used in one-off cases or tests after fully understanding the risk.
    pub fn set_highest_executed_checkpoint_subtle(
        &self,
        checkpoint: &VerifiedCheckpoint,
    ) -> Result<(), TypedStoreError> {
        self.tables.watermarks.insert(
            &CheckpointWatermark::HighestExecuted,
            &(*checkpoint.sequence_number(), *checkpoint.digest()),
        )?;
        self.highest_executed_checkpoint_tx
            .send_replace(*checkpoint.sequence_number());
        Ok(())
    }

    pub fn insert_checkpoint_contents(
        &self,
        contents: CheckpointContents,
    ) -> Result<(), TypedStoreError> {
        debug!(
            checkpoint_seq = ?contents.digest(),
            "Inserting checkpoint contents",
        );
        self.tables
            .checkpoint_content
            .insert(contents.digest(), &contents)
    }

    pub fn insert_verified_checkpoint_contents(
        &self,
        checkpoint: &VerifiedCheckpoint,
        full_contents: VerifiedCheckpointContents,
    ) -> Result<(), TypedStoreError> {
        let mut batch = self.tables.full_checkpoint_content_v2.batch();
        batch.insert_batch(
            &self.tables.checkpoint_sequence_by_contents_digest,
            [(&checkpoint.content_digest, checkpoint.sequence_number())],
        )?;
        let full_contents = full_contents.into_inner();
        batch.insert_batch(
            &self.tables.full_checkpoint_content_v2,
            [(checkpoint.sequence_number(), &full_contents)],
        )?;

        let contents = full_contents.into_checkpoint_contents();
        assert_eq!(&checkpoint.content_digest, contents.digest());

        batch.insert_batch(
            &self.tables.checkpoint_content,
            [(contents.digest(), &contents)],
        )?;

        batch.write()
    }

    /// Like [`Self::insert_verified_checkpoint_contents`], but does not store full contents.
    pub fn insert_checkpoint_contents_digests(
        &self,
        checkpoint: &VerifiedCheckpoint,
        contents: &CheckpointContents,
    ) -> Result<(), TypedStoreError> {
        assert_eq!(&checkpoint.content_digest, contents.digest());
        let mut batch = self.tables.checkpoint_content.batch();
        batch.insert_batch(
            &self.tables.checkpoint_sequence_by_contents_digest,
            [(&checkpoint.content_digest, checkpoint.sequence_number())],
        )?;
        batch.insert_batch(
            &self.tables.checkpoint_content,
            [(contents.digest(), contents)],
        )?;
        batch.write()
    }

    pub fn delete_full_checkpoint_contents(
        &self,
        seq: CheckpointSequenceNumber,
    ) -> Result<(), TypedStoreError> {
        self.tables.full_checkpoint_content.remove(&seq)?;
        self.tables.full_checkpoint_content_v2.remove(&seq)
    }

    pub fn insert_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
        signatures: &PqQuorumSignInfo,
    ) -> Result<(), TypedStoreError> {
        self.tables
            .checkpoint_pq_signatures
            .insert(&sequence_number, signatures)
    }

    pub fn get_checkpoint_pq_signatures(
        &self,
        sequence_number: CheckpointSequenceNumber,
    ) -> Result<Option<PqQuorumSignInfo>, TypedStoreError> {
        self.tables.checkpoint_pq_signatures.get(&sequence_number)
    }

    pub fn get_epoch_last_checkpoint(
        &self,
        epoch_id: EpochId,
    ) -> SuiResult<Option<VerifiedCheckpoint>> {
        let seq = self.get_epoch_last_checkpoint_seq_number(epoch_id)?;
        let checkpoint = match seq {
            Some(seq) => self.get_checkpoint_by_sequence_number(seq)?,
            None => None,
        };
        Ok(checkpoint)
    }

    pub fn get_epoch_last_checkpoint_seq_number(
        &self,
        epoch_id: EpochId,
    ) -> SuiResult<Option<CheckpointSequenceNumber>> {
        let seq = self.tables.epoch_last_checkpoint_map.get(&epoch_id)?;
        Ok(seq)
    }

    /// Returns the sequence number of the first checkpoint in the given epoch.
    /// For epoch 0 this is always 0; for epoch N > 0 it is last_checkpoint(N-1) + 1.
    pub fn get_epoch_first_checkpoint_seq(
        &self,
        epoch: EpochId,
    ) -> SuiResult<Option<CheckpointSequenceNumber>> {
        if epoch == 0 {
            return Ok(Some(0));
        }
        Ok(self
            .tables
            .epoch_last_checkpoint_map
            .get(&(epoch - 1))?
            .map(|s| s + 1))
    }

    /// Iterate certified checkpoints starting at `start` (inclusive), up to `limit`.
    pub fn list_checkpoints_from_seq(
        &self,
        start: Option<CheckpointSequenceNumber>,
        limit: usize,
    ) -> Result<Vec<(CheckpointSequenceNumber, VerifiedCheckpoint)>, TypedStoreError> {
        self.tables
            .certified_checkpoints
            .safe_iter_with_bounds(start, None)
            .take(limit)
            .map(|r| r.map(|(seq, cp)| (seq, cp.into())))
            .collect()
    }

    /// Iterate epoch→last-checkpoint-seq entries starting at `start` epoch, up to `limit`.
    pub fn list_epoch_last_checkpoints(
        &self,
        start: Option<EpochId>,
        limit: usize,
    ) -> Result<Vec<(EpochId, CheckpointSequenceNumber)>, TypedStoreError> {
        self.tables
            .epoch_last_checkpoint_map
            .safe_iter_with_bounds(start, None)
            .take(limit)
            .collect()
    }

    /// Iterate checkpoint digests from `checkpoint_by_digest`, starting at `start`, up to `limit`.
    pub fn list_checkpoint_digests(
        &self,
        start: Option<CheckpointDigest>,
        limit: usize,
    ) -> Result<Vec<CheckpointDigest>, TypedStoreError> {
        self.tables
            .checkpoint_by_digest
            .safe_iter_with_bounds(start, None)
            .take(limit)
            .map(|r| r.map(|(d, _)| d))
            .collect()
    }

    /// Iterate checkpoint contents digests, starting at `start`, up to `limit`.
    pub fn list_checkpoint_contents_digests(
        &self,
        start: Option<CheckpointContentsDigest>,
        limit: usize,
    ) -> Result<Vec<CheckpointContentsDigest>, TypedStoreError> {
        self.tables
            .checkpoint_content
            .safe_iter_with_bounds(start, None)
            .take(limit)
            .map(|r| r.map(|(d, _)| d))
            .collect()
    }

    /// Iterate certified checkpoints belonging to `epoch`, starting at `start_seq`, up to `limit`.
    pub fn list_epoch_checkpoints(
        &self,
        epoch: EpochId,
        start_seq: Option<CheckpointSequenceNumber>,
        limit: usize,
    ) -> Result<Vec<(CheckpointSequenceNumber, VerifiedCheckpoint)>, TypedStoreError> {
        let Some(last_seq) = self.tables.epoch_last_checkpoint_map.get(&epoch)? else {
            return Ok(vec![]);
        };
        // Compute first seq directly to stay within TypedStoreError.
        let first_seq = if epoch == 0 {
            0
        } else {
            self.tables
                .epoch_last_checkpoint_map
                .get(&(epoch - 1))?
                .map(|s| s + 1)
                .unwrap_or(0)
        };
        let start = start_seq.map(|s| s.max(first_seq)).unwrap_or(first_seq);
        self.tables
            .certified_checkpoints
            .safe_iter_with_bounds(Some(start), Some(last_seq + 1))
            .take(limit)
            .map(|r| r.map(|(seq, cp)| (seq, cp.into())))
            .collect()
    }

    pub fn insert_epoch_last_checkpoint(
        &self,
        epoch_id: EpochId,
        checkpoint: &VerifiedCheckpoint,
    ) -> SuiResult {
        self.tables
            .epoch_last_checkpoint_map
            .insert(&epoch_id, checkpoint.sequence_number())?;
        Ok(())
    }

    pub fn get_epoch_state_commitments(
        &self,
        epoch: EpochId,
    ) -> SuiResult<Option<Vec<CheckpointCommitment>>> {
        let commitments = self.get_epoch_last_checkpoint(epoch)?.map(|checkpoint| {
            checkpoint
                .end_of_epoch_data
                .as_ref()
                .expect("Last checkpoint of epoch expected to have EndOfEpochData")
                .epoch_commitments
                .clone()
        });
        Ok(commitments)
    }

    /// Given the epoch ID, and the last checkpoint of the epoch, derive a few statistics of the epoch.
    pub fn get_epoch_stats(
        &self,
        epoch: EpochId,
        last_checkpoint: &CheckpointSummary,
    ) -> Option<EpochStats> {
        let (first_checkpoint, prev_epoch_network_transactions) = if epoch == 0 {
            (0, 0)
        } else if let Ok(Some(checkpoint)) = self.get_epoch_last_checkpoint(epoch - 1) {
            (
                checkpoint.sequence_number + 1,
                checkpoint.network_total_transactions,
            )
        } else {
            return None;
        };
        Some(EpochStats {
            checkpoint_count: last_checkpoint.sequence_number - first_checkpoint + 1,
            transaction_count: last_checkpoint.network_total_transactions
                - prev_epoch_network_transactions,
            total_gas_reward: last_checkpoint
                .epoch_rolling_gas_cost_summary
                .computation_cost,
        })
    }

    pub fn checkpoint_db(&self, path: &Path) -> SuiResult {
        // This checkpoints the entire db and not one column family
        self.tables
            .checkpoint_content
            .checkpoint_db(path)
            .map_err(Into::into)
    }

    pub fn delete_highest_executed_checkpoint_test_only(&self) -> Result<(), TypedStoreError> {
        let mut wb = self.tables.watermarks.batch();
        wb.delete_batch(
            &self.tables.watermarks,
            std::iter::once(CheckpointWatermark::HighestExecuted),
        )?;
        wb.write()?;
        Ok(())
    }

    pub fn reset_db_for_execution_since_genesis(&self) -> SuiResult {
        self.delete_highest_executed_checkpoint_test_only()?;
        Ok(())
    }

    pub fn record_checkpoint_fork_detected(
        &self,
        checkpoint_seq: CheckpointSequenceNumber,
        checkpoint_digest: CheckpointDigest,
        certified_checkpoint_digest: Option<CheckpointDigest>,
    ) -> Result<(), TypedStoreError> {
        let binary_version = self.binary_version.get().cloned().unwrap_or_default();
        info!(
            checkpoint_seq = checkpoint_seq,
            checkpoint_digest = ?checkpoint_digest,
            certified_checkpoint_digest = ?certified_checkpoint_digest,
            binary_version,
            "Recording checkpoint fork detection in database"
        );
        self.tables.checkpoint_fork_detected.insert(
            &CHECKPOINT_FORK_DETECTED_KEY,
            &CheckpointForkInfo {
                checkpoint_seq,
                checkpoint_digest,
                certified_checkpoint_digest,
                binary_version,
            },
        )
    }

    pub fn get_checkpoint_fork_detected(
        &self,
    ) -> Result<Option<CheckpointForkInfo>, TypedStoreError> {
        self.tables
            .checkpoint_fork_detected
            .get(&CHECKPOINT_FORK_DETECTED_KEY)
    }

    pub fn clear_checkpoint_fork_detected(&self) -> Result<(), TypedStoreError> {
        self.tables
            .checkpoint_fork_detected
            .remove(&CHECKPOINT_FORK_DETECTED_KEY)
    }

    pub fn record_transaction_fork_detected(
        &self,
        tx_digest: TransactionDigest,
        expected_effects_digest: TransactionEffectsDigest,
        actual_effects_digest: TransactionEffectsDigest,
        certified_checkpoint_seq: Option<CheckpointSequenceNumber>,
    ) -> Result<(), TypedStoreError> {
        let binary_version = self.binary_version.get().cloned().unwrap_or_default();
        info!(
            tx_digest = ?tx_digest,
            expected_effects_digest = ?expected_effects_digest,
            actual_effects_digest = ?actual_effects_digest,
            certified_checkpoint_seq = ?certified_checkpoint_seq,
            binary_version,
            "Recording transaction fork detection in database"
        );
        self.tables.transaction_fork_detected_v2.insert(
            &TRANSACTION_FORK_DETECTED_KEY,
            &TransactionForkInfo {
                tx_digest,
                expected_effects_digest,
                actual_effects_digest,
                certified_checkpoint_seq,
                binary_version,
            },
        )
    }

    pub fn get_transaction_fork_detected(
        &self,
    ) -> Result<Option<TransactionForkInfo>, TypedStoreError> {
        self.tables
            .transaction_fork_detected_v2
            .get(&TRANSACTION_FORK_DETECTED_KEY)
    }

    pub fn clear_transaction_fork_detected(&self) -> Result<(), TypedStoreError> {
        self.tables
            .transaction_fork_detected_v2
            .remove(&TRANSACTION_FORK_DETECTED_KEY)
    }
}

#[derive(Copy, Clone, Debug, Serialize, Deserialize)]
pub enum CheckpointWatermark {
    HighestVerified,
    HighestSynced,
    HighestExecuted,
    HighestPruned,
    /// Retired: checkpoint fork markers now live in the `checkpoint_fork_detected` table. Kept
    /// because existing databases may hold this key.
    CheckpointForkDetected,
}

struct CheckpointStateHasher {
    epoch_store: Arc<AuthorityPerEpochStore>,
    hasher: Weak<GlobalStateHasher>,
    receive_from_builder: mpsc::Receiver<(CheckpointSequenceNumber, Vec<TransactionEffects>)>,
}

impl CheckpointStateHasher {
    fn new(
        epoch_store: Arc<AuthorityPerEpochStore>,
        hasher: Weak<GlobalStateHasher>,
        receive_from_builder: mpsc::Receiver<(CheckpointSequenceNumber, Vec<TransactionEffects>)>,
    ) -> Self {
        Self {
            epoch_store,
            hasher,
            receive_from_builder,
        }
    }

    async fn run(self) {
        let Self {
            epoch_store,
            hasher,
            mut receive_from_builder,
        } = self;
        while let Some((seq, effects)) = receive_from_builder.recv().await {
            let Some(hasher) = hasher.upgrade() else {
                info!("Object state hasher was dropped, stopping checkpoint accumulation");
                break;
            };
            hasher.accumulate_checkpoint(&effects, seq, &epoch_store);
        }
    }
}

#[derive(Debug)]
pub enum CheckpointBuilderError {
    ChangeEpochTxAlreadyExecuted,
    SystemPackagesMissing,
    Retry(anyhow::Error),
}

impl<SuiError: std::error::Error + Send + Sync + 'static> From<SuiError>
    for CheckpointBuilderError
{
    fn from(e: SuiError) -> Self {
        Self::Retry(e.into())
    }
}

pub type CheckpointBuilderResult<T = ()> = Result<T, CheckpointBuilderError>;

pub struct CheckpointBuilder {
    state: Arc<AuthorityState>,
    store: Arc<CheckpointStore>,
    epoch_store: Arc<AuthorityPerEpochStore>,
    notify: Arc<Notify>,
    notify_aggregator: Arc<Notify>,
    last_built: watch::Sender<CheckpointSequenceNumber>,
    effects_store: Arc<dyn TransactionCacheRead>,
    global_state_hasher: Weak<GlobalStateHasher>,
    send_to_hasher: mpsc::Sender<(CheckpointSequenceNumber, Vec<TransactionEffects>)>,
    output: Box<dyn CheckpointOutput>,
    metrics: Arc<CheckpointMetrics>,
}

pub struct CheckpointAggregator {
    store: Arc<CheckpointStore>,
    epoch_store: Arc<AuthorityPerEpochStore>,
    notify: Arc<Notify>,
    receiver: mpsc::UnboundedReceiver<ReceivedCheckpointSignature>,
    /// Signatures for checkpoints that are not certified yet. There is no limit on the number of
    /// checkpoints, because a dropped signature is not sent again.
    pending: BTreeMap<CheckpointSequenceNumber, LatestSignatures>,
    current: Option<CheckpointSignatureAggregator>,
    /// These signers sent an invalid signature over a local digest in this epoch. Their later
    /// signatures are verified one at a time, so that they cannot make a batch fail again.
    isolated_signers: Arc<Mutex<HashSet<AuthorityName>>>,
    output: Box<dyn CertifiedCheckpointOutput>,
    state: Arc<AuthorityState>,
    metrics: Arc<CheckpointMetrics>,
}

/// This is a checkpoint signature from a block that the signer proposed.
#[derive(Clone, Debug)]
pub struct ReceivedCheckpointSignature {
    pub(crate) sequence_number: CheckpointSequenceNumber,
    pub(crate) digest: CheckpointDigest,
    pub(crate) signature: AuthoritySignInfo,
    pub(crate) block_round: Round,
    /// Consensus block verification has verified the signature. A V3 signature is verified by the
    /// aggregator, because block verification may run before the summary is built.
    pub(crate) verified: bool,
}

impl ReceivedCheckpointSignature {
    pub(crate) fn new(message: &CheckpointSignatureMessage, block_round: Round) -> Self {
        Self {
            sequence_number: message.summary.sequence_number,
            digest: *message.summary.digest(),
            signature: message.summary.auth_sig().clone(),
            block_round,
            verified: true,
        }
    }

    pub(crate) fn new_v3(message: &CheckpointSignatureMessageV3, block_round: Round) -> Self {
        Self {
            sequence_number: message.sequence_number,
            digest: message.digest,
            signature: message.bls_sig.clone(),
            block_round,
            verified: false,
        }
    }
}

/// The signatures of each signer over the two digests that it signed last for one checkpoint.
///
/// Fork recovery requires a validator to replace its signature. A validator that signs A, then B, and
/// then returns to A usually sends only A and B, because it does not send a signature again after
/// consensus processed it. The exception is the last checkpoint of an epoch, because the commits after
/// the final round are not recorded as processed. Keeping two digests covers both cases.
///
/// The signatures are in the order of arrival. Aggregation stops at a quorum, so a fixed order of the
/// signers would leave the same validators out of each certificate.
#[derive(Default)]
struct LatestSignatures(Vec<ReceivedCheckpointSignature>);

impl LatestSignatures {
    const MAX_DIGESTS_PER_SIGNER: usize = 2;

    fn insert(&mut self, signature: ReceivedCheckpointSignature) {
        let signer = signature.signature.authority;
        if let Some(existing) = self
            .0
            .iter_mut()
            .find(|s| s.signature.authority == signer && s.digest == signature.digest)
        {
            existing.block_round = existing.block_round.max(signature.block_round);
            return;
        }
        self.0.push(signature);
        let by_signer = || {
            self.0
                .iter()
                .enumerate()
                .filter(|(_, s)| s.signature.authority == signer)
        };
        if by_signer().count() > Self::MAX_DIGESTS_PER_SIGNER
            && let Some((oldest, _)) = by_signer().min_by_key(|(_, s)| s.block_round)
        {
            self.0.remove(oldest);
        }
    }
}

// This holds information to aggregate signatures for one checkpoint
pub struct CheckpointSignatureAggregator {
    summary: CheckpointSummary,
    digest: CheckpointDigest,
    committee: Arc<Committee>,
    /// Signatures over `digest`. They are kept even if the signer later signs other digests.
    signatures: StakeAggregator<AuthoritySignInfo, true>,
    /// Signatures over other digests.
    other_signatures: LatestSignatures,
    /// These signers sent an invalid signature over `digest`. An honest validator never does.
    invalid_signers: HashSet<AuthorityName>,
    /// This set is shared with the aggregators of the other checkpoints of the epoch.
    isolated_signers: Arc<Mutex<HashSet<AuthorityName>>>,
    /// The largest voted stake and plurality stake in a split brain report.
    reported_split_brain: (StakeUnit, StakeUnit),
    reported_remote_fork: bool,
    store: Arc<CheckpointStore>,
    state: Arc<AuthorityState>,
    metrics: Arc<CheckpointMetrics>,
}

impl CheckpointBuilder {
    fn new(
        state: Arc<AuthorityState>,
        store: Arc<CheckpointStore>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        notify: Arc<Notify>,
        effects_store: Arc<dyn TransactionCacheRead>,
        // for synchronous accumulation of end-of-epoch checkpoint
        global_state_hasher: Weak<GlobalStateHasher>,
        // for asynchronous/concurrent accumulation of regular checkpoints
        send_to_hasher: mpsc::Sender<(CheckpointSequenceNumber, Vec<TransactionEffects>)>,
        output: Box<dyn CheckpointOutput>,
        notify_aggregator: Arc<Notify>,
        last_built: watch::Sender<CheckpointSequenceNumber>,
        metrics: Arc<CheckpointMetrics>,
    ) -> Self {
        Self {
            state,
            store,
            epoch_store,
            notify,
            effects_store,
            global_state_hasher,
            send_to_hasher,
            output,
            notify_aggregator,
            last_built,
            metrics,
        }
    }

    /// This function first waits for ConsensusCommitHandler to finish reprocessing
    /// commits that have been processed before the last restart, if consensus_replay_waiter
    /// is supplied. Then it starts building checkpoints in a loop.
    ///
    /// It is optional to pass in consensus_replay_waiter, to make it easier to attribute
    /// if slow recovery of previously built checkpoints is due to consensus replay or
    /// checkpoint building.
    async fn run(mut self, consensus_replay_waiter: Option<ReplayWaiter>) {
        if let Some(replay_waiter) = consensus_replay_waiter {
            info!("Waiting for consensus commits to replay ...");
            replay_waiter.wait_for_replay().await;
            info!("Consensus commits finished replaying");
        }
        info!("Starting CheckpointBuilder");
        loop {
            match self.maybe_build_checkpoints().await {
                Ok(()) => {}
                err @ Err(
                    CheckpointBuilderError::ChangeEpochTxAlreadyExecuted
                    | CheckpointBuilderError::SystemPackagesMissing,
                ) => {
                    info!("CheckpointBuilder stopping: {:?}", err);
                    return;
                }
                Err(CheckpointBuilderError::Retry(inner)) => {
                    let msg = format!("{:?}", inner);
                    debug_fatal!("Error while making checkpoint, will retry in 1s: {}", msg);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    self.metrics.checkpoint_errors.inc();
                    continue;
                }
            }

            self.notify.notified().await;
        }
    }

    async fn maybe_build_checkpoints(&mut self) -> CheckpointBuilderResult {
        let _scope = monitored_scope("BuildCheckpoints");

        // Collect info about the most recently built checkpoint.
        let last_height = self
            .epoch_store
            .last_built_checkpoint_builder_summary()
            .expect("epoch should not have ended")
            .and_then(|s| s.checkpoint_height);

        for (height, pending) in self.epoch_store.get_pending_checkpoints(last_height) {
            debug!(checkpoint_commit_height = height, "Making checkpoint");

            let seq = self.make_checkpoint(pending).await?;

            self.last_built.send_if_modified(|cur| {
                // when rebuilding checkpoints at startup, seq can be for an old checkpoint
                if seq > *cur {
                    *cur = seq;
                    true
                } else {
                    false
                }
            });

            // ensure that the task can be cancelled at end of epoch, even if no other await yields
            // execution.
            tokio::task::yield_now().await;
        }

        Ok(())
    }

    #[instrument(level = "debug", skip_all, fields(height = pending.details.checkpoint_height))]
    async fn make_checkpoint(
        &mut self,
        pending: PendingCheckpoint,
    ) -> CheckpointBuilderResult<CheckpointSequenceNumber> {
        let _scope = monitored_scope("CheckpointBuilder::make_checkpoint");

        let details = pending.details.clone();

        let highest_executed_sequence = self
            .store
            .get_highest_executed_checkpoint_seq_number()
            .expect("db error")
            .unwrap_or(0);

        let (poll_count, result) = poll_count(self.resolve_checkpoint_transactions(pending)).await;
        let (sorted_tx_effects_included_in_checkpoint, all_roots) = result?;

        let new_checkpoint = self
            .create_checkpoint(
                sorted_tx_effects_included_in_checkpoint,
                &details,
                &all_roots,
            )
            .await?;
        let sequence = *new_checkpoint.0.sequence_number();
        let digest = new_checkpoint.0.digest();
        if sequence <= highest_executed_sequence && poll_count > 1 {
            debug_fatal!(
                "resolve_checkpoint_transactions should be instantaneous when executed checkpoint is ahead of checkpoint builder"
            );
        }

        self.write_checkpoint(details.checkpoint_height, new_checkpoint)
            .await?;
        info!(
            seq = sequence,
            %digest,
            height = details.checkpoint_height,
            commit = %details.consensus_commit_ref,
            "Made new checkpoint"
        );

        Ok(sequence)
    }

    // Given the root transactions of a pending checkpoint, resolve the transactions should be included in
    // the checkpoint, and return them in the order they should be included in the checkpoint.
    #[instrument(level = "debug", skip_all)]
    async fn resolve_checkpoint_transactions(
        &self,
        pending: PendingCheckpoint,
    ) -> SuiResult<(Vec<TransactionEffects>, HashSet<TransactionDigest>)> {
        let _scope = monitored_scope("CheckpointBuilder::resolve_checkpoint_transactions");

        debug!(
            checkpoint_commit_height = pending.details.checkpoint_height,
            "Resolving checkpoint transactions for pending checkpoint.",
        );

        trace!(
            "roots for pending checkpoint {:?}: {:?}",
            pending.details.checkpoint_height, pending.roots,
        );

        assert!(
            self.epoch_store
                .protocol_config()
                .prepend_prologue_tx_in_consensus_commit_in_checkpoints()
        );

        let mut all_effects: Vec<TransactionEffects> = Vec::new();
        let mut all_root_digests: Vec<TransactionDigest> = Vec::new();

        for checkpoint_roots in &pending.roots {
            let tx_roots = &checkpoint_roots.tx_roots;

            self.metrics
                .checkpoint_roots_count
                .inc_by(tx_roots.len() as u64);

            let root_digests = self
                .epoch_store
                .notify_read_tx_key_to_digest(tx_roots)
                .in_monitored_scope("CheckpointNotifyDigests")
                .await?;

            all_root_digests.extend(root_digests.iter().cloned());

            let root_effects = self
                .effects_store
                .notify_read_executed_effects(
                    CHECKPOINT_BUILDER_NOTIFY_READ_TASK_NAME,
                    &root_digests,
                )
                .in_monitored_scope("CheckpointNotifyRead")
                .await;
            let consensus_commit_prologue =
                self.extract_consensus_commit_prologue(&root_digests, &root_effects)?;

            let _scope = monitored_scope("CheckpointBuilder::causal_sort");
            let ccp_digest = consensus_commit_prologue.map(|(d, _)| d);
            let mut sorted = CausalOrder::order_for_checkpoint(
                root_effects,
                ccp_digest,
                self.epoch_store.protocol_config(),
            );

            if let Some(settlement_key) = &checkpoint_roots.settlement_root {
                let checkpoint_seq = pending.details.checkpoint_seq;
                let tx_index_offset = all_effects.len() as u64;
                let effects = self
                    .resolve_settlement_effects(
                        *settlement_key,
                        &sorted,
                        checkpoint_roots.height,
                        checkpoint_seq,
                        tx_index_offset,
                    )
                    .await;
                sorted.extend(effects);
            }

            #[cfg(msim)]
            {
                self.expensive_consensus_commit_prologue_invariants_check(&root_digests, &sorted);
            }

            all_effects.extend(sorted);
        }
        Ok((all_effects, all_root_digests.into_iter().collect()))
    }

    /// Constructs settlement transactions to compute their digests, then reads effects
    /// directly from the cache. If execution is ahead of the checkpoint builder, the
    /// effects are already cached and this returns instantly. Otherwise it waits for
    /// the execution scheduler's queue worker to execute them.
    async fn resolve_settlement_effects(
        &self,
        settlement_key: TransactionKey,
        sorted_root_effects: &[TransactionEffects],
        checkpoint_height: CheckpointHeight,
        checkpoint_seq: CheckpointSequenceNumber,
        tx_index_offset: u64,
    ) -> Vec<TransactionEffects> {
        let epoch = self.epoch_store.epoch();
        let accumulator_root_obj_initial_shared_version = self
            .epoch_store
            .epoch_start_config()
            .accumulator_root_obj_initial_shared_version()
            .expect("accumulator root object must exist");

        let builder = AccumulatorSettlementTxBuilder::new(
            None,
            sorted_root_effects,
            checkpoint_seq,
            tx_index_offset,
        );

        let settlement_digests: Vec<_> = builder
            .build_tx(
                self.epoch_store.protocol_config(),
                epoch,
                accumulator_root_obj_initial_shared_version,
                checkpoint_height,
                checkpoint_seq,
            )
            .into_iter()
            .map(|tx| *VerifiedTransaction::new_system_transaction(tx).digest())
            .collect();

        debug!(
            ?settlement_digests,
            ?settlement_key,
            "reading settlement effects from cache"
        );

        let settlement_effects = wait_for_effects_with_retry(
            self.effects_store.as_ref(),
            "CheckpointBuilder::settlement_effects",
            &settlement_digests,
            settlement_key,
        )
        .await;
        let (accounts_created, accounts_deleted) =
            accumulators::count_accumulator_object_changes(&settlement_effects);
        self.metrics
            .report_accumulator_account_changes(accounts_created, accounts_deleted);

        let barrier_digest = *VerifiedTransaction::new_system_transaction(
            accumulators::build_accumulator_barrier_tx(
                epoch,
                accumulator_root_obj_initial_shared_version,
                checkpoint_height,
                &settlement_effects,
            ),
        )
        .digest();

        let barrier_effects = wait_for_effects_with_retry(
            self.effects_store.as_ref(),
            "CheckpointBuilder::barrier_effects",
            &[barrier_digest],
            settlement_key,
        )
        .await;

        // Assert success here, in the builder task, before these effects are included in
        // the checkpoint. The settlement scheduler also asserts this, but it runs in a
        // separate task, so its assertion does not order against checkpoint persistence -
        // checking it here is what prevents a checkpoint from being built over the effects
        // of a failed settlement transaction.
        for fx in settlement_effects.iter().chain(barrier_effects.iter()) {
            assert!(
                fx.status().is_ok(),
                "settlement transaction cannot fail (digest: {:?}) {:#?}",
                fx.transaction_digest(),
                fx
            );
        }

        settlement_effects
            .into_iter()
            .chain(barrier_effects)
            .collect()
    }

    // Extracts the consensus commit prologue digest and effects from the root transactions.
    // The consensus commit prologue is expected to be the first transaction in the roots.
    fn extract_consensus_commit_prologue(
        &self,
        root_digests: &[TransactionDigest],
        root_effects: &[TransactionEffects],
    ) -> SuiResult<Option<(TransactionDigest, TransactionEffects)>> {
        let _scope = monitored_scope("CheckpointBuilder::extract_consensus_commit_prologue");
        if root_digests.is_empty() {
            return Ok(None);
        }

        // Reads the first transaction in the roots, and checks whether it is a consensus commit
        // prologue transaction. The consensus commit prologue transaction should be the first
        // transaction in the roots written by the consensus handler.
        let first_tx = self
            .state
            .get_transaction_cache_reader()
            .get_transaction_block(&root_digests[0])
            .expect("Transaction block must exist");

        Ok(first_tx
            .transaction_data()
            .is_consensus_commit_prologue()
            .then(|| {
                assert_eq!(first_tx.digest(), root_effects[0].transaction_digest());
                (*first_tx.digest(), root_effects[0].clone())
            }))
    }

    #[instrument(level = "debug", skip_all)]
    async fn write_checkpoint(
        &mut self,
        height: CheckpointHeight,
        new_checkpoint: (CheckpointSummary, CheckpointContents),
    ) -> SuiResult {
        let _scope = monitored_scope("CheckpointBuilder::write_checkpoint");
        let mut batch = self.store.tables.checkpoint_content.batch();

        let (summary, contents) = &new_checkpoint;
        debug!(
            checkpoint_commit_height = height,
            checkpoint_seq = summary.sequence_number,
            contents_digest = ?contents.digest(),
            "writing checkpoint",
        );

        if let Some(previously_computed_summary) = self
            .store
            .tables
            .locally_computed_checkpoints
            .get(&summary.sequence_number)?
            && previously_computed_summary.digest() != summary.digest()
        {
            // The builder re-derived this sequence with a different result than a previous run
            // (e.g. after a binary upgrade), which may already have signed and sent its result
            // to consensus. No certified checkpoint proves which result is canonical, so the
            // marker carries no certified digest and is never cleared automatically.
            if let Err(e) = self.store.record_checkpoint_fork_detected(
                summary.sequence_number,
                previously_computed_summary.digest(),
                None,
            ) {
                error!("Failed to record checkpoint fork in database: {:?}", e);
            }
            fatal!(
                "Checkpoint {} was previously built with a different result: previously_computed_summary {:?} vs current_summary {:?}",
                summary.sequence_number,
                previously_computed_summary.digest(),
                summary.digest()
            );
        }

        self.metrics
            .transactions_included_in_checkpoint
            .inc_by(contents.size() as u64);
        let sequence_number = summary.sequence_number;
        self.metrics
            .last_constructed_checkpoint
            .set(sequence_number as i64);

        batch.insert_batch(
            &self.store.tables.checkpoint_content,
            [(contents.digest(), contents)],
        )?;

        batch.insert_batch(
            &self.store.tables.locally_computed_checkpoints,
            [(sequence_number, summary)],
        )?;

        batch.write()?;

        // Send checkpoint sigs to consensus.
        self.output
            .checkpoint_created(summary, contents, &self.epoch_store, &self.store)
            .await?;

        if let Some(certified_checkpoint) = self
            .store
            .tables
            .certified_checkpoints
            .get(summary.sequence_number())?
        {
            self.store
                .check_for_checkpoint_fork(summary, &certified_checkpoint.into());
        }

        self.notify_aggregator.notify_one();
        self.epoch_store
            .process_constructed_checkpoint(height, new_checkpoint.0);
        Ok(())
    }

    fn load_last_built_checkpoint_summary(
        epoch_store: &AuthorityPerEpochStore,
        store: &CheckpointStore,
    ) -> SuiResult<Option<(CheckpointSequenceNumber, CheckpointSummary)>> {
        let mut last_checkpoint = epoch_store.last_built_checkpoint_summary()?;
        if last_checkpoint.is_none() {
            let epoch = epoch_store.epoch();
            if epoch > 0 {
                let previous_epoch = epoch - 1;
                let last_verified = store.get_epoch_last_checkpoint(previous_epoch)?;
                last_checkpoint = last_verified.map(VerifiedCheckpoint::into_summary_and_sequence);
                if let Some((ref seq, _)) = last_checkpoint {
                    debug!(
                        "No checkpoints in builder DB, taking checkpoint from previous epoch with sequence {seq}"
                    );
                } else {
                    // This is some serious bug with when CheckpointBuilder started so surfacing it via panic
                    panic!("Can not find last checkpoint for previous epoch {previous_epoch}");
                }
            }
        }
        Ok(last_checkpoint)
    }

    #[instrument(level = "debug", skip_all)]
    async fn create_checkpoint(
        &self,
        all_effects: Vec<TransactionEffects>,
        details: &PendingCheckpointInfo,
        all_roots: &HashSet<TransactionDigest>,
    ) -> CheckpointBuilderResult<(CheckpointSummary, CheckpointContents)> {
        let _scope = monitored_scope("CheckpointBuilder::create_checkpoint");

        let last_checkpoint =
            Self::load_last_built_checkpoint_summary(&self.epoch_store, &self.store)?;
        let last_checkpoint_seq = last_checkpoint.as_ref().map(|(seq, _)| *seq);
        debug!(
            checkpoint_commit_height = details.checkpoint_height,
            next_checkpoint_seq = last_checkpoint_seq.unwrap_or_default() + 1,
            checkpoint_timestamp = details.timestamp_ms,
            "Creating checkpoint for {} transactions",
            all_effects.len(),
        );

        let all_digests: Vec<_> = all_effects
            .iter()
            .map(|effect| *effect.transaction_digest())
            .collect();
        let transaction_blocks = self
            .state
            .get_transaction_cache_reader()
            .multi_get_transaction_blocks(&all_digests);
        let mut transactions = Vec::with_capacity(all_effects.len());
        let mut transaction_keys = Vec::with_capacity(all_effects.len());
        let mut randomness_rounds = BTreeMap::new();
        {
            let _guard = monitored_scope("CheckpointBuilder::wait_for_transactions_sequenced");
            debug!(
                ?last_checkpoint_seq,
                "Waiting for {:?} certificates to appear in consensus",
                all_effects.len()
            );

            for (effects, transaction) in all_effects
                .iter()
                .zip_debug_eq(transaction_blocks.into_iter())
            {
                let transaction = transaction
                    .unwrap_or_else(|| panic!("Could not find executed transaction {:?}", effects));
                match transaction.inner().transaction_data().kind() {
                    TransactionKind::ConsensusCommitPrologue(_)
                    | TransactionKind::ConsensusCommitPrologueV2(_)
                    | TransactionKind::ConsensusCommitPrologueV3(_)
                    | TransactionKind::ConsensusCommitPrologueV4(_)
                    | TransactionKind::AuthenticatorStateUpdate(_) => {
                        // ConsensusCommitPrologue and AuthenticatorStateUpdate are guaranteed to be
                        // processed before we reach here.
                    }
                    TransactionKind::ProgrammableSystemTransaction(_) => {
                        // settlement transactions are added by checkpoint builder
                    }
                    TransactionKind::ChangeEpoch(_)
                    | TransactionKind::Genesis(_)
                    | TransactionKind::EndOfEpochTransaction(_) => {
                        fatal!(
                            "unexpected transaction in checkpoint effects: {:?}",
                            transaction
                        );
                    }
                    TransactionKind::RandomnessStateUpdate(rsu) => {
                        randomness_rounds
                            .insert(*effects.transaction_digest(), rsu.randomness_round);
                    }
                    TransactionKind::ProgrammableTransaction(_) => {
                        // Only transactions that are not roots should be included in the call to
                        // `consensus_messages_processed_notify`. roots come directly from the consensus
                        // commit and so are known to be processed already.
                        let digest = *effects.transaction_digest();
                        if !all_roots.contains(&digest) {
                            transaction_keys.push(SequencedConsensusTransactionKey::External(
                                ConsensusTransactionKey::Certificate(digest),
                            ));
                        }
                    }
                }
                transactions.push((*transaction).clone());
            }

            self.epoch_store
                .consensus_messages_processed_notify(transaction_keys)
                .await;
        }

        let signatures = self
            .epoch_store
            .user_signatures_for_checkpoint(&transactions, &all_digests);
        debug!(
            ?last_checkpoint_seq,
            "Received {} checkpoint user signatures from consensus",
            signatures.len()
        );

        let end_of_epoch_observation_keys: Option<Vec<_>> = if details.last_of_epoch {
            Some(
                transactions
                    .iter()
                    .flat_map(|tx| {
                        if let TransactionKind::ProgrammableTransaction(ptb) =
                            tx.transaction_data().kind()
                        {
                            itertools::Either::Left(
                                ptb.commands
                                    .iter()
                                    .map(ExecutionTimeObservationKey::from_command),
                            )
                        } else {
                            itertools::Either::Right(std::iter::empty())
                        }
                    })
                    .collect(),
            )
        } else {
            None
        };

        let epoch = self.epoch_store.epoch();
        let first_checkpoint_of_epoch = last_checkpoint
            .as_ref()
            .map(|(_, c)| c.epoch != epoch)
            .unwrap_or(true);
        if first_checkpoint_of_epoch {
            self.epoch_store
                .record_epoch_first_checkpoint_creation_time_metric();
        }
        let last_checkpoint_of_epoch = details.last_of_epoch;

        let sequence_number = details.checkpoint_seq;
        let timestamp_ms = details.timestamp_ms;
        if let Some((_, last_checkpoint)) = &last_checkpoint
            && last_checkpoint.timestamp_ms > timestamp_ms
        {
            debug_fatal!(
                "Decrease of checkpoint timestamp. Sequence: {}, previous: {}, current: {}",
                sequence_number,
                last_checkpoint.timestamp_ms,
                timestamp_ms
            );
        }

        let mut effects = all_effects;
        let mut signatures = signatures;
        let epoch_rolling_gas_cost_summary =
            self.get_epoch_total_gas_cost(last_checkpoint.as_ref().map(|(_, c)| c), &effects);

        let end_of_epoch_data = if last_checkpoint_of_epoch {
            let system_state_obj = self
                .augment_epoch_last_checkpoint(
                    &epoch_rolling_gas_cost_summary,
                    timestamp_ms,
                    &mut effects,
                    &mut signatures,
                    sequence_number,
                    end_of_epoch_observation_keys.expect(
                        "end_of_epoch_observation_keys must be populated for the last checkpoint",
                    ),
                    last_checkpoint_seq.unwrap_or_default(),
                )
                .await?;

            let committee = system_state_obj
                .get_current_epoch_committee()
                .committee()
                .clone();

            // This must happen after the call to augment_epoch_last_checkpoint,
            // otherwise we will not capture the change_epoch tx.
            let root_state_digest = {
                let state_acc = self
                    .global_state_hasher
                    .upgrade()
                    .expect("No checkpoints should be getting built after local configuration");
                let acc =
                    state_acc.accumulate_checkpoint(&effects, sequence_number, &self.epoch_store);

                state_acc
                    .wait_for_previous_running_root(&self.epoch_store, sequence_number)
                    .await?;

                state_acc.accumulate_running_root(&self.epoch_store, sequence_number, Some(acc))?;
                state_acc
                    .digest_epoch(self.epoch_store.clone(), sequence_number)
                    .await?
            };
            self.metrics.highest_accumulated_epoch.set(epoch as i64);
            info!("Epoch {epoch} root state hash digest: {root_state_digest:?}");

            let epoch_commitments = if self
                .epoch_store
                .protocol_config()
                .commit_root_state_digest()
            {
                vec![root_state_digest.into()]
            } else {
                vec![]
            };

            Some(EndOfEpochData {
                next_epoch_committee: committee.voting_rights,
                next_epoch_protocol_version: ProtocolVersion::new(
                    system_state_obj.protocol_version(),
                ),
                epoch_commitments,
            })
        } else {
            self.send_to_hasher
                .send((sequence_number, effects.clone()))
                .await?;

            None
        };
        let contents = if self.epoch_store.protocol_config().address_aliases() {
            CheckpointContents::new_v2(&effects, signatures)
        } else {
            CheckpointContents::new_with_digests_and_signatures(
                effects.iter().map(TransactionEffects::execution_digests),
                signatures
                    .into_iter()
                    .map(|sigs| sigs.into_iter().map(|(s, _)| s).collect())
                    .collect(),
            )
        };

        let num_txns = contents.size() as u64;

        let network_total_transactions = last_checkpoint
            .as_ref()
            .map(|(_, c)| c.network_total_transactions + num_txns)
            .unwrap_or(num_txns);

        let previous_digest = last_checkpoint.as_ref().map(|(_, c)| c.digest());

        let matching_randomness_rounds: Vec<_> = effects
            .iter()
            .filter_map(|e| randomness_rounds.get(e.transaction_digest()))
            .copied()
            .collect();

        let checkpoint_commitments = if self
            .epoch_store
            .protocol_config()
            .include_checkpoint_artifacts_digest_in_summary()
        {
            let artifacts = CheckpointArtifacts::from(&effects[..]);
            let artifacts_digest = artifacts.digest()?;
            vec![artifacts_digest.into()]
        } else {
            Default::default()
        };

        let summary = CheckpointSummary::new(
            self.epoch_store.protocol_config(),
            epoch,
            sequence_number,
            network_total_transactions,
            &contents,
            previous_digest,
            epoch_rolling_gas_cost_summary,
            end_of_epoch_data,
            timestamp_ms,
            matching_randomness_rounds,
            checkpoint_commitments,
        );
        summary.report_checkpoint_age(
            &self.metrics.last_created_checkpoint_age,
            &self.metrics.last_created_checkpoint_age_ms,
        );
        if last_checkpoint_of_epoch {
            info!(
                checkpoint_seq = sequence_number,
                "creating last checkpoint of epoch {}", epoch
            );
            if let Some(stats) = self.store.get_epoch_stats(epoch, &summary) {
                self.epoch_store
                    .report_epoch_metrics_at_last_checkpoint(stats);
            }
        }

        Ok((summary, contents))
    }

    fn get_epoch_total_gas_cost(
        &self,
        last_checkpoint: Option<&CheckpointSummary>,
        cur_checkpoint_effects: &[TransactionEffects],
    ) -> GasCostSummary {
        let (previous_epoch, previous_gas_costs) = last_checkpoint
            .map(|c| (c.epoch, c.epoch_rolling_gas_cost_summary.clone()))
            .unwrap_or_default();
        let current_gas_costs = GasCostSummary::new_from_txn_effects(cur_checkpoint_effects.iter());
        if previous_epoch == self.epoch_store.epoch() {
            // sum only when we are within the same epoch
            GasCostSummary::new(
                previous_gas_costs.computation_cost + current_gas_costs.computation_cost,
                previous_gas_costs.storage_cost + current_gas_costs.storage_cost,
                previous_gas_costs.storage_rebate + current_gas_costs.storage_rebate,
                previous_gas_costs.non_refundable_storage_fee
                    + current_gas_costs.non_refundable_storage_fee,
            )
        } else {
            current_gas_costs
        }
    }

    #[instrument(level = "error", skip_all)]
    async fn augment_epoch_last_checkpoint(
        &self,
        epoch_total_gas_cost: &GasCostSummary,
        epoch_start_timestamp_ms: CheckpointTimestamp,
        checkpoint_effects: &mut Vec<TransactionEffects>,
        signatures: &mut Vec<Vec<(GenericSignature, Option<SequenceNumber>)>>,
        checkpoint: CheckpointSequenceNumber,
        end_of_epoch_observation_keys: Vec<ExecutionTimeObservationKey>,
        // This may be less than `checkpoint - 1` if the end-of-epoch PendingCheckpoint produced
        // >1 checkpoint.
        last_checkpoint: CheckpointSequenceNumber,
    ) -> CheckpointBuilderResult<SuiSystemState> {
        let (system_state, effects) = self
            .state
            .create_and_execute_advance_epoch_tx(
                &self.epoch_store,
                epoch_total_gas_cost,
                checkpoint,
                epoch_start_timestamp_ms,
                end_of_epoch_observation_keys,
                last_checkpoint,
            )
            .await?;
        checkpoint_effects.push(effects);
        signatures.push(vec![]);
        Ok(system_state)
    }

    // Checks the invariants of the consensus commit prologue transactions in the checkpoint
    // in simtest.
    #[cfg(msim)]
    fn expensive_consensus_commit_prologue_invariants_check(
        &self,
        root_digests: &[TransactionDigest],
        sorted: &[TransactionEffects],
    ) {
        // Gets all the consensus commit prologue transactions from the roots.
        let root_txs = self
            .state
            .get_transaction_cache_reader()
            .multi_get_transaction_blocks(root_digests);
        let ccps = root_txs
            .iter()
            .filter_map(|tx| {
                if let Some(tx) = tx {
                    if tx.transaction_data().is_consensus_commit_prologue() {
                        Some(tx)
                    } else {
                        None
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        // There should be at most one consensus commit prologue transaction in the roots.
        assert!(ccps.len() <= 1);

        // Get all the transactions in the checkpoint.
        let txs = self
            .state
            .get_transaction_cache_reader()
            .multi_get_transaction_blocks(
                &sorted
                    .iter()
                    .map(|tx| tx.transaction_digest().clone())
                    .collect::<Vec<_>>(),
            );

        if ccps.len() == 0 {
            // If there is no consensus commit prologue transaction in the roots, then there should be no
            // consensus commit prologue transaction in the checkpoint.
            for tx in txs.iter() {
                if let Some(tx) = tx {
                    assert!(!tx.transaction_data().is_consensus_commit_prologue());
                }
            }
        } else {
            // If there is one consensus commit prologue, it must be the first one in the checkpoint.
            assert!(
                txs[0]
                    .as_ref()
                    .unwrap()
                    .transaction_data()
                    .is_consensus_commit_prologue()
            );

            assert_eq!(ccps[0].digest(), txs[0].as_ref().unwrap().digest());

            for tx in txs.iter().skip(1) {
                if let Some(tx) = tx {
                    assert!(!tx.transaction_data().is_consensus_commit_prologue());
                }
            }
        }
    }
}

async fn wait_for_effects_with_retry(
    effects_store: &dyn TransactionCacheRead,
    task_name: &'static str,
    digests: &[TransactionDigest],
    tx_key: TransactionKey,
) -> Vec<TransactionEffects> {
    let delay = if in_antithesis() {
        // antithesis pauses containers and threads for tens of seconds, so shorter
        // timeouts produce false positives
        60
    } else {
        5
    };
    loop {
        match tokio::time::timeout(Duration::from_secs(delay), async {
            effects_store
                .notify_read_executed_effects(task_name, digests)
                .await
        })
        .await
        {
            Ok(effects) => break effects,
            Err(_) => {
                debug_fatal!(
                    "Timeout waiting for transactions to be executed {:?}, retrying...",
                    tx_key
                );
            }
        }
    }
}

impl CheckpointAggregator {
    fn new(
        tables: Arc<CheckpointStore>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        notify: Arc<Notify>,
        receiver: mpsc::UnboundedReceiver<ReceivedCheckpointSignature>,
        output: Box<dyn CertifiedCheckpointOutput>,
        state: Arc<AuthorityState>,
        metrics: Arc<CheckpointMetrics>,
    ) -> Self {
        Self {
            store: tables,
            epoch_store,
            notify,
            receiver,
            pending: BTreeMap::new(),
            current: None,
            isolated_signers: Default::default(),
            output,
            state,
            metrics,
        }
    }

    async fn run(mut self) {
        info!("Starting CheckpointAggregator");
        loop {
            if let Err(e) = self.run_and_notify().await {
                error!(
                    "Error while aggregating checkpoint, will retry in 1s: {:?}",
                    e
                );
                self.metrics.checkpoint_errors.inc();
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }

            tokio::select! {
                Some(sig) = self.receiver.recv() => self.add_pending(sig),
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }

    fn add_pending(&mut self, signature: ReceivedCheckpointSignature) {
        self.pending
            .entry(signature.sequence_number)
            .or_default()
            .insert(signature);
    }

    /// Each certificate is announced before the next checkpoint is aggregated, because aggregation
    /// can wait for signature verification.
    async fn run_and_notify(&mut self) -> SuiResult {
        loop {
            // Drain all signatures that arrived since the last iteration into the pending buffer.
            while let Ok(sig) = self.receiver.try_recv() {
                self.add_pending(sig);
            }
            let summaries = self.run_inner().await?;
            if summaries.is_empty() {
                return Ok(());
            }
            for summary in summaries {
                self.output.certified_checkpoint_created(&summary).await?;
            }
        }
    }

    async fn run_inner(&mut self) -> SuiResult<Vec<CertifiedCheckpointSummary>> {
        let mut result = vec![];
        loop {
            let scope = monitored_scope("CheckpointAggregator");
            let next_to_certify = self.next_checkpoint_to_certify()?;
            // Discard buffered signatures for checkpoints already certified
            // (e.g. certified via StateSync before local aggregation completed).
            self.pending = self.pending.split_off(&next_to_certify);
            let current = if let Some(current) = &mut self.current {
                // It's possible that the checkpoint was already certified by
                // the rest of the network and we've already received the
                // certified checkpoint via StateSync. In this case, we reset
                // the current signature aggregator to the next checkpoint to
                // be certified
                if current.summary.sequence_number < next_to_certify {
                    assert_reachable!("skip checkpoint certification");
                    self.current = None;
                    continue;
                }
                current
            } else {
                let Some(summary) = self
                    .epoch_store
                    .get_built_checkpoint_summary(next_to_certify)?
                else {
                    return Ok(result);
                };
                self.current = Some(CheckpointSignatureAggregator::new(
                    summary,
                    self.epoch_store.committee().clone(),
                    self.isolated_signers.clone(),
                    self.store.clone(),
                    self.state.clone(),
                    self.metrics.clone(),
                ));
                self.current.as_mut().unwrap()
            };

            let seq = current.summary.sequence_number;
            let Some(sigs) = self.pending.remove(&seq) else {
                trace!(
                    checkpoint_seq =? seq,
                    "Not enough checkpoint signatures",
                );
                return Ok(result);
            };
            // The scope does not cover the wait for verification on a blocking thread.
            drop(scope);
            let signatures = current.verify(sigs.0).await;
            let _scope = monitored_scope("CheckpointAggregator");
            // State sync can certify the checkpoint while the signatures are verified.
            if seq < self.next_checkpoint_to_certify()? {
                self.current = None;
                continue;
            }
            let current = self.current.as_mut().expect("the aggregator was set above");
            for data in signatures {
                trace!(
                    checkpoint_seq = seq,
                    "Processing signature for checkpoint (digest: {:?}) from {:?}",
                    current.summary.digest(),
                    data.signature.authority.concise()
                );
                self.metrics
                    .checkpoint_participation
                    .with_label_values(&[&format!("{:?}", data.signature.authority.concise())])
                    .inc();
                if let Ok(auth_signature) = current.try_aggregate(data) {
                    debug!(
                        checkpoint_seq = seq,
                        "Successfully aggregated signatures for checkpoint (digest: {:?})",
                        current.summary.digest(),
                    );
                    let summary = VerifiedCheckpoint::new_unchecked(
                        CertifiedCheckpointSummary::new_from_data_and_sig(
                            current.summary.clone(),
                            auth_signature,
                        ),
                    );

                    self.store.insert_certified_checkpoint(&summary)?;
                    self.metrics.last_certified_checkpoint.set(seq as i64);
                    current.summary.report_checkpoint_age(
                        &self.metrics.last_certified_checkpoint_age,
                        &self.metrics.last_certified_checkpoint_age_ms,
                    );
                    result.push(summary.into_inner());
                    self.current = None;
                    return Ok(result);
                }
            }
            current.check_for_forks();
            break;
        }
        Ok(result)
    }

    fn next_checkpoint_to_certify(&self) -> SuiResult<CheckpointSequenceNumber> {
        Ok(self
            .store
            .tables
            .certified_checkpoints
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
            .transpose()?
            .map(|(seq, _)| seq + 1)
            .unwrap_or_default())
    }
}

/// Returns whether each signature over `summary` is valid. The first `batched` signatures are
/// checked together, and a batch that fails is split in halves, so that k invalid signatures among
/// n cost about 2k log n checks. The other signatures are checked one at a time.
fn verify_checkpoint_signatures(
    summary: &CheckpointSummary,
    committee: &Committee,
    signatures: &[AuthoritySignInfo],
    batched: usize,
) -> Vec<bool> {
    /// Returns whether every signature in `range` is valid. If `fails` is true, the range is known
    /// to hold an invalid signature, so it is split without a check.
    fn verify_range(
        batch: &SignaturesOverOneMessage,
        range: Range<usize>,
        valid: &mut [bool],
        fails: bool,
    ) -> bool {
        if range.is_empty() {
            return true;
        }
        if !fails && batch.verify(range.clone()).is_ok() {
            valid[range].fill(true);
            return true;
        }
        if range.len() == 1 {
            return false;
        }
        let middle = range.start + range.len() / 2;
        // Valid signatures always pass together. If the range failed and its left half passed,
        // the right half holds an invalid signature.
        let left = verify_range(batch, range.start..middle, valid, false);
        verify_range(batch, middle..range.end, valid, left);
        false
    }

    let signatures: Vec<_> = signatures.iter().collect();
    let batch = SignaturesOverOneMessage::new(
        &signatures,
        summary,
        Intent::sui_app(CheckpointSummary::SCOPE),
        committee,
    );
    let mut valid = vec![false; signatures.len()];
    verify_range(&batch, 0..batched, &mut valid, false);
    for (i, valid) in valid.iter_mut().enumerate().skip(batched) {
        *valid = batch.verify(i..i + 1).is_ok();
    }
    valid
}

impl CheckpointSignatureAggregator {
    fn new(
        summary: CheckpointSummary,
        committee: Arc<Committee>,
        isolated_signers: Arc<Mutex<HashSet<AuthorityName>>>,
        store: Arc<CheckpointStore>,
        state: Arc<AuthorityState>,
        metrics: Arc<CheckpointMetrics>,
    ) -> Self {
        Self {
            digest: summary.digest(),
            summary,
            signatures: StakeAggregator::new(committee.clone()),
            committee,
            other_signatures: Default::default(),
            invalid_signers: HashSet::new(),
            isolated_signers,
            reported_split_brain: (0, 0),
            reported_remote_fork: false,
            store,
            state,
            metrics,
        }
    }

    /// Drops unverified signatures over the local digest that are invalid or repeated. Block
    /// verification delivers signatures before consensus deduplicates them, so a validator can repeat
    /// one many times. The signatures are verified on a blocking thread, because one check takes
    /// about as long as two pairings.
    ///
    /// A signature over another digest cannot be verified without the other summary. It is kept for
    /// split brain detection, which can rely on it because the signer is the block author.
    async fn verify(
        &mut self,
        mut signatures: Vec<ReceivedCheckpointSignature>,
    ) -> Vec<ReceivedCheckpointSignature> {
        let digest = self.digest;
        let needs_verification =
            |s: &ReceivedCheckpointSignature| !s.verified && s.digest == digest;

        let mut checked: HashSet<AuthorityName> = self
            .signatures
            .keys()
            .chain(&self.invalid_signers)
            .copied()
            .collect();
        signatures.retain(|s| !needs_verification(s) || checked.insert(s.signature.authority));

        let isolated = self.isolated_signers.lock().clone();
        let mut unverified: Vec<AuthoritySignInfo> = signatures
            .iter()
            .filter(|s| needs_verification(s))
            .map(|s| s.signature.clone())
            .collect();
        if unverified.is_empty() {
            return signatures;
        }
        unverified.sort_by_key(|s| isolated.contains(&s.authority));
        let batched = unverified
            .iter()
            .filter(|s| !isolated.contains(&s.authority))
            .count();
        let summary = self.summary.clone();
        let committee = self.committee.clone();
        let valid = match tokio::task::spawn_blocking(move || {
            let valid = verify_checkpoint_signatures(&summary, &committee, &unverified, batched);
            unverified
                .iter()
                .map(|s| s.authority)
                .zip_eq(valid)
                .collect::<HashMap<_, _>>()
        })
        .await
        {
            Ok(valid) => valid,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // Only runtime shutdown cancels the task. The unverified signatures are dropped.
            Err(_) => {
                signatures.retain(|s| !needs_verification(s));
                return signatures;
            }
        };

        signatures.retain(|s| {
            if !needs_verification(s) {
                return true;
            }
            let signer = s.signature.authority;
            if valid[&signer] {
                self.metrics.verified_checkpoint_signatures.inc();
                self.metrics
                    .last_received_checkpoint_signatures
                    .with_label_values(&[&signer.concise().to_string()])
                    .set(s.sequence_number as i64);
                return true;
            }
            warn!(
                checkpoint_seq = self.summary.sequence_number,
                "Invalid checkpoint signature from validator {:?}",
                signer.concise(),
            );
            self.metrics
                .invalid_checkpoint_signatures
                .with_label_values(&[&format!("{:?}", signer.concise())])
                .inc();
            self.invalid_signers.insert(signer);
            self.isolated_signers.lock().insert(signer);
            false
        });
        signatures
    }

    #[allow(clippy::result_unit_err)]
    pub fn try_aggregate(
        &mut self,
        data: ReceivedCheckpointSignature,
    ) -> Result<AuthorityStrongQuorumSignInfo, ()> {
        if data.digest != self.digest {
            self.other_signatures.insert(data);
            return Err(());
        }
        let author = data.signature.authority;
        let envelope =
            SignedCheckpointSummary::new_from_data_and_sig(self.summary.clone(), data.signature);
        match self.signatures.insert(envelope) {
            InsertResult::QuorumReached(cert) => Ok(cert),
            InsertResult::NotEnoughVotes { .. } => Err(()),
            InsertResult::Failed { error } => {
                // ignore repeated signatures
                if !matches!(
                    error.as_inner(),
                    SuiErrorKind::StakeAggregatorRepeatedSigner {
                        conflicting_sig: false,
                        ..
                    },
                ) {
                    warn!(
                        checkpoint_seq = self.summary.sequence_number,
                        "Failed to aggregate new signature from validator {:?}: {:?}",
                        author.concise(),
                        error
                    );
                }
                Err(())
            }
        }
    }

    /// Each report queries other validators. The reported totals only increase, so a validator that
    /// keeps signing new digests cannot cause a report each time.
    fn should_report_split_brain(
        &mut self,
        voted_stake: StakeUnit,
        plurality_stake: StakeUnit,
    ) -> bool {
        let (reported_voted, reported_plurality) = self.reported_split_brain;
        self.reported_split_brain = (
            reported_voted.max(voted_stake),
            reported_plurality.max(plurality_stake),
        );
        self.reported_split_brain != (reported_voted, reported_plurality)
    }

    /// The signers of each digest and their stake.
    fn votes_by_digest(&self) -> BTreeMap<CheckpointDigest, (Vec<AuthorityName>, StakeUnit)> {
        let local = self.signatures.keys().map(|signer| (self.digest, *signer));
        let other = self
            .other_signatures
            .0
            .iter()
            .map(|s| (s.digest, s.signature.authority));
        let mut votes: BTreeMap<_, (Vec<AuthorityName>, StakeUnit)> = BTreeMap::new();
        for (digest, signer) in local.chain(other) {
            let (signers, stake) = votes.entry(digest).or_default();
            signers.push(signer);
            *stake += self.committee.weight(&signer);
        }
        votes
    }

    /// Reports if a quorum signed another digest, and if there is a split brain condition, defined
    /// as any state wherein it is no longer possible to achieve quorum on a checkpoint proposal,
    /// irrespective of the outcome of any outstanding votes.
    ///
    /// This must run after all available signatures are aggregated, because the outdated signature of
    /// a validator can come before its replacement.
    fn check_for_forks(&mut self) {
        debug!(
            checkpoint_seq = self.summary.sequence_number,
            "Checking for split brain condition"
        );
        let all_unique_values = self.votes_by_digest();
        let voters: HashSet<_> = all_unique_values.values().flat_map(|(v, _)| v).collect();
        let voted_stake: StakeUnit = voters.iter().map(|v| self.committee.weight(v)).sum();
        let uncommitted_stake = self.committee.total_votes() - voted_stake;
        let Some((plurality_digest, plurality_stake)) = all_unique_values
            .iter()
            .map(|(digest, (_, stake))| (*digest, *stake))
            .max_by_key(|(_, stake)| *stake)
        else {
            return;
        };
        let quorum = self.committee.threshold::<true>();

        if plurality_stake >= quorum && plurality_digest != self.digest {
            if !self.reported_remote_fork {
                self.reported_remote_fork = true;
                self.metrics.remote_checkpoint_forks.inc();
                warn!(
                    checkpoint_seq = self.summary.sequence_number,
                    "A quorum signed checkpoint digest {}, we have digest {}",
                    plurality_digest,
                    self.digest
                );
            }
            return;
        }
        if self.reported_remote_fork {
            return;
        }

        if uncommitted_stake + plurality_stake < quorum
            && self.should_report_split_brain(voted_stake, plurality_stake)
        {
            // TODO: at this point we should immediately halt processing
            // of new transaction certificates to avoid building on top of
            // forked output
            // self.halt_all_execution();

            let digests_by_stake_messages = all_unique_values
                .iter()
                .sorted_by_key(|(_, (_, stake))| -(*stake as i64))
                .map(|(digest, (_authorities, total_stake))| {
                    format!("{:?} (total stake: {})", digest, total_stake)
                })
                .collect::<Vec<String>>();
            fail_point_arg!("kill_split_brain_node", |(
                checkpoint_overrides,
                forked_authorities,
            ): (
                std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<u64, String>>>,
                std::sync::Arc<std::sync::Mutex<std::collections::HashSet<AuthorityName>>>,
            )| {
                #[cfg(msim)]
                {
                    if let (Ok(mut overrides), Ok(forked_authorities_set)) =
                        (checkpoint_overrides.lock(), forked_authorities.lock())
                    {
                        // Find the digest produced by non-forked authorities
                        let correct_digest = all_unique_values
                            .iter()
                            .find(|(_, (authorities, _))| {
                                // Check if any authority that produced this digest is NOT in the forked set
                                authorities
                                    .iter()
                                    .any(|auth| !forked_authorities_set.contains(auth))
                            })
                            .map(|(digest, _)| digest.to_string())
                            .unwrap_or_else(|| {
                                // Fallback: use the digest with the highest stake
                                all_unique_values
                                    .iter()
                                    .max_by_key(|(_, (_, stake))| *stake)
                                    .map(|(digest, _)| digest.to_string())
                                    .unwrap_or_else(|| self.digest.to_string())
                            });

                        overrides.insert(self.summary.sequence_number, correct_digest.clone());

                        tracing::error!(
                            fatal = true,
                            "Fork recovery test: detected split-brain for sequence number: {}, using digest: {}",
                            self.summary.sequence_number,
                            correct_digest
                        );
                    }
                }
            });

            debug_fatal!(
                "Split brain detected in checkpoint signature aggregation for checkpoint {:?}. Remaining stake: {:?}, Digests by stake: {:?}",
                self.summary.sequence_number,
                uncommitted_stake,
                digests_by_stake_messages
            );
            self.metrics.split_brain_checkpoint_forks.inc();

            let local_summary = self.summary.clone();
            let state = self.state.clone();
            let tables = self.store.clone();

            tokio::spawn(async move {
                diagnose_split_brain(all_unique_values, local_summary, state, tables).await;
            });
        }
    }
}

const SPLIT_BRAIN_QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// Create data dump containing relevant data for diagnosing cause of the
/// split brain by querying one disagreeing validator for full checkpoint contents.
/// To minimize peer chatter, we only query one validator at random from each
/// disagreeing faction, as all honest validators that participated in this round may
/// inevitably run the same process.
async fn diagnose_split_brain(
    all_unique_values: BTreeMap<CheckpointDigest, (Vec<AuthorityName>, StakeUnit)>,
    local_summary: CheckpointSummary,
    state: Arc<AuthorityState>,
    tables: Arc<CheckpointStore>,
) {
    debug!(
        checkpoint_seq = local_summary.sequence_number,
        "Running split brain diagnostics..."
    );
    let time = SystemTime::now();
    let local_checkpoint_contents =
        match tables.get_checkpoint_contents(&local_summary.content_digest) {
            Ok(Some(contents)) => contents,
            result => {
                error!(
                    "Could not read local contents of checkpoint {:?}, digest {:?}: {:?}",
                    local_summary.sequence_number,
                    local_summary.digest(),
                    result.err()
                );
                return;
            }
        };
    // collect one random disagreeing validator per differing digest
    let digest_to_validator = all_unique_values
        .iter()
        .filter(|(digest, _)| **digest != local_summary.digest())
        .filter_map(|(digest, (validators, _))| {
            Some((*digest, *validators.choose(&mut get_rng())?))
        })
        .collect::<HashMap<_, _>>();

    let epoch_store = state.load_epoch_store_one_call_per_task();
    let committee = epoch_store
        .epoch_start_state()
        .get_sui_committee_with_network_metadata();
    let network_config = default_mysten_network_config();
    // Validators and consensus observer full nodes run this query. The version is not available
    // in this crate.
    let client_type = if epoch_store.is_validator() {
        ClientType::Validator
    } else {
        ClientType::Fullnode
    };
    let network_clients = with_client_identity(
        make_network_authority_clients_with_tls(
            &committee,
            &network_config,
            tls_options(epoch_store.protocol_config()),
        ),
        &ClientIdentity::new(client_type, None),
    );
    // The queries must not keep the epoch store alive after the epoch ends.
    drop(epoch_store);

    // Query all disagreeing validators
    let response_futures = digest_to_validator.iter().map(|(digest, name)| {
        let client = network_clients.get(name);
        let request = CheckpointRequestV2 {
            sequence_number: Some(local_summary.sequence_number),
            request_content: true,
            certified: false,
        };
        async move {
            // The committee can be another one if the epoch changed after the report.
            let Some(client) = client else {
                error!("Validator {:?} is not in the current committee", name);
                return None;
            };
            let response = tokio::time::timeout(
                SPLIT_BRAIN_QUERY_TIMEOUT,
                client.handle_checkpoint_v2(request),
            )
            .await;
            let response = match response {
                Ok(Ok(response)) => response,
                error => {
                    error!(
                        "Failed to get checkpoint contents from validator {:?} for fork diagnostics: {:?}",
                        name,
                        error.map(|response| response.err())
                    );
                    return None;
                }
            };
            let (summary, contents) =
                pending_checkpoint(response, local_summary.sequence_number, name)?;
            Some((*name, *digest, summary, contents))
        }
    });
    let response_data: Vec<_> = futures::future::join_all(response_futures)
        .await
        .into_iter()
        .flatten()
        .collect();

    let local_contents_text = format!("{local_checkpoint_contents:?}");

    let local_summary_text = format!("{local_summary:?}");
    let local_validator = state.name.concise();
    let diff_patches = response_data
        .iter()
        .map(|(name, other_digest, other_summary, contents)| {
            let other_contents_text = format!("{contents:?}");
            let other_summary_text = format!("{other_summary:?}");
            let (local_transactions, local_effects): (Vec<_>, Vec<_>) = local_checkpoint_contents
                .iter()
                .map(|exec_digest| (exec_digest.transaction, exec_digest.effects))
                .unzip();
            let (other_transactions, other_effects): (Vec<_>, Vec<_>) = contents
                .iter()
                .map(|exec_digest| (exec_digest.transaction, exec_digest.effects))
                .unzip();
            let summary_patch = create_patch(&local_summary_text, &other_summary_text);
            let contents_patch = create_patch(&local_contents_text, &other_contents_text);
            let local_transactions_text = format!("{local_transactions:#?}");
            let other_transactions_text = format!("{other_transactions:#?}");
            let transactions_patch =
                create_patch(&local_transactions_text, &other_transactions_text);
            let local_effects_text = format!("{local_effects:#?}");
            let other_effects_text = format!("{other_effects:#?}");
            let effects_patch = create_patch(&local_effects_text, &other_effects_text);
            let seq_number = local_summary.sequence_number;
            let local_digest = local_summary.digest();
            let other_validator = name.concise();
            format!(
                "Checkpoint: {seq_number:?}\n\
                Local validator (original): {local_validator:?}, digest: {local_digest:?}\n\
                Other validator (modified): {other_validator:?}, digest: {other_digest:?}\n\n\
                Summary Diff: \n{summary_patch}\n\n\
                Contents Diff: \n{contents_patch}\n\n\
                Transactions Diff: \n{transactions_patch}\n\n\
                Effects Diff: \n{effects_patch}",
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n\n");

    let header = format!(
        "Checkpoint Fork Dump - Authority {local_validator:?}: \n\
        Datetime: {:?}",
        time
    );
    let fork_logs_text = format!("{header}\n\n{diff_patches}\n\n");
    if let Err(error) = write_fork_dump(&fork_logs_text) {
        error!("Failed to write checkpoint fork dump: {:?}", error);
    }
    debug!("{}", fork_logs_text);
}

fn write_fork_dump(text: &str) -> std::io::Result<()> {
    let path = tempfile::tempdir()?.keep().join("checkpoint_fork_dump.txt");
    File::create(path)?.write_all(text.as_bytes())
}

/// Returns the uncertified checkpoint in `response`, or logs an error if there is none.
fn pending_checkpoint(
    response: CheckpointResponseV2,
    sequence_number: CheckpointSequenceNumber,
    name: &AuthorityName,
) -> Option<(CheckpointSummary, CheckpointContents)> {
    let problem = match (response.checkpoint, response.contents) {
        (Some(CheckpointSummaryResponse::Pending(summary)), Some(contents)) => {
            return Some((summary, contents));
        }
        (Some(CheckpointSummaryResponse::Certified(_)), _) => "a certified checkpoint",
        (None, _) => "no summary",
        (_, None) => "no contents",
    };
    error!(
        "Expected pending checkpoint {:?}, but got {} from validator {:?}",
        sequence_number, problem, name
    );
    None
}

pub trait CheckpointServiceNotify {
    /// The signer must be the author of the block that has the message.
    fn notify_checkpoint_signature(&self, info: ReceivedCheckpointSignature) -> SuiResult;

    fn notify_checkpoint(&self) -> SuiResult;
}

#[allow(clippy::large_enum_variant)]
enum CheckpointServiceState {
    Unstarted(
        (
            CheckpointBuilder,
            CheckpointAggregator,
            CheckpointStateHasher,
        ),
    ),
    Started,
}

impl CheckpointServiceState {
    fn take_unstarted(
        &mut self,
    ) -> (
        CheckpointBuilder,
        CheckpointAggregator,
        CheckpointStateHasher,
    ) {
        let mut state = CheckpointServiceState::Started;
        std::mem::swap(self, &mut state);

        match state {
            CheckpointServiceState::Unstarted((builder, aggregator, hasher)) => {
                (builder, aggregator, hasher)
            }
            CheckpointServiceState::Started => panic!("CheckpointServiceState is already started"),
        }
    }
}

pub struct CheckpointService {
    tables: Arc<CheckpointStore>,
    notify_builder: Arc<Notify>,
    signature_sender: mpsc::UnboundedSender<ReceivedCheckpointSignature>,
    // A notification for the current highest built sequence number.
    highest_currently_built_seq_tx: watch::Sender<CheckpointSequenceNumber>,
    // The highest sequence number that had already been built at the time CheckpointService
    // was constructed
    highest_previously_built_seq: CheckpointSequenceNumber,
    metrics: Arc<CheckpointMetrics>,
    state: Mutex<CheckpointServiceState>,
}

impl CheckpointService {
    /// Constructs a new CheckpointService in an un-started state.
    // The signature channel is unbounded because notify_checkpoint_signature is called from a
    // sync context (consensus_validator.rs implements a sync external trait) and cannot block.
    // The channel is consumed by a single async aggregator task that drains it continuously, so
    // unbounded growth is not a concern in practice.
    #[allow(clippy::disallowed_methods)]
    pub fn build(
        state: Arc<AuthorityState>,
        checkpoint_store: Arc<CheckpointStore>,
        epoch_store: Arc<AuthorityPerEpochStore>,
        effects_store: Arc<dyn TransactionCacheRead>,
        global_state_hasher: Weak<GlobalStateHasher>,
        checkpoint_output: Box<dyn CheckpointOutput>,
        certified_checkpoint_output: Box<dyn CertifiedCheckpointOutput>,
        metrics: Arc<CheckpointMetrics>,
    ) -> Arc<Self> {
        info!("Starting checkpoint service");
        Self::initialize_accumulator_account_metrics(&state, &epoch_store, &metrics);
        let notify_builder = Arc::new(Notify::new());
        let notify_aggregator = Arc::new(Notify::new());

        // We may have built higher checkpoint numbers before restarting.
        let highest_previously_built_seq = checkpoint_store
            .get_latest_locally_computed_checkpoint()
            .expect("failed to get latest locally computed checkpoint")
            .map(|s| s.sequence_number)
            .unwrap_or(0);

        let highest_currently_built_seq =
            CheckpointBuilder::load_last_built_checkpoint_summary(&epoch_store, &checkpoint_store)
                .expect("epoch should not have ended")
                .map(|(seq, _)| seq)
                .unwrap_or(0);

        let (highest_currently_built_seq_tx, _) = watch::channel(highest_currently_built_seq);

        let (signature_sender, signature_receiver) = mpsc::unbounded_channel();

        let aggregator = CheckpointAggregator::new(
            checkpoint_store.clone(),
            epoch_store.clone(),
            notify_aggregator.clone(),
            signature_receiver,
            certified_checkpoint_output,
            state.clone(),
            metrics.clone(),
        );

        let (send_to_hasher, receive_from_builder) = mpsc::channel(16);

        let ckpt_state_hasher = CheckpointStateHasher::new(
            epoch_store.clone(),
            global_state_hasher.clone(),
            receive_from_builder,
        );

        let builder = CheckpointBuilder::new(
            state.clone(),
            checkpoint_store.clone(),
            epoch_store.clone(),
            notify_builder.clone(),
            effects_store,
            global_state_hasher,
            send_to_hasher,
            checkpoint_output,
            notify_aggregator.clone(),
            highest_currently_built_seq_tx.clone(),
            metrics.clone(),
        );

        Arc::new(Self {
            tables: checkpoint_store,
            notify_builder,
            signature_sender,
            highest_currently_built_seq_tx,
            highest_previously_built_seq,
            metrics,
            state: Mutex::new(CheckpointServiceState::Unstarted((
                builder,
                aggregator,
                ckpt_state_hasher,
            ))),
        })
    }

    fn initialize_accumulator_account_metrics(
        state: &AuthorityState,
        epoch_store: &AuthorityPerEpochStore,
        metrics: &CheckpointMetrics,
    ) {
        if !epoch_store.protocol_config().enable_accumulators() {
            return;
        }

        let object_store = state.get_object_store();
        match accumulator_metadata::get_accumulator_object_count(object_store.as_ref()) {
            Ok(Some(count)) => metrics.initialize_accumulator_accounts_live(count),
            Ok(None) => {}
            Err(e) => fatal!("failed to initialize accumulator account metrics: {e}"),
        }
    }

    /// Starts the CheckpointService.
    ///
    /// This function blocks until the CheckpointBuilder re-builds all checkpoints that had
    /// been built before the most recent restart. You can think of this as a WAL replay
    /// operation. Upon startup, we may have a number of consensus commits and resulting
    /// checkpoints that were built but not committed to disk. We want to reprocess the
    /// commits and rebuild the checkpoints before starting normal operation.
    pub async fn spawn(
        &self,
        epoch_store: Arc<AuthorityPerEpochStore>,
        consensus_replay_waiter: Option<ReplayWaiter>,
    ) {
        let (builder, aggregator, state_hasher) = self.state.lock().take_unstarted();

        // Clean up state hashes computed after the last built checkpoint
        // This prevents ECMH divergence after fork recovery restarts

        // Note: there is a rare crash recovery edge case where we write the builder
        // summary, but crash before we can bump the highest executed checkpoint.
        // If we committed the builder summary, it was certified and unforked, so there
        // is no need to clear that state hash. If we do clear it, then checkpoint executor
        // will wait forever for checkpoint builder to produce the state hash, which will
        // never happen.
        let last_persisted_builder_seq = epoch_store
            .last_persisted_checkpoint_builder_summary()
            .expect("epoch should not have ended")
            .map(|s| s.summary.sequence_number);

        let last_executed_seq = self
            .tables
            .get_highest_executed_checkpoint()
            .expect("Failed to get highest executed checkpoint")
            .map(|checkpoint| *checkpoint.sequence_number());

        if let Some(last_committed_seq) = last_persisted_builder_seq.max(last_executed_seq) {
            if let Err(e) = builder
                .epoch_store
                .clear_state_hashes_after_checkpoint(last_committed_seq)
            {
                error!(
                    "Failed to clear state hashes after checkpoint {}: {:?}",
                    last_committed_seq, e
                );
            } else {
                info!(
                    "Cleared state hashes after checkpoint {} to ensure consistent ECMH computation",
                    last_committed_seq
                );
            }
        }

        let (builder_finished_tx, builder_finished_rx) = tokio::sync::oneshot::channel();

        let state_hasher_task = spawn_monitored_task!(state_hasher.run());
        let aggregator_task = spawn_monitored_task!(aggregator.run());

        spawn_monitored_task!(async move {
            epoch_store
                .within_alive_epoch(async move {
                    builder.run(consensus_replay_waiter).await;
                    builder_finished_tx.send(()).ok();
                })
                .await
                .ok();

            // state hasher will terminate as soon as it has finished processing all messages from builder
            state_hasher_task
                .await
                .expect("state hasher should exit normally");

            // builder must shut down before aggregator and state_hasher, since it sends
            // messages to them
            aggregator_task.abort();
            aggregator_task.await.ok();
        });

        // If this times out, the validator may still start up. The worst that can
        // happen is that we will crash later on instead of immediately. The eventual
        // crash would occur because we may be missing transactions that are below the
        // highest_synced_checkpoint watermark, which can cause a crash in
        // `CheckpointExecutor::extract_randomness_rounds`.
        let rebuild_timeout = if mysten_common::in_antithesis() {
            // Antithesis can pause nodes and executor threads throughout restart recovery.
            Duration::from_secs(240)
        } else {
            Duration::from_secs(120)
        };
        if tokio::time::timeout(rebuild_timeout, async move {
            tokio::select! {
                _ = builder_finished_rx => { debug!("CheckpointBuilder finished"); }
                _ = self.wait_for_rebuilt_checkpoints() => (),
            }
        })
        .await
        .is_err()
        {
            debug_fatal!("Timed out waiting for checkpoints to be rebuilt");
        }
    }
}

impl CheckpointService {
    /// Waits until all checkpoints had been built before the node restarted
    /// are rebuilt. This is required to preserve the invariant that all checkpoints
    /// (and their transactions) below the highest_synced_checkpoint watermark are
    /// available. Once the checkpoints are constructed, we can be sure that the
    /// transactions have also been executed.
    pub async fn wait_for_rebuilt_checkpoints(&self) {
        let highest_previously_built_seq = self.highest_previously_built_seq;
        let mut rx = self.highest_currently_built_seq_tx.subscribe();
        let mut highest_currently_built_seq = *rx.borrow_and_update();
        info!(
            "Waiting for checkpoints to be rebuilt, previously built seq: {highest_previously_built_seq}, currently built seq: {highest_currently_built_seq}"
        );
        loop {
            if highest_currently_built_seq >= highest_previously_built_seq {
                info!("Checkpoint rebuild complete");
                break;
            }
            rx.changed().await.unwrap();
            highest_currently_built_seq = *rx.borrow_and_update();
        }
    }

    #[cfg(test)]
    fn write_and_notify_checkpoint_for_testing(
        &self,
        epoch_store: &AuthorityPerEpochStore,
        checkpoint: PendingCheckpoint,
    ) -> SuiResult {
        use crate::authority::authority_per_epoch_store::consensus_quarantine::ConsensusCommitOutput;

        let mut output = ConsensusCommitOutput::new(0);
        epoch_store.write_pending_checkpoint(&mut output, &checkpoint);
        output.set_default_commit_stats_for_testing();
        epoch_store.push_consensus_output_for_tests(output);
        self.notify_checkpoint()?;
        Ok(())
    }
}

impl CheckpointServiceNotify for CheckpointService {
    fn notify_checkpoint_signature(&self, info: ReceivedCheckpointSignature) -> SuiResult {
        let sequence = info.sequence_number;
        let signer = info.signature.authority.concise();

        if let Some(highest_verified_checkpoint) = self
            .tables
            .get_highest_verified_checkpoint()?
            .map(|x| *x.sequence_number())
            && sequence <= highest_verified_checkpoint
        {
            trace!(
                checkpoint_seq = sequence,
                "Ignore checkpoint signature from {} - already certified", signer,
            );
            self.metrics
                .last_ignored_checkpoint_signature_received
                .set(sequence as i64);
            return Ok(());
        }
        trace!(
            checkpoint_seq = sequence,
            "Received checkpoint signature, digest {} from {}", info.digest, signer,
        );
        // The aggregator sets this for a V3 signature after it verifies the signature.
        if info.verified {
            self.metrics
                .last_received_checkpoint_signatures
                .with_label_values(&[&signer.to_string()])
                .set(sequence as i64);
        }
        self.signature_sender.send(info).ok();
        Ok(())
    }

    fn notify_checkpoint(&self) -> SuiResult {
        self.notify_builder.notify_one();
        Ok(())
    }
}

// test helper
pub struct CheckpointServiceNoop {}
impl CheckpointServiceNotify for CheckpointServiceNoop {
    fn notify_checkpoint_signature(&self, _: ReceivedCheckpointSignature) -> SuiResult {
        Ok(())
    }

    fn notify_checkpoint(&self) -> SuiResult {
        Ok(())
    }
}

impl PendingCheckpoint {
    pub fn height(&self) -> CheckpointHeight {
        self.details.checkpoint_height
    }

    pub(crate) fn num_roots(&self) -> usize {
        self.roots.iter().map(|r| r.tx_roots.len()).sum()
    }
}

pin_project! {
    pub struct PollCounter<Fut> {
        #[pin]
        future: Fut,
        count: usize,
    }
}

impl<Fut> PollCounter<Fut> {
    pub fn new(future: Fut) -> Self {
        Self { future, count: 0 }
    }

    pub fn count(&self) -> usize {
        self.count
    }
}

impl<Fut: Future> Future for PollCounter<Fut> {
    type Output = (usize, Fut::Output);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        *this.count += 1;
        match this.future.poll(cx) {
            Poll::Ready(output) => Poll::Ready((*this.count, output)),
            Poll::Pending => Poll::Pending,
        }
    }
}

fn poll_count<Fut>(future: Fut) -> PollCounter<Fut> {
    PollCounter::new(future)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::test_authority_builder::TestAuthorityBuilder;
    use fastcrypto::traits::KeyPair as _;
    use futures::FutureExt as _;
    use futures::future::BoxFuture;
    use std::collections::HashMap;
    use std::ops::Deref;
    use sui_macros::sim_test;
    use sui_protocol_config::{Chain, ProtocolConfig};
    use sui_types::accumulator_event::AccumulatorEvent;
    use sui_types::base_types::{SequenceNumber, TransactionEffectsDigest};
    use sui_types::crypto::{AuthorityKeyPair, Signature};
    use sui_types::effects::{TransactionEffects, TransactionEvents};
    use sui_types::messages_checkpoint::SignedCheckpointSummary;
    use sui_types::transaction::VerifiedTransaction;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn test_clear_locally_computed_checkpoints_from_deletes_inclusive_range() {
        let store = CheckpointStore::new_for_tests();
        let protocol = sui_protocol_config::ProtocolConfig::get_for_max_version_UNSAFE();
        for seq in 70u64..=80u64 {
            let contents =
                sui_types::messages_checkpoint::CheckpointContents::new_with_digests_only_for_tests(
                    [sui_types::base_types::ExecutionDigests::new(
                        sui_types::digests::TransactionDigest::random(),
                        sui_types::digests::TransactionEffectsDigest::ZERO,
                    )],
                );
            let summary = sui_types::messages_checkpoint::CheckpointSummary::new(
                &protocol,
                0,
                seq,
                0,
                &contents,
                None,
                sui_types::gas::GasCostSummary::default(),
                None,
                0,
                Vec::new(),
                Vec::new(),
            );
            store
                .tables
                .locally_computed_checkpoints
                .insert(&seq, &summary)
                .unwrap();
        }

        store
            .clear_locally_computed_checkpoints_from(76)
            .expect("clear should succeed");

        // Explicit boundary checks: 75 must remain, 76 must be deleted
        assert!(
            store
                .tables
                .locally_computed_checkpoints
                .get(&75)
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .tables
                .locally_computed_checkpoints
                .get(&76)
                .unwrap()
                .is_none()
        );

        for seq in 70u64..76u64 {
            assert!(
                store
                    .tables
                    .locally_computed_checkpoints
                    .get(&seq)
                    .unwrap()
                    .is_some()
            );
        }
        for seq in 76u64..=80u64 {
            assert!(
                store
                    .tables
                    .locally_computed_checkpoints
                    .get(&seq)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn test_fork_detection_storage() {
        let store = CheckpointStore::new_for_tests();
        store.set_binary_version("v1");
        // checkpoint fork
        let seq_num = 42;
        let digest = CheckpointDigest::random();
        let certified_digest = CheckpointDigest::random();

        assert!(store.get_checkpoint_fork_detected().unwrap().is_none());

        store
            .record_checkpoint_fork_detected(seq_num, digest, Some(certified_digest))
            .unwrap();

        let retrieved = store.get_checkpoint_fork_detected().unwrap();
        assert!(retrieved.is_some());
        let info = retrieved.unwrap();
        assert_eq!(info.checkpoint_seq, seq_num);
        assert_eq!(info.checkpoint_digest, digest);
        assert_eq!(info.certified_checkpoint_digest, Some(certified_digest));
        assert_eq!(info.binary_version, "v1");

        store.clear_checkpoint_fork_detected().unwrap();
        assert!(store.get_checkpoint_fork_detected().unwrap().is_none());

        // txn fork
        let tx_digest = TransactionDigest::random();
        let expected_effects = TransactionEffectsDigest::random();
        let actual_effects = TransactionEffectsDigest::random();

        assert!(store.get_transaction_fork_detected().unwrap().is_none());

        store
            .record_transaction_fork_detected(tx_digest, expected_effects, actual_effects, Some(7))
            .unwrap();

        let retrieved = store.get_transaction_fork_detected().unwrap();
        assert!(retrieved.is_some());
        let info = retrieved.unwrap();
        assert_eq!(info.tx_digest, tx_digest);
        assert_eq!(info.expected_effects_digest, expected_effects);
        assert_eq!(info.actual_effects_digest, actual_effects);
        assert_eq!(info.certified_checkpoint_seq, Some(7));
        assert_eq!(info.binary_version, "v1");

        store.clear_transaction_fork_detected().unwrap();
        assert!(store.get_transaction_fork_detected().unwrap().is_none());
    }

    #[sim_test]
    pub async fn checkpoint_builder_test() {
        telemetry_subscribers::init_for_testing();

        let mut protocol_config = ProtocolConfig::get_for_version(140.into(), Chain::Unknown);
        protocol_config.disable_accumulators_for_testing();
        // This fixture supplies historical effects dependencies rather than consensus input order.
        protocol_config.set_disable_effects_tx_dependencies_for_testing(false);
        let state = TestAuthorityBuilder::new()
            .with_protocol_config(protocol_config)
            .build()
            .await;

        let dummy_tx = VerifiedTransaction::new_authenticator_state_update(
            0,
            0,
            vec![],
            SequenceNumber::new(),
        );

        for i in 0..20 {
            state
                .database_for_testing()
                .perpetual_tables
                .transactions
                .insert(&d(i), dummy_tx.serializable_ref())
                .unwrap();
        }

        let mut store = HashMap::<TransactionDigest, TransactionEffects>::new();
        commit_cert_for_test(
            &mut store,
            state.clone(),
            d(1),
            vec![d(2), d(3)],
            GasCostSummary::new(11, 12, 11, 1),
        );
        commit_cert_for_test(
            &mut store,
            state.clone(),
            d(2),
            vec![d(3), d(4)],
            GasCostSummary::new(21, 22, 21, 1),
        );
        commit_cert_for_test(
            &mut store,
            state.clone(),
            d(3),
            vec![],
            GasCostSummary::new(31, 32, 31, 1),
        );
        commit_cert_for_test(
            &mut store,
            state.clone(),
            d(4),
            vec![],
            GasCostSummary::new(41, 42, 41, 1),
        );
        for i in [5, 6, 7, 10, 11, 12, 13] {
            commit_cert_for_test(
                &mut store,
                state.clone(),
                d(i),
                vec![],
                GasCostSummary::new(41, 42, 41, 1),
            );
        }
        for i in [15, 16, 17] {
            commit_cert_for_test(
                &mut store,
                state.clone(),
                d(i),
                vec![],
                GasCostSummary::new(51, 52, 51, 1),
            );
        }
        let all_digests: Vec<_> = store.keys().copied().collect();
        for digest in all_digests {
            let signature = Signature::Ed25519SuiSignature(Default::default()).into();
            state
                .epoch_store_for_testing()
                .test_insert_user_signature(digest, vec![(signature, None)]);
        }

        let (output, mut result) = mpsc::channel::<(CheckpointContents, CheckpointSummary)>(10);
        let (certified_output, mut certified_result) =
            mpsc::channel::<CertifiedCheckpointSummary>(10);
        let store = Arc::new(store);

        let ckpt_dir = tempfile::tempdir().unwrap();
        let checkpoint_store =
            CheckpointStore::new(ckpt_dir.path(), Arc::new(PrunerWatermarks::default()));
        let epoch_store = state.epoch_store_for_testing();

        let global_state_hasher = Arc::new(GlobalStateHasher::new_for_tests(
            state.get_global_state_hash_store().clone(),
        ));

        let checkpoint_service = CheckpointService::build(
            state.clone(),
            checkpoint_store,
            epoch_store.clone(),
            store,
            Arc::downgrade(&global_state_hasher),
            Box::new(output),
            Box::new(certified_output),
            CheckpointMetrics::new_for_tests(),
        );
        checkpoint_service.spawn(epoch_store.clone(), None).await;

        checkpoint_service
            .write_and_notify_checkpoint_for_testing(&epoch_store, p(0, vec![4], 0))
            .unwrap();
        checkpoint_service
            .write_and_notify_checkpoint_for_testing(&epoch_store, p(1, vec![1, 3], 2000))
            .unwrap();
        checkpoint_service
            .write_and_notify_checkpoint_for_testing(&epoch_store, p(2, vec![10, 11, 12, 13], 3000))
            .unwrap();
        checkpoint_service
            .write_and_notify_checkpoint_for_testing(&epoch_store, p(3, vec![15, 16, 17], 4000))
            .unwrap();
        checkpoint_service
            .write_and_notify_checkpoint_for_testing(&epoch_store, p(4, vec![5], 4001))
            .unwrap();
        checkpoint_service
            .write_and_notify_checkpoint_for_testing(&epoch_store, p(5, vec![6], 5000))
            .unwrap();

        let (c1c, c1s) = result.recv().await.unwrap();
        let (c2c, c2s) = result.recv().await.unwrap();

        let c1t = c1c.iter().map(|d| d.transaction).collect::<Vec<_>>();
        let c2t = c2c.iter().map(|d| d.transaction).collect::<Vec<_>>();
        assert_eq!(c1t, vec![d(4)]);
        assert_eq!(c1s.previous_digest, None);
        assert_eq!(c1s.sequence_number, 0);
        assert_eq!(
            c1s.epoch_rolling_gas_cost_summary,
            GasCostSummary::new(41, 42, 41, 1)
        );

        // Causal order places d(3) before d(1), which depends on it.
        assert_eq!(c2t, vec![d(3), d(1)]);
        assert_eq!(c2s.previous_digest, Some(c1s.digest()));
        assert_eq!(c2s.sequence_number, 1);
        assert_eq!(
            c2s.epoch_rolling_gas_cost_summary,
            GasCostSummary::new(83, 86, 83, 3)
        );

        // Each pending checkpoint produces exactly one checkpoint; splitting is
        // done in the consensus handler.
        let (c3c, c3s) = result.recv().await.unwrap();
        let c3t = c3c.iter().map(|d| d.transaction).collect::<Vec<_>>();
        assert_eq!(c3s.sequence_number, 2);
        assert_eq!(c3s.previous_digest, Some(c2s.digest()));
        assert_eq!(c3t, vec![d(10), d(11), d(12), d(13)]);

        let (c4c, c4s) = result.recv().await.unwrap();
        let c4t = c4c.iter().map(|d| d.transaction).collect::<Vec<_>>();
        assert_eq!(c4s.sequence_number, 3);
        assert_eq!(c4s.previous_digest, Some(c3s.digest()));
        assert_eq!(c4t, vec![d(15), d(16), d(17)]);

        let (c5c, c5s) = result.recv().await.unwrap();
        let c5t = c5c.iter().map(|d| d.transaction).collect::<Vec<_>>();
        assert_eq!(c5s.sequence_number, 4);
        assert_eq!(c5s.previous_digest, Some(c4s.digest()));
        assert_eq!(c5t, vec![d(5)]);

        let (c6c, c6s) = result.recv().await.unwrap();
        let c6t = c6c.iter().map(|d| d.transaction).collect::<Vec<_>>();
        assert_eq!(c6s.sequence_number, 5);
        assert_eq!(c6s.previous_digest, Some(c5s.digest()));
        assert_eq!(c6t, vec![d(6)]);

        let c1ss = SignedCheckpointSummary::new(c1s.epoch, c1s, state.secret.deref(), state.name);
        let c2ss = SignedCheckpointSummary::new(c2s.epoch, c2s, state.secret.deref(), state.name);

        checkpoint_service
            .notify_checkpoint_signature(ReceivedCheckpointSignature::new(
                &CheckpointSignatureMessage { summary: c2ss },
                1,
            ))
            .unwrap();
        checkpoint_service
            .notify_checkpoint_signature(ReceivedCheckpointSignature::new(
                &CheckpointSignatureMessage { summary: c1ss },
                1,
            ))
            .unwrap();

        let c1sc = certified_result.recv().await.unwrap();
        let c2sc = certified_result.recv().await.unwrap();
        assert_eq!(c1sc.sequence_number, 0);
        assert_eq!(c2sc.sequence_number, 1);
    }

    fn test_summary(timestamp_ms: u64) -> CheckpointSummary {
        CheckpointSummary::new(
            &ProtocolConfig::get_for_max_version_UNSAFE(),
            0,
            0,
            0,
            &CheckpointContents::new_with_digests_only_for_tests([]),
            None,
            GasCostSummary::default(),
            None,
            timestamp_ms,
            Vec::new(),
            Vec::new(),
        )
    }

    /// A signature over `test_summary(timestamp_ms)`.
    fn test_signature(
        timestamp_ms: u64,
        key: &AuthorityKeyPair,
        block_round: Round,
    ) -> ReceivedCheckpointSignature {
        let summary =
            SignedCheckpointSummary::new(0, test_summary(timestamp_ms), key, key.public().into());
        ReceivedCheckpointSignature::new(&CheckpointSignatureMessage { summary }, block_round)
    }

    /// An aggregator that has built `test_summary(0)`, and the keys of its committee.
    async fn test_aggregator() -> (CheckpointAggregator, Vec<AuthorityKeyPair>) {
        let (committee, keys) = Committee::new_simple_test_committee();
        let state = TestAuthorityBuilder::new().build().await;
        let store = CheckpointStore::new_for_tests();
        let metrics = CheckpointMetrics::new_for_tests();
        #[allow(clippy::disallowed_methods)]
        let (_, receiver) = mpsc::unbounded_channel();
        let mut aggregator = CheckpointAggregator::new(
            store.clone(),
            state.epoch_store_for_testing().clone(),
            Arc::new(Notify::new()),
            receiver,
            Box::new(LogCheckpointOutput::new(metrics.clone())),
            state.clone(),
            metrics.clone(),
        );
        aggregator.current = Some(CheckpointSignatureAggregator::new(
            test_summary(0),
            Arc::new(committee),
            aggregator.isolated_signers.clone(),
            store,
            state,
            metrics,
        ));
        (aggregator, keys)
    }

    #[test]
    fn latest_signatures_keep_two_digests_in_round_order() {
        let (_, keys) = Committee::new_simple_test_committee();
        let kept = |signatures: &[(u64, Round)]| {
            let mut latest = LatestSignatures::default();
            for (timestamp_ms, round) in signatures {
                latest.insert(test_signature(*timestamp_ms, &keys[0], *round));
            }
            // Another signer does not affect the result.
            latest.insert(test_signature(9, &keys[1], 100));
            assert_eq!(latest.0.len(), 3);
            let signer = keys[0].public().into();
            latest
                .0
                .iter()
                .filter(|s| s.signature.authority == signer)
                .map(|s| {
                    let timestamp_ms = (0..9).find(|t| test_summary(*t).digest() == s.digest);
                    (timestamp_ms.unwrap(), s.block_round)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(kept(&[(1, 1), (2, 2)]), [(1, 1), (2, 2)]);
        assert_eq!(kept(&[(1, 1), (2, 2), (3, 3)]), [(2, 2), (3, 3)]);
        // The block round decides which are kept, and the result has the order of arrival.
        assert_eq!(kept(&[(3, 3), (1, 1), (2, 2)]), [(3, 3), (2, 2)]);
        // A repeated signature counts with its latest round.
        assert_eq!(kept(&[(1, 1), (1, 1), (2, 2)]), [(1, 1), (2, 2)]);
        assert_eq!(kept(&[(1, 1), (2, 2), (1, 3), (3, 4)]), [(1, 3), (3, 4)]);
    }

    #[tokio::test]
    async fn replaced_signatures_certify_the_checkpoint() {
        let (mut aggregator, keys) = test_aggregator().await;
        // Validator 1 returns to its first digest, and does not send it again. Validator 2 stays on a
        // wrong digest. Validator 3 is repaired. A quorum seems unreachable without its last signature.
        for signature in [
            test_signature(0, &keys[0], 1),
            test_signature(0, &keys[1], 1),
            test_signature(1, &keys[1], 2),
            test_signature(1, &keys[2], 1),
            test_signature(2, &keys[3], 1),
            test_signature(3, &keys[3], 2),
            test_signature(0, &keys[3], 3),
        ] {
            aggregator.add_pending(signature);
        }
        assert_eq!(aggregator.run_inner().await.unwrap().len(), 1);
        assert_eq!(aggregator.metrics.split_brain_checkpoint_forks.get(), 0);
    }

    #[tokio::test]
    async fn signature_over_local_digest_is_kept() {
        let (mut aggregator, keys) = test_aggregator().await;
        aggregator.add_pending(test_signature(0, &keys[0], 1));
        assert!(aggregator.run_inner().await.unwrap().is_empty());
        for timestamp_ms in 1..10 {
            let round = timestamp_ms as Round + 1;
            aggregator.add_pending(test_signature(timestamp_ms, &keys[0], round));
            assert!(aggregator.run_inner().await.unwrap().is_empty());
        }
        let votes = aggregator.current.as_ref().unwrap().votes_by_digest();
        assert_eq!(votes.len(), 3);
        aggregator.add_pending(test_signature(0, &keys[1], 1));
        aggregator.add_pending(test_signature(0, &keys[2], 1));
        assert_eq!(aggregator.run_inner().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn quorum_for_another_digest_is_reported_once() {
        let (mut aggregator, keys) = test_aggregator().await;
        aggregator.add_pending(test_signature(0, &keys[0], 1));
        for key in &keys[1..] {
            aggregator.add_pending(test_signature(1, key, 1));
        }
        assert!(aggregator.run_inner().await.unwrap().is_empty());
        assert_eq!(aggregator.metrics.remote_checkpoint_forks.get(), 1);
        aggregator.add_pending(test_signature(1, &keys[0], 2));
        assert!(aggregator.run_inner().await.unwrap().is_empty());
        assert_eq!(aggregator.metrics.remote_checkpoint_forks.get(), 1);

        // Two validators leave the quorum, so that no digest can reach one. This is not a split brain,
        // because a certificate for the other digest can exist.
        for key in &keys[1..3] {
            aggregator.add_pending(test_signature(2, key, 2));
            aggregator.add_pending(test_signature(3, key, 3));
        }
        assert!(aggregator.run_inner().await.unwrap().is_empty());
        assert_eq!(aggregator.metrics.split_brain_checkpoint_forks.get(), 0);
    }

    /// Returns a V3 signature over `test_summary(timestamp_ms)`.
    fn test_signature_v3(
        timestamp_ms: u64,
        key: &AuthorityKeyPair,
        block_round: Round,
    ) -> ReceivedCheckpointSignature {
        let message = CheckpointSignatureMessageV3::new(
            0,
            &test_summary(timestamp_ms),
            key,
            key.public().into(),
        );
        ReceivedCheckpointSignature::new_v3(&message, block_round)
    }

    #[tokio::test]
    async fn v3_signatures_are_verified_before_aggregation() {
        let (mut aggregator, keys) = test_aggregator().await;
        let current = aggregator.current.as_mut().unwrap();
        let local = test_summary(0).digest();
        let mut invalid = test_signature_v3(1, &keys[0], 1);
        invalid.digest = local;

        // The invalid signature is dropped, and the valid one in the same batch is kept.
        let accepted = current
            .verify(vec![invalid, test_signature_v3(0, &keys[1], 1)])
            .await;
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].signature.authority, keys[1].public().into());
        assert_eq!(
            current
                .metrics
                .invalid_checkpoint_signatures
                .with_label_values(&[&format!(
                    "{:?}",
                    AuthorityName::from(keys[0].public()).concise()
                )])
                .get(),
            1
        );
        let signer = AuthorityName::from(keys[0].public());
        assert!(current.isolated_signers.lock().contains(&signer));
        // The signer is not checked again for this digest. A signature over another digest is not
        // verified.
        let accepted = current
            .verify(vec![
                test_signature_v3(0, &keys[0], 2),
                test_signature_v3(1, &keys[0], 2),
            ])
            .await;
        assert_eq!(accepted.len(), 1);
        assert_ne!(accepted[0].digest, local);

        // Two invalid signatures with a valid sum are dropped.
        let (mut first, mut second) = (
            test_signature_v3(0, &keys[2], 1),
            test_signature_v3(0, &keys[3], 1),
        );
        std::mem::swap(
            &mut first.signature.signature,
            &mut second.signature.signature,
        );
        assert!(current.verify(vec![first, second]).await.is_empty());
    }

    #[test]
    fn invalid_signatures_are_found_in_a_batch() {
        let (committee, keys) = Committee::new_simple_test_committee();
        let summary = test_summary(0);
        let signatures: Vec<_> = keys
            .iter()
            .map(|key| test_signature_v3(0, key, 1).signature)
            .collect();
        let wrong = test_signature_v3(1, &keys[0], 1).signature;
        for invalid in [vec![], vec![0], vec![3], vec![1, 2], vec![0, 1, 2, 3]] {
            let mut batch = signatures.clone();
            for i in &invalid {
                batch[*i].signature = wrong.signature.clone();
            }
            let expected: Vec<_> = (0..batch.len()).map(|i| !invalid.contains(&i)).collect();
            for batched in [0, 2, batch.len()] {
                assert_eq!(
                    verify_checkpoint_signatures(&summary, &committee, &batch, batched),
                    expected
                );
            }
        }
        assert!(verify_checkpoint_signatures(&summary, &committee, &[], 0).is_empty());
    }

    #[tokio::test]
    async fn v3_signatures_certify_the_checkpoint() {
        let (mut aggregator, keys) = test_aggregator().await;
        aggregator.add_pending(test_signature_v3(0, &keys[0], 1));
        assert!(aggregator.run_inner().await.unwrap().is_empty());
        // A signer that was aggregated is not verified again.
        let current = aggregator.current.as_mut().unwrap();
        assert!(
            current
                .verify(vec![test_signature_v3(0, &keys[0], 2)])
                .await
                .is_empty()
        );
        for key in &keys[1..3] {
            aggregator.add_pending(test_signature_v3(0, key, 1));
        }
        let certified = aggregator.run_inner().await.unwrap();
        assert_eq!(certified.len(), 1);
        let (committee, _) = Committee::new_simple_test_committee();
        certified[0]
            .verify_authority_signatures(&committee)
            .unwrap();
    }

    #[tokio::test]
    async fn split_brain_is_reported_when_the_stake_totals_grow() {
        let (mut aggregator, _) = test_aggregator().await;
        let current = aggregator.current.as_mut().unwrap();
        assert!(current.should_report_split_brain(7500, 2500));
        assert!(!current.should_report_split_brain(7500, 2500));
        assert!(current.should_report_split_brain(10000, 2500));
        assert!(current.should_report_split_brain(10000, 5000));
        // A validator that moves between digests does not cause more reports.
        assert!(!current.should_report_split_brain(10000, 2500));
        assert!(!current.should_report_split_brain(10000, 5000));
    }

    #[test]
    fn diagnosis_ignores_answers_without_a_pending_checkpoint() {
        let (committee, keys) = Committee::new_simple_test_committee();
        let summary = test_summary(0);
        let contents = CheckpointContents::new_with_digests_only_for_tests([]);
        let signatures = keys
            .iter()
            .map(|key| test_signature(0, key, 1).signature)
            .collect();
        let certified =
            CertifiedCheckpointSummary::new(summary.clone(), signatures, &committee).unwrap();
        let name = AuthorityName::from(keys[0].public());
        let answer = |checkpoint, contents| {
            pending_checkpoint(
                CheckpointResponseV2 {
                    checkpoint,
                    contents,
                },
                0,
                &name,
            )
        };
        let pending = Some(CheckpointSummaryResponse::Pending(summary));
        let certified = Some(CheckpointSummaryResponse::Certified(certified));
        assert!(answer(pending.clone(), Some(contents.clone())).is_some());
        assert!(answer(certified, Some(contents.clone())).is_none());
        assert!(answer(pending, None).is_none());
        assert!(answer(None, Some(contents)).is_none());
    }

    impl TransactionCacheRead for HashMap<TransactionDigest, TransactionEffects> {
        fn notify_read_executed_effects_may_fail(
            &self,
            _: &str,
            digests: &[TransactionDigest],
        ) -> BoxFuture<'_, SuiResult<Vec<TransactionEffects>>> {
            std::future::ready(Ok(digests
                .iter()
                .map(|d| self.get(d).expect("effects not found").clone())
                .collect()))
            .boxed()
        }

        fn notify_read_executed_effects_digests(
            &self,
            _: &str,
            digests: &[TransactionDigest],
        ) -> BoxFuture<'_, Vec<TransactionEffectsDigest>> {
            std::future::ready(
                digests
                    .iter()
                    .map(|d| {
                        self.get(d)
                            .map(|fx| fx.digest())
                            .expect("effects not found")
                    })
                    .collect(),
            )
            .boxed()
        }

        fn multi_get_executed_effects(
            &self,
            digests: &[TransactionDigest],
        ) -> Vec<Option<TransactionEffects>> {
            digests.iter().map(|d| self.get(d).cloned()).collect()
        }

        // Unimplemented methods - its unfortunate to have this big blob of useless code, but it wasn't
        // worth it to keep EffectsNotifyRead around just for these tests, as it caused a ton of
        // complication in non-test code. (e.g. had to implement EFfectsNotifyRead for all
        // ExecutionCacheRead implementors).

        fn multi_get_transaction_blocks(
            &self,
            _: &[TransactionDigest],
        ) -> Vec<Option<Arc<VerifiedTransaction>>> {
            unimplemented!()
        }

        fn multi_get_executed_effects_digests(
            &self,
            _: &[TransactionDigest],
        ) -> Vec<Option<TransactionEffectsDigest>> {
            unimplemented!()
        }

        fn multi_get_effects(
            &self,
            _: &[TransactionEffectsDigest],
        ) -> Vec<Option<TransactionEffects>> {
            unimplemented!()
        }

        fn multi_get_events(&self, _: &[TransactionDigest]) -> Vec<Option<TransactionEvents>> {
            unimplemented!()
        }

        fn take_accumulator_events(&self, _: &TransactionDigest) -> Option<Vec<AccumulatorEvent>> {
            unimplemented!()
        }

        fn get_unchanged_loaded_runtime_objects(
            &self,
            _digest: &TransactionDigest,
        ) -> Option<Vec<sui_types::storage::ObjectKey>> {
            unimplemented!()
        }

        fn transaction_executed_in_last_epoch(&self, _: &TransactionDigest, _: EpochId) -> bool {
            unimplemented!()
        }

        fn get_highest_pruned_effects_checkpoint(&self) -> Option<CheckpointSequenceNumber> {
            unimplemented!()
        }
    }

    #[async_trait::async_trait]
    impl CheckpointOutput for mpsc::Sender<(CheckpointContents, CheckpointSummary)> {
        async fn checkpoint_created(
            &self,
            summary: &CheckpointSummary,
            contents: &CheckpointContents,
            _epoch_store: &Arc<AuthorityPerEpochStore>,
            _checkpoint_store: &Arc<CheckpointStore>,
        ) -> SuiResult {
            self.try_send((contents.clone(), summary.clone())).unwrap();
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl CertifiedCheckpointOutput for mpsc::Sender<CertifiedCheckpointSummary> {
        async fn certified_checkpoint_created(
            &self,
            summary: &CertifiedCheckpointSummary,
        ) -> SuiResult {
            self.try_send(summary.clone()).unwrap();
            Ok(())
        }
    }

    fn p(i: u64, t: Vec<u8>, timestamp_ms: u64) -> PendingCheckpoint {
        PendingCheckpoint {
            roots: vec![CheckpointRoots {
                tx_roots: t
                    .into_iter()
                    .map(|t| TransactionKey::Digest(d(t)))
                    .collect(),
                settlement_root: None,
                height: i,
            }],
            details: PendingCheckpointInfo {
                timestamp_ms,
                last_of_epoch: false,
                checkpoint_height: i,
                consensus_commit_ref: CommitRef::default(),
                rejected_transactions_digest: Digest::default(),
                checkpoint_seq: i,
            },
        }
    }

    fn d(i: u8) -> TransactionDigest {
        let mut bytes: [u8; 32] = Default::default();
        bytes[0] = i;
        TransactionDigest::new(bytes)
    }

    fn e(
        transaction_digest: TransactionDigest,
        dependencies: Vec<TransactionDigest>,
        gas_used: GasCostSummary,
    ) -> TransactionEffects {
        let mut effects = TransactionEffects::default();
        *effects.transaction_digest_mut_for_testing() = transaction_digest;
        *effects.dependencies_mut_for_testing() = dependencies;
        *effects.gas_cost_summary_mut_for_testing() = gas_used;
        effects
    }

    fn commit_cert_for_test(
        store: &mut HashMap<TransactionDigest, TransactionEffects>,
        state: Arc<AuthorityState>,
        digest: TransactionDigest,
        dependencies: Vec<TransactionDigest>,
        gas_used: GasCostSummary,
    ) {
        let epoch_store = state.epoch_store_for_testing();
        let effects = e(digest, dependencies, gas_used);
        store.insert(digest, effects.clone());
        epoch_store.insert_executed_in_epoch(&digest);
    }
}
