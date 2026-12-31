// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::authority_store_tables::AuthorityPerpetualTables;
use crate::checkpoints::{CheckpointStore, CheckpointWatermark};
use anyhow::anyhow;
use mysten_metrics::monitored_scope;
#[cfg(not(tidehunter))]
use mysten_metrics::spawn_monitored_task;
#[cfg(not(tidehunter))]
use once_cell::sync::Lazy;
use prometheus::{
    IntCounter, IntGauge, Registry, register_int_counter_with_registry,
    register_int_gauge_with_registry,
};
#[cfg(tidehunter)]
use serde::de::DeserializeOwned;
#[cfg(not(tidehunter))]
use std::cmp::max;
use std::cmp::min;
#[cfg(not(tidehunter))]
use std::collections::{BTreeSet, HashMap};
#[cfg(not(tidehunter))]
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
#[cfg(not(tidehunter))]
use std::time::{SystemTime, UNIX_EPOCH};
use std::{sync::Arc, time::Duration};
use sui_config::node::AuthorityStorePruningConfig;
pub use sui_rpc_store::RetractionCursors;
use sui_rpc_store::Store as RpcStore;
#[cfg(not(tidehunter))]
use sui_types::base_types::VersionNumber;
use sui_types::committee::EpochId;
use sui_types::effects::TransactionEffects;
use sui_types::effects::TransactionEffectsAPI;
use sui_types::message_envelope::Message;
use sui_types::messages_checkpoint::{
    CheckpointContents, CheckpointDigest, CheckpointSequenceNumber,
};
use sui_types::{
    base_types::{ObjectID, SequenceNumber, TransactionDigest},
    storage::ObjectKey,
};
use tokio::sync::oneshot::{self, Sender};
use tokio::time::Instant;
use tracing::{debug, error, info, warn};
use typed_store::rocks::DBBatch;
#[cfg(not(tidehunter))]
use typed_store::rocksdb::LiveFile;
use typed_store::{Map, TypedStoreError};

#[cfg(not(tidehunter))]
static PERIODIC_PRUNING_TABLES: Lazy<BTreeSet<String>> = Lazy::new(|| {
    [
        "objects",
        "effects",
        "transactions",
        "events",
        "executed_effects",
        "executed_transactions_to_checkpoint",
    ]
    .into_iter()
    .map(|cf| cf.to_string())
    .collect()
});
pub const EPOCH_DURATION_MS_FOR_TESTING: u64 = 24 * 60 * 60 * 1000;
pub struct AuthorityStorePruner {
    _objects_pruner_cancel_handle: oneshot::Sender<()>,
}

#[derive(Default)]
pub struct PrunerWatermarks {
    pub epoch_id: Arc<AtomicU64>,
    pub checkpoint_id: Arc<AtomicU64>,
}

static MIN_PRUNING_TICK_DURATION_MS: u64 = 10 * 1000;

/// How many sequence numbers one pass of the summary pruner covers. A node that has kept every
/// summary deletes its backlog in steps of this many checkpoints, one step per pruning tick.
const MAX_CHECKPOINT_SUMMARIES_PER_PASS: u64 = 100_000;

pub struct AuthorityStorePruningMetrics {
    pub last_pruned_checkpoint: IntGauge,
    pub num_pruned_objects: IntCounter,
    pub num_pruned_tombstones: IntCounter,
    pub last_pruned_effects_checkpoint: IntGauge,
    pub num_epochs_to_retain_for_objects: IntGauge,
    pub num_epochs_to_retain_for_checkpoints: IntGauge,
    pub last_pruned_executed_tx_digests_epoch: IntGauge,
    pub checkpoint_summaries_pruned_below: IntGauge,
}

impl AuthorityStorePruningMetrics {
    pub fn new(registry: &Registry) -> Arc<Self> {
        let this = Self {
            last_pruned_checkpoint: register_int_gauge_with_registry!(
                "last_pruned_checkpoint",
                "Last pruned checkpoint",
                registry
            )
            .unwrap(),
            num_pruned_objects: register_int_counter_with_registry!(
                "num_pruned_objects",
                "Number of pruned objects",
                registry
            )
            .unwrap(),
            num_pruned_tombstones: register_int_counter_with_registry!(
                "num_pruned_tombstones",
                "Number of pruned tombstones",
                registry
            )
            .unwrap(),
            last_pruned_effects_checkpoint: register_int_gauge_with_registry!(
                "last_pruned_effects_checkpoint",
                "Last pruned effects checkpoint",
                registry
            )
            .unwrap(),
            num_epochs_to_retain_for_objects: register_int_gauge_with_registry!(
                "num_epochs_to_retain_for_objects",
                "Number of epochs to retain for objects",
                registry
            )
            .unwrap(),
            num_epochs_to_retain_for_checkpoints: register_int_gauge_with_registry!(
                "num_epochs_to_retain_for_checkpoints",
                "Number of epochs to retain for checkpoints",
                registry
            )
            .unwrap(),
            last_pruned_executed_tx_digests_epoch: register_int_gauge_with_registry!(
                "last_pruned_executed_tx_digests_epoch",
                "Highest epoch whose executed_transaction_digests entries have been pruned",
                registry
            )
            .unwrap(),
            checkpoint_summaries_pruned_below: register_int_gauge_with_registry!(
                "checkpoint_summaries_pruned_below",
                "Sequence number below which only genesis and end-of-epoch checkpoint summaries remain",
                registry
            )
            .unwrap(),
        };
        Arc::new(this)
    }

    pub fn new_for_test() -> Arc<Self> {
        Self::new(&Registry::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PruningMode {
    Objects,
    Checkpoints,
}

impl AuthorityStorePruner {
    /// prunes old versions of objects based on transaction effects
    #[cfg(not(tidehunter))]
    async fn prune_objects_and_indexes(
        transaction_effects: Vec<(CheckpointSequenceNumber, TransactionEffects)>,
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_number: CheckpointSequenceNumber,
        metrics: Arc<AuthorityStorePruningMetrics>,
        pruned_tx_seq_exclusive: u64,
        rpc_store: Option<&RpcStore>,
        retraction_cursors: &mut RetractionCursors,
        enable_pruning_tombstones: bool,
    ) -> anyhow::Result<()> {
        let _scope = monitored_scope("ObjectsLivePruner");
        let mut wb = perpetual_db.objects.batch();

        // Collect objects keys that need to be deleted from `transaction_effects`.
        let mut live_object_keys_to_prune = vec![];
        let mut object_tombstones_to_prune = vec![];
        for (_checkpoint, effects) in &transaction_effects {
            for (object_id, seq_number) in effects.modified_at_versions() {
                live_object_keys_to_prune.push(ObjectKey(object_id, seq_number));
            }

            if enable_pruning_tombstones {
                for deleted_object_key in effects.all_tombstones() {
                    object_tombstones_to_prune
                        .push(ObjectKey(deleted_object_key.0, deleted_object_key.1));
                }
            }
        }

        metrics
            .num_pruned_objects
            .inc_by(live_object_keys_to_prune.len() as u64);
        metrics
            .num_pruned_tombstones
            .inc_by(object_tombstones_to_prune.len() as u64);

        let mut updates: HashMap<ObjectID, (VersionNumber, VersionNumber)> = HashMap::new();
        for ObjectKey(object_id, seq_number) in live_object_keys_to_prune {
            updates
                .entry(object_id)
                .and_modify(|range| *range = (min(range.0, seq_number), max(range.1, seq_number)))
                .or_insert((seq_number, seq_number));
        }

        for (object_id, (min_version, max_version)) in updates {
            debug!(
                "Pruning object {:?} versions {:?} - {:?}",
                object_id, min_version, max_version
            );
            let start_range = ObjectKey(object_id, min_version);
            let end_range = ObjectKey(object_id, (max_version.value() + 1).into());
            wb.schedule_delete_range(&perpetual_db.objects, &start_range, &end_range)?;
        }

        // When enable_pruning_tombstones is enabled, instead of using range deletes, we need to do a scan of all the keys
        // for the deleted objects and then do point deletes to delete all the existing keys. This is because to improve read
        // performance, we set `ignore_range_deletions` on all read options, and using range delete to delete tombstones
        // may leak object (imagine a tombstone is compacted away, but earlier version is still not). Using point deletes
        // guarantees that all earlier versions are deleted in the database.
        if !object_tombstones_to_prune.is_empty() {
            let mut object_keys_to_delete = vec![];
            for ObjectKey(object_id, seq_number) in object_tombstones_to_prune {
                for result in perpetual_db.objects.safe_iter_with_bounds(
                    Some(ObjectKey(object_id, VersionNumber::MIN)),
                    Some(ObjectKey(object_id, seq_number.next())),
                ) {
                    let (object_key, _) = result?;
                    assert_eq!(object_key.0, object_id);
                    object_keys_to_delete.push(object_key);
                }
            }

            wb.delete_batch(&perpetual_db.objects, object_keys_to_delete)?;
        }

        perpetual_db.set_highest_pruned_checkpoint(&mut wb, checkpoint_number)?;
        metrics.last_pruned_checkpoint.set(checkpoint_number as i64);

        // Prune the embedded rpc-store's history cohort to the same floor
        // BEFORE committing the perpetual batch. The rpc-store's
        // `object_version_by_checkpoint` retraction is driven by the
        // effects passed here; if the perpetual floor committed first, a
        // crash between the two commits would resume the pruner past these
        // checkpoints and their effects would never be replayed, leaking
        // the rpc-store rows they retract. In this order a crash re-reads
        // the same checkpoints on restart (the perpetual floor has not
        // moved) and `prune_history_cohort` re-runs as an idempotent
        // no-op.
        if let Some(rpc_store) = rpc_store {
            sui_rpc_store::prune_history_cohort(
                rpc_store.db(),
                rpc_store.schema(),
                retraction_cursors,
                checkpoint_number,
                pruned_tx_seq_exclusive,
                &transaction_effects,
            )?;
            // Tests pause here to read the stores while the rpc-store is pruned and the object
            // versions are not yet.
            sui_macros::fail_point_async!("prune-objects-before-perpetual-commit");
        }

        wb.write()?;

        Ok(())
    }

    #[cfg(tidehunter)]
    async fn prune_objects_and_indexes(
        transaction_effects: Vec<(CheckpointSequenceNumber, TransactionEffects)>,
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_number: CheckpointSequenceNumber,
        metrics: Arc<AuthorityStorePruningMetrics>,
        pruned_tx_seq_exclusive: u64,
        rpc_store: Option<&RpcStore>,
        retraction_cursors: &mut RetractionCursors,
        _: bool,
    ) -> anyhow::Result<()> {
        let _scope = monitored_scope("ObjectsLivePruner");
        let mut wb = perpetual_db.objects.batch();
        let mut objects_to_prune = vec![];

        for (_checkpoint, effects) in &transaction_effects {
            for (object_id, version) in effects
                .modified_at_versions()
                .into_iter()
                .chain(effects.all_tombstones())
            {
                debug!("Pruning object {:?} version {:?}", object_id, version);
                objects_to_prune.push(ObjectKey(object_id, version));
            }
        }
        metrics
            .num_pruned_objects
            .inc_by(objects_to_prune.len() as u64);
        wb.delete_batch(&perpetual_db.objects, &objects_to_prune)?;

        perpetual_db.set_highest_pruned_checkpoint(&mut wb, checkpoint_number)?;
        metrics.last_pruned_checkpoint.set(checkpoint_number as i64);

        // Prune the embedded rpc-store's history cohort BEFORE committing
        // the perpetual batch; see the rocksdb variant above for the
        // crash-ordering rationale.
        if let Some(rpc_store) = rpc_store {
            sui_rpc_store::prune_history_cohort(
                rpc_store.db(),
                rpc_store.schema(),
                retraction_cursors,
                checkpoint_number,
                pruned_tx_seq_exclusive,
                &transaction_effects,
            )?;
            // Tests pause here to read the stores while the rpc-store is pruned and the object
            // versions are not yet.
            sui_macros::fail_point_async!("prune-objects-before-perpetual-commit");
        }

        wb.write()?;
        Ok(())
    }

    fn prune_checkpoints(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_db: &Arc<CheckpointStore>,
        checkpoint_number: CheckpointSequenceNumber,
        checkpoints_to_prune: Vec<CheckpointDigest>,
        checkpoint_content_to_prune: Vec<CheckpointContents>,
        effects_to_prune: &Vec<(CheckpointSequenceNumber, TransactionEffects)>,
        metrics: Arc<AuthorityStorePruningMetrics>,
    ) -> anyhow::Result<()> {
        let _scope = monitored_scope("EffectsLivePruner");

        let (perpetual_batch, checkpoints_batch) = Self::checkpoint_prune_batches(
            perpetual_db,
            checkpoint_db,
            checkpoint_number,
            checkpoints_to_prune,
            checkpoint_content_to_prune,
            effects_to_prune,
        )?;
        // The pruner resumes from `HighestPruned`, which only `checkpoints_batch`
        // advances. Committing `perpetual_batch` first means a crash between the
        // two writes re-runs these deletes on restart, while the contents that
        // list the transactions to delete are still present.
        perpetual_batch.write()?;
        checkpoints_batch.write()?;
        metrics
            .last_pruned_effects_checkpoint
            .set(checkpoint_number as i64);

        Ok(())
    }

    /// The batches that prune checkpoints up to and including
    /// `checkpoint_number`: the perpetual-store batch deletes their
    /// transaction data and advances the pruned-effects watermark; the
    /// checkpoint-store batch deletes their contents and advances
    /// `HighestPruned`.
    fn checkpoint_prune_batches(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_db: &Arc<CheckpointStore>,
        checkpoint_number: CheckpointSequenceNumber,
        checkpoints_to_prune: Vec<CheckpointDigest>,
        checkpoint_content_to_prune: Vec<CheckpointContents>,
        effects_to_prune: &Vec<(CheckpointSequenceNumber, TransactionEffects)>,
    ) -> anyhow::Result<(DBBatch, DBBatch)> {
        let mut perpetual_batch = perpetual_db.objects.batch();
        let transactions: Vec<_> = checkpoint_content_to_prune
            .iter()
            .flat_map(|content| content.iter().map(|tx| tx.transaction))
            .collect();

        perpetual_batch.delete_batch(&perpetual_db.transactions, transactions.iter())?;
        perpetual_batch.delete_batch(&perpetual_db.executed_effects, transactions.iter())?;
        perpetual_batch.delete_batch(
            &perpetual_db.executed_transactions_to_checkpoint,
            transactions.iter(),
        )?;

        let mut effect_digests = vec![];
        for (_checkpoint, effects) in effects_to_prune {
            let effects_digest = effects.digest();
            debug!("Pruning effects {:?}", effects_digest);
            effect_digests.push(effects_digest);

            if effects.events_digest().is_some() {
                perpetual_batch
                    .delete_batch(&perpetual_db.events_2, [effects.transaction_digest()])?;
            }
        }
        perpetual_batch.delete_batch(
            &perpetual_db.unchanged_loaded_runtime_objects,
            transactions.iter(),
        )?;
        perpetual_batch.delete_batch(&perpetual_db.effects, effect_digests)?;
        // Readers judge transaction-data availability by this watermark as well
        // as `HighestPruned`, so it lands in the same write as the deletes. A
        // re-run after a crash between the two writes can end below the
        // previous run, whose deletes are already durable, so the watermark
        // never moves backwards.
        let pruned_effects_checkpoint = perpetual_db
            .get_highest_pruned_effects_checkpoint()?
            .map_or(checkpoint_number, |pruned| pruned.max(checkpoint_number));
        perpetual_db.set_highest_pruned_effects_checkpoint(
            &mut perpetual_batch,
            pruned_effects_checkpoint,
        )?;

        let mut checkpoints_batch = checkpoint_db.tables.certified_checkpoints.batch();

        let checkpoint_content_digests =
            checkpoint_content_to_prune.iter().map(|ckpt| ckpt.digest());
        checkpoints_batch.delete_batch(
            &checkpoint_db.tables.checkpoint_content,
            checkpoint_content_digests.clone(),
        )?;
        checkpoints_batch.delete_batch(
            &checkpoint_db.tables.checkpoint_sequence_by_contents_digest,
            checkpoint_content_digests,
        )?;

        checkpoints_batch.delete_batch(
            &checkpoint_db.tables.checkpoint_by_digest,
            checkpoints_to_prune,
        )?;

        checkpoints_batch.insert_batch(
            &checkpoint_db.tables.watermarks,
            [(
                &CheckpointWatermark::HighestPruned,
                &(checkpoint_number, CheckpointDigest::random()),
            )],
        )?;

        Ok((perpetual_batch, checkpoints_batch))
    }

    /// The exclusive upper bound the embedded rpc-store imposes on the
    /// pruner's eligible range: one past the highest checkpoint every
    /// embedded-cohort pipeline has committed
    /// ([`sui_rpc_store::embedded_prunable_checkpoint`]). The indexer's
    /// backfill and gap-fill assemble full checkpoints from the
    /// perpetual and checkpoint stores, so pruning a checkpoint's data
    /// (contents, effects, or the object versions its transactions
    /// read) before every pipeline has committed it would stall the
    /// indexer permanently on a checkpoint that can no longer be
    /// served. `u64::MAX` (no bound) when no embedded store is
    /// configured; `0` (nothing eligible) while any cohort pipeline
    /// has no watermark yet.
    fn rpc_store_max_eligible_checkpoint(
        rpc_store: Option<&RpcStore>,
    ) -> anyhow::Result<CheckpointSequenceNumber> {
        let Some(rpc_store) = rpc_store else {
            return Ok(u64::MAX);
        };
        let indexed = sui_rpc_store::embedded_prunable_checkpoint(rpc_store.db())?;
        // The eligible bound is exclusive, so `indexed + 1` still
        // allows pruning the committed checkpoint itself.
        Ok(indexed.map_or(0, |c| c.saturating_add(1)))
    }

    /// Prunes old data based on effects from all checkpoints from epochs eligible for pruning
    pub async fn prune_objects_for_eligible_epochs(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_store: &Arc<CheckpointStore>,
        rpc_store: Option<&RpcStore>,
        retraction_cursors: &mut RetractionCursors,
        config: AuthorityStorePruningConfig,
        metrics: Arc<AuthorityStorePruningMetrics>,
        epoch_duration_ms: u64,
    ) -> anyhow::Result<()> {
        let _scope = monitored_scope("PruneObjectsForEligibleEpochs");
        let (mut max_eligible_checkpoint_number, epoch_id) = checkpoint_store
            .get_highest_executed_checkpoint()?
            .map(|c| (*c.sequence_number(), c.epoch))
            .unwrap_or_default();
        let pruned_checkpoint_number = perpetual_db
            .get_highest_pruned_checkpoint()?
            .unwrap_or_default();
        if config.smooth && config.num_epochs_to_retain > 0 {
            max_eligible_checkpoint_number = Self::smoothed_max_eligible_checkpoint_number(
                checkpoint_store,
                max_eligible_checkpoint_number,
                pruned_checkpoint_number,
                epoch_id,
                epoch_duration_ms,
                config.num_epochs_to_retain,
            )?;
        }
        let rpc_store_bound = Self::rpc_store_max_eligible_checkpoint(rpc_store)?;
        if rpc_store_bound < max_eligible_checkpoint_number {
            info!(
                "objects pruning gated by the embedded rpc-store indexer: \
                 max eligible checkpoint {} -> {}",
                max_eligible_checkpoint_number, rpc_store_bound,
            );
            max_eligible_checkpoint_number = rpc_store_bound;
        }
        Self::prune_for_eligible_epochs(
            perpetual_db,
            checkpoint_store,
            rpc_store,
            retraction_cursors,
            PruningMode::Objects,
            config.num_epochs_to_retain,
            pruned_checkpoint_number,
            max_eligible_checkpoint_number,
            config,
            metrics.clone(),
        )
        .await
    }

    pub async fn prune_checkpoints_for_eligible_epochs(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_store: &Arc<CheckpointStore>,
        rpc_store: Option<&RpcStore>,
        config: AuthorityStorePruningConfig,
        metrics: Arc<AuthorityStorePruningMetrics>,
        epoch_duration_ms: u64,
        pruner_watermarks: &Arc<PrunerWatermarks>,
    ) -> anyhow::Result<()> {
        let _scope = monitored_scope("PruneCheckpointsForEligibleEpochs");
        let pruned_checkpoint_number = checkpoint_store
            .get_highest_pruned_checkpoint_seq_number()?
            .unwrap_or(0);
        let (mut max_eligible_checkpoint, epoch_id) = checkpoint_store
            .get_highest_executed_checkpoint()?
            .map(|c| (*c.sequence_number(), c.epoch))
            .unwrap_or_default();
        if config.num_epochs_to_retain != u64::MAX {
            max_eligible_checkpoint = min(
                max_eligible_checkpoint,
                perpetual_db
                    .get_highest_pruned_checkpoint()?
                    .unwrap_or_default(),
            );
        }
        if config.smooth
            && let Some(num_epochs_to_retain) = config.num_epochs_to_retain_for_checkpoints
        {
            max_eligible_checkpoint = Self::smoothed_max_eligible_checkpoint_number(
                checkpoint_store,
                max_eligible_checkpoint,
                pruned_checkpoint_number,
                epoch_id,
                epoch_duration_ms,
                num_epochs_to_retain,
            )?;
        }
        // With `num_epochs_to_retain == u64::MAX` the objects floor
        // never advances, so the clamp above does not apply and the
        // rpc-store bound is the only thing keeping checkpoint contents
        // around for the indexer; apply it in both cases regardless.
        let rpc_store_bound = Self::rpc_store_max_eligible_checkpoint(rpc_store)?;
        if rpc_store_bound < max_eligible_checkpoint {
            info!(
                "checkpoint pruning gated by the embedded rpc-store indexer: \
                 max eligible checkpoint {} -> {}",
                max_eligible_checkpoint, rpc_store_bound,
            );
            max_eligible_checkpoint = rpc_store_bound;
        }
        debug!("Max eligible checkpoint {}", max_eligible_checkpoint);
        Self::prune_for_eligible_epochs(
            perpetual_db,
            checkpoint_store,
            rpc_store,
            // Checkpoints mode only prunes checkpoint tables and never calls
            // `prune_objects_and_indexes`; the default cursor is inert.
            &mut RetractionCursors::default(),
            PruningMode::Checkpoints,
            config
                .num_epochs_to_retain_for_checkpoints()
                .ok_or_else(|| anyhow!("config value not set"))?,
            pruned_checkpoint_number,
            max_eligible_checkpoint,
            config.clone(),
            metrics.clone(),
        )
        .await?;

        if let Some(num_epochs_to_retain) = config.num_epochs_to_retain_for_checkpoints() {
            Self::update_pruning_watermarks(
                perpetual_db,
                checkpoint_store,
                num_epochs_to_retain,
                pruner_watermarks,
                false,
            )?;
        }
        Self::prune_checkpoint_summaries(checkpoint_store, &metrics)
    }

    /// Deletes the checkpoint summaries below `HighestPruned`, other than genesis and the last
    /// checkpoint of each epoch (see [`CheckpointStore::prune_checkpoint_summaries`]).
    ///
    /// The summary at `HighestPruned` is kept: RPC reads the first transaction of the lowest
    /// available checkpoint from it. Both pruners walk the summaries upward from their own
    /// watermark, and neither watermark is below `HighestPruned` while that pruner runs: the
    /// checkpoint pruner starts at `HighestPruned`, and its eligible range is capped at the
    /// objects watermark whenever the objects pruner runs.
    fn prune_checkpoint_summaries(
        checkpoint_store: &Arc<CheckpointStore>,
        metrics: &AuthorityStorePruningMetrics,
    ) -> anyhow::Result<()> {
        let Some(highest_pruned) = checkpoint_store.get_highest_pruned_checkpoint_seq_number()?
        else {
            return Ok(());
        };
        if let Some(pruned_below) = checkpoint_store
            .prune_checkpoint_summaries(highest_pruned, MAX_CHECKPOINT_SUMMARIES_PER_PASS)?
        {
            info!("Pruned checkpoint summaries below {pruned_below}");
            metrics
                .checkpoint_summaries_pruned_below
                .set(pruned_below as i64);
        }
        Ok(())
    }

    /// Prunes old object versions based on effects from all checkpoints from epochs eligible for pruning
    pub async fn prune_for_eligible_epochs(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_store: &Arc<CheckpointStore>,
        rpc_store: Option<&RpcStore>,
        retraction_cursors: &mut RetractionCursors,
        mode: PruningMode,
        num_epochs_to_retain: u64,
        starting_checkpoint_number: CheckpointSequenceNumber,
        max_eligible_checkpoint: CheckpointSequenceNumber,
        config: AuthorityStorePruningConfig,
        metrics: Arc<AuthorityStorePruningMetrics>,
    ) -> anyhow::Result<()> {
        let _scope = monitored_scope("PruneForEligibleEpochs");

        let mut checkpoint_number = starting_checkpoint_number;
        let current_epoch = checkpoint_store
            .get_highest_executed_checkpoint()?
            .map(|c| c.epoch())
            .unwrap_or_default();

        let mut checkpoints_to_prune = vec![];
        let mut checkpoint_content_to_prune = vec![];
        // Each effect is tagged with the checkpoint it is pruned from so the
        // embedded rpc-store's `object_version_by_checkpoint` retraction can
        // keep each object's anchor at its true supersession checkpoint.
        let mut effects_to_prune: Vec<(CheckpointSequenceNumber, TransactionEffects)> = vec![];
        // Absolute tx-seq floor (exclusive) after pruning the current
        // batch — the last-pruned checkpoint's `network_total_transactions`.
        // The embedded rpc-store's history-cohort prune consumes this
        // directly instead of summing checkpoint content sizes.
        let mut pruned_tx_seq_exclusive = 0u64;

        loop {
            let next = checkpoint_number + 1;
            let Some(ckpt) = checkpoint_store.tables.certified_checkpoints.get(&next)? else {
                // Every summary from `HighestPruned` up to the highest executed checkpoint is
                // kept, and the highest executed checkpoint bounds `max_eligible_checkpoint`. A
                // summary missing below that bound means this walk started below
                // `HighestPruned`, where summaries are deleted, and it cannot cross the gap.
                if next < max_eligible_checkpoint {
                    return Err(anyhow!(
                        "{mode:?} pruning stopped at checkpoint {checkpoint_number}: the summary \
                         of checkpoint {next} is missing below the max eligible checkpoint \
                         {max_eligible_checkpoint}"
                    ));
                }
                break;
            };
            let checkpoint = ckpt.into_inner();
            // Skipping because  checkpoint's epoch or checkpoint number is too new.
            // We have to respect the highest executed checkpoint watermark (including the watermark itself)
            // because there might be parts of the system that still require access to old object versions
            // (i.e. state accumulator).
            if (current_epoch < checkpoint.epoch() + num_epochs_to_retain)
                || (*checkpoint.sequence_number() >= max_eligible_checkpoint)
            {
                break;
            }
            checkpoint_number = *checkpoint.sequence_number();
            pruned_tx_seq_exclusive = checkpoint.network_total_transactions;

            let content = checkpoint_store
                .get_checkpoint_contents(&checkpoint.content_digest)?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "checkpoint content data is missing: {}",
                        checkpoint.sequence_number
                    )
                })?;
            let effects = perpetual_db
                .effects
                .multi_get(content.iter().map(|tx| tx.effects))?;

            info!("scheduling pruning for checkpoint {:?}", checkpoint_number);
            checkpoints_to_prune.push(*checkpoint.digest());
            checkpoint_content_to_prune.push(content);
            effects_to_prune.extend(
                effects
                    .into_iter()
                    .flatten()
                    .map(|effects| (checkpoint_number, effects)),
            );

            if effects_to_prune.len() >= config.max_transactions_in_batch
                || checkpoints_to_prune.len() >= config.max_checkpoints_in_batch
            {
                match mode {
                    PruningMode::Objects => {
                        Self::prune_objects_and_indexes(
                            effects_to_prune,
                            perpetual_db,
                            checkpoint_number,
                            metrics.clone(),
                            pruned_tx_seq_exclusive,
                            rpc_store,
                            retraction_cursors,
                            !config.killswitch_tombstone_pruning,
                        )
                        .await?
                    }
                    PruningMode::Checkpoints => Self::prune_checkpoints(
                        perpetual_db,
                        checkpoint_store,
                        checkpoint_number,
                        checkpoints_to_prune,
                        checkpoint_content_to_prune,
                        &effects_to_prune,
                        metrics.clone(),
                    )?,
                };
                checkpoints_to_prune = vec![];
                checkpoint_content_to_prune = vec![];
                effects_to_prune = vec![];
                // yield back to the tokio runtime. Prevent potential halt of other tasks
                tokio::task::yield_now().await;
            }
        }

        if !checkpoints_to_prune.is_empty() {
            match mode {
                PruningMode::Objects => {
                    Self::prune_objects_and_indexes(
                        effects_to_prune,
                        perpetual_db,
                        checkpoint_number,
                        metrics.clone(),
                        pruned_tx_seq_exclusive,
                        rpc_store,
                        retraction_cursors,
                        !config.killswitch_tombstone_pruning,
                    )
                    .await?
                }
                PruningMode::Checkpoints => Self::prune_checkpoints(
                    perpetual_db,
                    checkpoint_store,
                    checkpoint_number,
                    checkpoints_to_prune,
                    checkpoint_content_to_prune,
                    &effects_to_prune,
                    metrics.clone(),
                )?,
            };
        }
        Ok(())
    }

    /// Deletes `executed_transaction_digests` entries for every epoch <= current_epoch - 2.
    ///
    /// Only the current and previous epochs are ever read from this table
    /// (`was_transaction_executed_in_last_epoch` and the startup check in
    /// `AuthorityState::new`), so this runs on every node independently of the
    /// history-retention settings (`num_epochs_to_retain*`). Without it the table grows
    /// without bound; on tidehunter each epoch additionally pins ~4096 cells with an
    /// in-memory bloom filter each, which is what exhausts memory on unpruned nodes.
    ///
    /// The cutoff is derived from the highest *executed* checkpoint, whose epoch never
    /// exceeds the epoch store's current epoch (checkpoints of epoch N+1 are only executed
    /// after reconfiguring to N+1), so epoch `epoch_store.epoch() - 1` always survives even
    /// though the first tick fires before the startup check. On tidehunter the relocation
    /// filter on this table (`AuthorityPerpetualTables::open`) independently removes
    /// entries below the checkpoint-retention watermark; that is a subset of what is
    /// dropped here and both keep the current and previous epoch intact.
    ///
    /// `last_pruned_epoch` short-circuits the call when the epoch has not advanced since
    /// the previous invocation, so the delete is issued once per epoch rather than on
    /// every tick, and narrows later deletes to the epochs that became eligible since.
    fn prune_executed_tx_digests(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_store: &Arc<CheckpointStore>,
        metrics: &AuthorityStorePruningMetrics,
        last_pruned_epoch: &mut Option<EpochId>,
    ) -> anyhow::Result<()> {
        let current_epoch = checkpoint_store
            .get_highest_executed_checkpoint()?
            .map(|c| c.epoch)
            .unwrap_or_default();

        if current_epoch < 2 || last_pruned_epoch.is_some_and(|e| e >= current_epoch) {
            return Ok(());
        }

        // Epochs strictly below this one are deleted; this one and later are preserved.
        let retain_from_epoch = current_epoch - 1;
        // Everything below the previous cutoff is already gone, so only cover the epochs
        // that became eligible since then. A fresh process starts from epoch 0.
        let from_epoch = last_pruned_epoch.map_or(0, |e| e - 1);
        info!(
            "Pruning executed_transaction_digests for epochs {}..{} (current epoch: {})",
            from_epoch, retain_from_epoch, current_epoch
        );

        #[cfg(tidehunter)]
        {
            let from_key = (from_epoch, TransactionDigest::ZERO);
            let to_key = (retain_from_epoch - 1, TransactionDigest::new([0xff; 32]));
            perpetual_db
                .executed_transaction_digests
                .drop_cells_in_range(&from_key, &to_key)?;
        }
        #[cfg(not(tidehunter))]
        {
            let start_key = (from_epoch, TransactionDigest::ZERO);
            // `to` is non-inclusive so retain_from_epoch and all later epochs are preserved
            let end_key = (retain_from_epoch, TransactionDigest::ZERO);
            let mut batch = perpetual_db.executed_transaction_digests.batch();
            batch.schedule_delete_range(
                &perpetual_db.executed_transaction_digests,
                &start_key,
                &end_key,
            )?;
            batch.write()?;
        }

        metrics
            .last_pruned_executed_tx_digests_epoch
            .set((retain_from_epoch - 1) as i64);
        *last_pruned_epoch = Some(current_epoch);
        Ok(())
    }

    fn update_pruning_watermarks(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_store: &Arc<CheckpointStore>,
        num_epochs_to_retain: u64,
        pruning_watermark: &Arc<PrunerWatermarks>,
        objects_compactor_active: bool,
    ) -> anyhow::Result<bool> {
        use std::sync::atomic::Ordering;
        let objects_pruning_checkpoint_id = perpetual_db
            .get_highest_pruned_checkpoint()?
            .unwrap_or_default();
        let objects_pruning_epoch_id = checkpoint_store
            .get_checkpoint_by_sequence_number(objects_pruning_checkpoint_id)?
            .map(|chk| chk.epoch)
            .unwrap_or_default();

        let current_watermark = pruning_watermark.epoch_id.load(Ordering::Relaxed);
        let current_epoch_id = checkpoint_store
            .get_highest_executed_checkpoint()?
            .map(|c| c.epoch)
            .unwrap_or_default();
        if current_epoch_id < num_epochs_to_retain {
            return Ok(false);
        }
        let target_epoch_id = current_epoch_id - num_epochs_to_retain;
        let checkpoint_id =
            checkpoint_store.get_epoch_last_checkpoint_seq_number(target_epoch_id)?;

        // The objects compactor handles object retention continuously without advancing
        // `highest_pruned_checkpoint`, so capping on it would freeze the watermark at 0.
        let new_watermark = if objects_compactor_active {
            target_epoch_id + 1
        } else {
            min(target_epoch_id + 1, objects_pruning_epoch_id)
        };
        if current_watermark == new_watermark {
            return Ok(false);
        }
        info!("relocation: setting epoch watermark to {}", new_watermark);
        pruning_watermark
            .epoch_id
            .store(new_watermark, Ordering::Relaxed);
        if let Some(checkpoint_id) = checkpoint_id {
            let watermark = if objects_compactor_active {
                checkpoint_id
            } else {
                min(checkpoint_id, objects_pruning_checkpoint_id)
            };
            info!("relocation: setting checkpoint watermark to {}", watermark);
            pruning_watermark
                .checkpoint_id
                .store(watermark, Ordering::Relaxed);
        }
        Ok(true)
    }

    #[cfg(tidehunter)]
    fn prune_th(
        perpetual_db: &Arc<AuthorityPerpetualTables>,
        checkpoint_store: &Arc<CheckpointStore>,
        num_epochs_to_retain: u64,
        pruning_watermark: Arc<PrunerWatermarks>,
        objects_compactor_active: bool,
        metrics: &AuthorityStorePruningMetrics,
    ) -> anyhow::Result<()> {
        let watermark_updated = Self::update_pruning_watermarks(
            perpetual_db,
            checkpoint_store,
            num_epochs_to_retain,
            &pruning_watermark,
            objects_compactor_active,
        )?;
        if watermark_updated {
            perpetual_db.objects.db.start_relocation()?;
            checkpoint_store.tables.watermarks.db.start_relocation()?;
        } else {
            info!("skip relocation. Watermark hasn't changed");
        }
        Self::raise_highest_pruned_to_relocation_watermark(checkpoint_store, &pruning_watermark)?;
        Self::prune_checkpoint_summaries(checkpoint_store, metrics)
    }

    /// Raises `HighestPruned` to the relocation checkpoint watermark, so that peers and RPC
    /// readers see the floor relocation enforces. Relocation removes the contents of checkpoints
    /// below the watermark, and the transactions and effects of the epochs below the epoch
    /// watermark, which can include the watermark checkpoint itself. `HighestPruned` therefore
    /// takes the watermark checkpoint too. Data stays readable until relocation reaches it, so
    /// the floor may rise before the data is gone, but never after.
    #[cfg(tidehunter)]
    fn raise_highest_pruned_to_relocation_watermark(
        checkpoint_store: &Arc<CheckpointStore>,
        pruning_watermark: &PrunerWatermarks,
    ) -> anyhow::Result<()> {
        use std::sync::atomic::Ordering;
        let relocation_watermark = pruning_watermark.checkpoint_id.load(Ordering::Relaxed);
        if relocation_watermark == 0
            || checkpoint_store
                .get_highest_pruned_checkpoint_seq_number()?
                .is_some_and(|highest_pruned| highest_pruned >= relocation_watermark)
        {
            return Ok(());
        }
        info!("relocation: setting highest pruned checkpoint to {relocation_watermark}");
        checkpoint_store.tables.watermarks.insert(
            &CheckpointWatermark::HighestPruned,
            &(relocation_watermark, CheckpointDigest::random()),
        )?;
        Ok(())
    }

    #[cfg(not(tidehunter))]
    fn compact_next_sst_file(
        perpetual_db: Arc<AuthorityPerpetualTables>,
        delay_days: usize,
        last_processed: Arc<Mutex<HashMap<String, SystemTime>>>,
    ) -> anyhow::Result<Option<LiveFile>> {
        let db_path = perpetual_db.objects.db.path_for_pruning();
        let mut state = last_processed
            .lock()
            .expect("failed to obtain a lock for last processed SST files");
        let mut sst_file_for_compaction: Option<LiveFile> = None;
        let time_threshold =
            SystemTime::now() - Duration::from_secs(delay_days as u64 * 24 * 60 * 60);
        for sst_file in perpetual_db.objects.db.live_files()? {
            let file_path = db_path.join(sst_file.name.clone().trim_matches('/'));
            let last_modified = std::fs::metadata(file_path)?.modified()?;
            if !PERIODIC_PRUNING_TABLES.contains(&sst_file.column_family_name)
                || sst_file.level < 1
                || sst_file.start_key.is_none()
                || sst_file.end_key.is_none()
                || last_modified > time_threshold
                || state.get(&sst_file.name).unwrap_or(&UNIX_EPOCH) > &time_threshold
            {
                continue;
            }
            if let Some(candidate) = &sst_file_for_compaction
                && candidate.size > sst_file.size
            {
                continue;
            }
            sst_file_for_compaction = Some(sst_file);
        }
        let Some(sst_file) = sst_file_for_compaction else {
            return Ok(None);
        };
        info!(
            "Manual compaction of sst file {:?}. Size: {:?}, level: {:?}",
            sst_file.name, sst_file.size, sst_file.level
        );
        perpetual_db.objects.compact_range_raw(
            &sst_file.column_family_name,
            sst_file.start_key.clone().unwrap(),
            sst_file.end_key.clone().unwrap(),
        )?;
        state.insert(sst_file.name.clone(), SystemTime::now());
        Ok(Some(sst_file))
    }

    fn pruning_tick_duration_ms(epoch_duration_ms: u64) -> u64 {
        min(epoch_duration_ms / 2, MIN_PRUNING_TICK_DURATION_MS)
    }

    fn smoothed_max_eligible_checkpoint_number(
        checkpoint_store: &Arc<CheckpointStore>,
        mut max_eligible_checkpoint: CheckpointSequenceNumber,
        pruned_checkpoint: CheckpointSequenceNumber,
        epoch_id: EpochId,
        epoch_duration_ms: u64,
        num_epochs_to_retain: u64,
    ) -> anyhow::Result<CheckpointSequenceNumber> {
        if epoch_id < num_epochs_to_retain {
            return Ok(0);
        }
        let last_checkpoint_in_epoch = checkpoint_store
            .get_epoch_last_checkpoint(epoch_id - num_epochs_to_retain)?
            .map(|checkpoint| checkpoint.sequence_number)
            .unwrap_or_default();
        max_eligible_checkpoint = max_eligible_checkpoint.min(last_checkpoint_in_epoch);
        if max_eligible_checkpoint == 0 {
            return Ok(max_eligible_checkpoint);
        }
        let num_intervals = epoch_duration_ms
            .checked_div(Self::pruning_tick_duration_ms(epoch_duration_ms))
            .unwrap_or(1);
        let delta = max_eligible_checkpoint
            .saturating_sub(pruned_checkpoint)
            .checked_div(num_intervals)
            .unwrap_or(1);
        Ok(pruned_checkpoint + delta)
    }

    fn setup_pruning(
        config: AuthorityStorePruningConfig,
        epoch_duration_ms: u64,
        perpetual_db: Arc<AuthorityPerpetualTables>,
        checkpoint_store: Arc<CheckpointStore>,
        rpc_store: Option<RpcStore>,
        metrics: Arc<AuthorityStorePruningMetrics>,
        pruner_watermarks: Arc<PrunerWatermarks>,
    ) -> Sender<()> {
        let (sender, mut recv) = tokio::sync::oneshot::channel();
        debug!(
            "Starting object pruning service with num_epochs_to_retain={}",
            config.num_epochs_to_retain
        );

        let tick_duration =
            Duration::from_millis(Self::pruning_tick_duration_ms(epoch_duration_ms));
        let pruning_initial_delay = if cfg!(msim) {
            Duration::from_millis(1)
        } else {
            Duration::from_secs(config.pruning_run_delay_seconds.unwrap_or(60 * 60))
        };

        metrics
            .num_epochs_to_retain_for_objects
            .set(config.num_epochs_to_retain as i64);
        metrics.num_epochs_to_retain_for_checkpoints.set(
            config
                .num_epochs_to_retain_for_checkpoints
                .unwrap_or_default() as i64,
        );

        #[cfg(tidehunter)]
        {
            // Object and checkpoint pruning (relocation) are only active when checkpoint
            // retention is configured. The executed-transaction-digest cleanup below runs
            // regardless, so the loop is always spawned.
            let checkpoint_retention = config.num_epochs_to_retain_for_checkpoints();
            let prune_objects =
                checkpoint_retention.is_some() && config.num_epochs_to_retain != u64::MAX;
            let prune_loop = async move {
                let mut retraction_cursors = RetractionCursors::default();
                let mut last_pruned_tx_digests_epoch = None;
                let mut objects_prune_interval =
                    tokio::time::interval_at(Instant::now() + pruning_initial_delay, tick_duration);
                let mut checkpoints_prune_interval =
                    tokio::time::interval_at(Instant::now() + pruning_initial_delay, tick_duration);
                // No initial delay: a node that accumulated many epochs of digests while
                // this cleanup was disabled must reclaim them right after startup.
                let mut tx_digests_prune_interval =
                    tokio::time::interval_at(Instant::now(), tick_duration);
                loop {
                    tokio::select! {
                        _ = objects_prune_interval.tick(), if prune_objects => {
                            if let Err(err) = Self::prune_objects_for_eligible_epochs(&perpetual_db, &checkpoint_store, rpc_store.as_ref(), &mut retraction_cursors, config.clone(), metrics.clone(), epoch_duration_ms).await {
                                error!("Failed to prune objects: {:?}", err);
                            }
                        },
                        _ = checkpoints_prune_interval.tick(), if checkpoint_retention.is_some() => {
                            let Some(num_epochs_to_retain) = checkpoint_retention else { continue };
                            if let Err(err) = Self::prune_th(&perpetual_db, &checkpoint_store, num_epochs_to_retain, pruner_watermarks.clone(), !prune_objects, &metrics) {
                                error!("Failed to prune checkpoints: {:?}", err);
                            }
                        },
                        _ = tx_digests_prune_interval.tick() => {
                            if let Err(err) = Self::prune_executed_tx_digests(&perpetual_db, &checkpoint_store, &metrics, &mut last_pruned_tx_digests_epoch) {
                                error!("Failed to prune executed_transaction_digests: {:?}", err);
                            }
                        },
                        _ = &mut recv => break,
                    }
                }
            };

            #[cfg(not(msim))]
            std::thread::Builder::new()
                .name("authority-store-pruner".to_string())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to build pruner tokio runtime");
                    runtime.block_on(prune_loop);
                })
                .expect("Failed to spawn authority store pruner thread");

            #[cfg(msim)]
            tokio::task::spawn(prune_loop);
        }
        #[cfg(not(tidehunter))]
        {
            let perpetual_db_for_compaction = perpetual_db.clone();
            if let Some(delay_days) = config.periodic_compaction_threshold_days {
                spawn_monitored_task!(async move {
                    let last_processed = Arc::new(Mutex::new(HashMap::new()));
                    loop {
                        let db = perpetual_db_for_compaction.clone();
                        let state = Arc::clone(&last_processed);
                        let result = tokio::task::spawn_blocking(move || {
                            Self::compact_next_sst_file(db, delay_days, state)
                        })
                        .await;
                        let mut sleep_interval_secs = 1;
                        match result {
                            Err(err) => error!("Failed to compact sst file: {:?}", err),
                            Ok(Err(err)) => error!("Failed to compact sst file: {:?}", err),
                            Ok(Ok(None)) => {
                                sleep_interval_secs = 3600;
                            }
                            _ => {}
                        }
                        tokio::time::sleep(Duration::from_secs(sleep_interval_secs)).await;
                    }
                });
            }

            let prune_loop = async move {
                let mut retraction_cursors = RetractionCursors::default();
                let mut last_pruned_tx_digests_epoch = None;
                let mut objects_prune_interval =
                    tokio::time::interval_at(Instant::now() + pruning_initial_delay, tick_duration);
                let mut checkpoints_prune_interval =
                    tokio::time::interval_at(Instant::now() + pruning_initial_delay, tick_duration);
                // Not gated on any retention setting and without initial delay; see
                // `prune_executed_tx_digests`.
                let mut tx_digests_prune_interval =
                    tokio::time::interval_at(Instant::now(), tick_duration);
                loop {
                    tokio::select! {
                        _ = objects_prune_interval.tick(), if config.num_epochs_to_retain != u64::MAX => {
                            if let Err(err) = Self::prune_objects_for_eligible_epochs(&perpetual_db, &checkpoint_store, rpc_store.as_ref(), &mut retraction_cursors, config.clone(), metrics.clone(), epoch_duration_ms).await {
                                error!("Failed to prune objects: {:?}", err);
                            }
                        },
                        _ = tx_digests_prune_interval.tick() => {
                            if let Err(err) = Self::prune_executed_tx_digests(&perpetual_db, &checkpoint_store, &metrics, &mut last_pruned_tx_digests_epoch) {
                                error!("Failed to prune executed_transaction_digests: {:?}", err);
                            }
                        },
                        _ = checkpoints_prune_interval.tick(), if !matches!(config.num_epochs_to_retain_for_checkpoints(), None | Some(u64::MAX) | Some(0)) => {
                            if let Err(err) = Self::prune_checkpoints_for_eligible_epochs(&perpetual_db, &checkpoint_store, rpc_store.as_ref(), config.clone(), metrics.clone(), epoch_duration_ms, &pruner_watermarks).await {
                                error!("Failed to prune checkpoints: {:?}", err);
                            }
                        },
                        _ = &mut recv => break,
                    }
                }
            };

            #[cfg(not(msim))]
            std::thread::Builder::new()
                .name("authority-store-pruner".to_string())
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to build pruner tokio runtime");
                    runtime.block_on(prune_loop);
                })
                .expect("Failed to spawn authority store pruner thread");

            #[cfg(msim)]
            tokio::task::spawn(prune_loop);
        }
        sender
    }

    pub fn new(
        perpetual_db: Arc<AuthorityPerpetualTables>,
        checkpoint_store: Arc<CheckpointStore>,
        rpc_store: Option<RpcStore>,
        mut pruning_config: AuthorityStorePruningConfig,
        is_validator: bool,
        epoch_duration_ms: u64,
        registry: &Registry,
        pruner_watermarks: Arc<PrunerWatermarks>, // used by tidehunter relocation filters
    ) -> Self {
        // On tidehunter, the per-keyspace `objects_compactor`
        // (see `AuthorityPerpetualTables::open`) already retains only the latest
        // version per ObjectID during compaction, so running the object pruner
        // would duplicate that work. Force-disable the pruner whenever the
        // compactor is active.
        #[cfg(tidehunter)]
        {
            let objects_compactor_enabled = super::authority_store_tables::AuthorityPerpetualTablesOptions::objects_compactor_enabled(
                is_validator,
                pruning_config.num_epochs_to_retain,
            );
            if objects_compactor_enabled && pruning_config.num_epochs_to_retain != u64::MAX {
                info!(
                    "Tidehunter: disabling object pruner (was num_epochs_to_retain={}). The objects compactor performs equivalent compaction.",
                    pruning_config.num_epochs_to_retain
                );
                pruning_config.num_epochs_to_retain = u64::MAX;
            }
        }

        if pruning_config.num_epochs_to_retain > 0 && pruning_config.num_epochs_to_retain < u64::MAX
        {
            warn!(
                "Using objects pruner with num_epochs_to_retain = {} can lead to performance issues",
                pruning_config.num_epochs_to_retain
            );
            if is_validator {
                warn!("Resetting to aggressive pruner.");
                pruning_config.num_epochs_to_retain = 0;
            } else {
                warn!("Consider using an aggressive pruner (num_epochs_to_retain = 0)");
            }
        }
        AuthorityStorePruner {
            _objects_pruner_cancel_handle: Self::setup_pruning(
                pruning_config,
                epoch_duration_ms,
                perpetual_db,
                checkpoint_store,
                rpc_store,
                AuthorityStorePruningMetrics::new(registry),
                pruner_watermarks,
            ),
        }
    }

    pub fn compact(perpetual_db: &Arc<AuthorityPerpetualTables>) -> Result<(), TypedStoreError> {
        perpetual_db.objects.compact_range(
            &ObjectKey(ObjectID::ZERO, SequenceNumber::MIN),
            &ObjectKey(ObjectID::MAX, SequenceNumber::MAX),
        )
    }
}

#[cfg(tidehunter)]
pub(crate) fn apply_relocation_filter<T: DeserializeOwned>(
    config: typed_store::tidehunter_util::KeySpaceConfig,
    pruner_watermark: Arc<AtomicU64>,
    extractor: impl Fn(T) -> u64 + Send + Sync + 'static,
    by_key: bool,
) -> typed_store::tidehunter_util::KeySpaceConfig {
    use bincode::Options;
    use std::sync::atomic::Ordering;
    use typed_store::tidehunter_util::Decision;
    config.with_relocation_filter(move |key, value| {
        let data = if by_key {
            bincode::DefaultOptions::new()
                .with_big_endian()
                .with_fixint_encoding()
                .deserialize(key)
                .expect("relocation filter deserialization error")
        } else {
            bcs::from_bytes(value).expect("relocation filter deserialization error")
        };
        if extractor(data) < pruner_watermark.load(Ordering::Relaxed) {
            Decision::Remove
        } else {
            Decision::StopRelocation
        }
    })
}

#[cfg(test)]
mod tests {
    use more_asserts as ma;
    #[cfg(not(tidehunter))]
    use std::collections::HashSet;
    use std::path::Path;
    use std::sync::Arc;
    #[cfg(not(tidehunter))]
    use std::time::Duration;
    use tracing::log::info;

    use crate::authority::authority_store_pruner::AuthorityStorePruningMetrics;
    use crate::authority::authority_store_tables::AuthorityPerpetualTables;
    use crate::authority::authority_store_types::get_store_object;
    #[cfg(not(tidehunter))]
    use crate::authority::authority_store_types::{StoreObject, StoreObjectWrapper};
    use prometheus::Registry;
    use sui_types::base_types::ObjectDigest;
    use sui_types::effects::TransactionEffects;
    use sui_types::effects::TransactionEffectsAPI;
    use sui_types::{
        base_types::{ObjectID, SequenceNumber},
        object::Object,
        storage::ObjectKey,
    };
    use typed_store::Map;
    #[cfg(not(tidehunter))]
    use typed_store::rocks::{DBMap, MetricConf, ReadWriteOptions, default_db_options};

    use super::AuthorityStorePruner;
    use sui_rpc_store::RetractionCursors;
    /// The embedded rpc-store gate: no bound without a store, nothing
    /// eligible while any cohort pipeline is unwatermarked, and one
    /// past the slowest pipeline's watermark otherwise.
    #[test]
    fn rpc_store_gate_bounds_eligible_checkpoints() {
        use sui_consistent_store::Db;
        use sui_consistent_store::DbOptions;
        use sui_consistent_store::FrameworkSchema;
        use sui_consistent_store::PipelineTaskKey;
        use sui_consistent_store::Watermark;
        use sui_rpc_store::HISTORY_COHORT;
        use sui_rpc_store::LIVE_COHORT;
        use sui_rpc_store::RpcStoreSchema;

        // No embedded store configured: pruning is unbounded.
        assert_eq!(
            AuthorityStorePruner::rpc_store_max_eligible_checkpoint(None).unwrap(),
            u64::MAX,
        );

        let dir = tempfile::tempdir().unwrap();
        let (db, schema) = Db::open::<RpcStoreSchema>(dir.path(), DbOptions::default()).unwrap();
        let store = sui_rpc_store::Store::new(db.clone(), Arc::new(schema));

        // Cohort pipelines with no watermarks yet (a from-genesis
        // build before its first commit): nothing is eligible.
        assert_eq!(
            AuthorityStorePruner::rpc_store_max_eligible_checkpoint(Some(&store)).unwrap(),
            0,
        );

        // Every cohort pipeline committed through 41 except one
        // history pipeline lagging at 7: pruning may cover the
        // straggler's committed range [0, 7] and no further.
        let framework = FrameworkSchema::new(db.clone());
        let mut batch = db.batch();
        for name in LIVE_COHORT.iter().chain(HISTORY_COHORT) {
            batch
                .put(
                    &framework.watermarks,
                    &PipelineTaskKey::new(*name),
                    &Watermark::for_checkpoint(41),
                )
                .unwrap();
        }
        batch
            .put(
                &framework.watermarks,
                &PipelineTaskKey::new(HISTORY_COHORT[0]),
                &Watermark::for_checkpoint(7),
            )
            .unwrap();
        batch.commit().unwrap();
        assert_eq!(
            AuthorityStorePruner::rpc_store_max_eligible_checkpoint(Some(&store)).unwrap(),
            8,
        );
    }

    #[cfg(not(tidehunter))]
    fn get_keys_after_pruning(path: &Path) -> anyhow::Result<HashSet<ObjectKey>> {
        let perpetual_db_path = path.join(Path::new("perpetual"));
        let cf_names = AuthorityPerpetualTables::describe_tables();
        let cfs: Vec<_> = cf_names
            .keys()
            .map(|x| (x.as_str(), default_db_options().options))
            .collect();
        let perpetual_db = typed_store::rocks::open_cf_opts(
            perpetual_db_path,
            None,
            MetricConf::new("perpetual_pruning"),
            &cfs,
        );

        let mut after_pruning = HashSet::new();
        let objects = DBMap::<ObjectKey, StoreObjectWrapper>::reopen(
            &perpetual_db?,
            Some("objects"),
            // open the db to bypass default db options which ignores range tombstones
            // so we can read the accurate number of retained versions
            &ReadWriteOptions::default(),
            false,
        )?;
        let iter = objects.safe_iter();
        for item in iter {
            after_pruning.insert(item?.0);
        }
        Ok(after_pruning)
    }

    #[cfg(not(tidehunter))]
    type GenerateTestDataResult = (Vec<ObjectKey>, Vec<ObjectKey>, Vec<ObjectKey>);

    #[cfg(not(tidehunter))]
    fn generate_test_data(
        db: Arc<AuthorityPerpetualTables>,
        num_versions_per_object: u64,
        num_object_versions_to_retain: u64,
        total_unique_object_ids: u32,
    ) -> Result<GenerateTestDataResult, anyhow::Error> {
        assert!(num_versions_per_object >= num_object_versions_to_retain);

        let (mut to_keep, mut to_delete, mut tombstones) = (vec![], vec![], vec![]);
        let mut batch = db.objects.batch();

        let ids = ObjectID::in_range(ObjectID::ZERO, total_unique_object_ids.into())?;
        for id in ids {
            for (counter, seq) in (0..num_versions_per_object).rev().enumerate() {
                let object_key = ObjectKey(id, SequenceNumber::from_u64(seq));
                if counter < num_object_versions_to_retain.try_into().unwrap() {
                    // latest `num_object_versions_to_retain` should not have been pruned
                    to_keep.push(object_key);
                } else {
                    to_delete.push(object_key);
                }
                let obj = get_store_object(Object::immutable_with_id_for_testing(id));
                batch.insert_batch(
                    &db.objects,
                    [(ObjectKey(id, SequenceNumber::from(seq)), obj.clone())],
                )?;
            }

            // Adding a tombstone for deleted object.
            if num_object_versions_to_retain == 0 {
                let tombstone_key = ObjectKey(id, SequenceNumber::from(num_versions_per_object));
                println!("Adding tombstone object {:?}", tombstone_key);
                batch.insert_batch(
                    &db.objects,
                    [(tombstone_key, StoreObjectWrapper::V1(StoreObject::Deleted))],
                )?;
                tombstones.push(tombstone_key);
            }
        }
        batch.write().unwrap();
        assert_eq!(
            to_keep.len() as u64,
            std::cmp::min(num_object_versions_to_retain, num_versions_per_object)
                * total_unique_object_ids as u64
        );
        assert_eq!(
            tombstones.len() as u64,
            if num_object_versions_to_retain == 0 {
                total_unique_object_ids as u64
            } else {
                0
            }
        );
        Ok((to_keep, to_delete, tombstones))
    }

    #[cfg(not(tidehunter))]
    async fn run_pruner(
        path: &Path,
        num_versions_per_object: u64,
        num_object_versions_to_retain: u64,
        total_unique_object_ids: u32,
    ) -> Vec<ObjectKey> {
        let registry = Registry::default();
        let metrics = AuthorityStorePruningMetrics::new(&registry);
        let to_keep = {
            let db = Arc::new(AuthorityPerpetualTables::open(path, None, None));
            let (to_keep, to_delete, tombstones) = generate_test_data(
                db.clone(),
                num_versions_per_object,
                num_object_versions_to_retain,
                total_unique_object_ids,
            )
            .unwrap();
            let mut effects = TransactionEffects::default();
            for object in to_delete {
                effects.unsafe_add_deleted_live_object_for_testing((
                    object.0,
                    object.1,
                    ObjectDigest::MIN,
                ));
            }
            for object in tombstones {
                effects.unsafe_add_object_tombstone_for_testing((
                    object.0,
                    object.1,
                    ObjectDigest::MIN,
                ));
            }
            AuthorityStorePruner::prune_objects_and_indexes(
                vec![(0, effects)],
                &db,
                0,
                metrics,
                0,
                None,
                &mut RetractionCursors::default(),
                true,
            )
            .await
            .unwrap();
            to_keep
        };
        tokio::time::sleep(Duration::from_secs(3)).await;
        to_keep
    }

    // Tests pruning old version of live objects.
    #[cfg(not(tidehunter))]
    #[tokio::test]
    async fn test_pruning_objects() {
        let path = tempfile::tempdir().unwrap().keep();
        let to_keep = run_pruner(&path, 3, 2, 1000).await;
        assert_eq!(
            HashSet::from_iter(to_keep),
            get_keys_after_pruning(&path).unwrap()
        );
        run_pruner(&tempfile::tempdir().unwrap().keep(), 3, 2, 1000).await;
    }

    // Tests pruning deleted objects (object tombstones).
    #[cfg(not(tidehunter))]
    #[tokio::test]
    async fn test_pruning_tombstones() {
        let path = tempfile::tempdir().unwrap().keep();
        let to_keep = run_pruner(&path, 0, 0, 1000).await;
        assert_eq!(to_keep.len(), 0);
        assert_eq!(get_keys_after_pruning(&path).unwrap().len(), 0);

        let path = tempfile::tempdir().unwrap().keep();
        let to_keep = run_pruner(&path, 3, 0, 1000).await;
        assert_eq!(to_keep.len(), 0);
        assert_eq!(get_keys_after_pruning(&path).unwrap().len(), 0);
    }

    #[cfg(not(target_env = "msvc"))]
    #[tokio::test]
    async fn test_db_size_after_compaction() -> Result<(), anyhow::Error> {
        let primary_path = tempfile::tempdir()?.keep();
        let perpetual_db = Arc::new(AuthorityPerpetualTables::open(&primary_path, None, None));
        let total_unique_object_ids = 10_000;
        let num_versions_per_object = 10;
        let ids = ObjectID::in_range(ObjectID::ZERO, total_unique_object_ids)?;
        let mut to_delete = vec![];
        for id in ids {
            for i in (0..num_versions_per_object).rev() {
                if i < num_versions_per_object - 2 {
                    to_delete.push((id, SequenceNumber::from(i)));
                }
                let obj = get_store_object(Object::immutable_with_id_for_testing(id));
                perpetual_db
                    .objects
                    .insert(&ObjectKey(id, SequenceNumber::from(i)), &obj)?;
            }
        }

        fn get_sst_size(path: &Path) -> u64 {
            let mut size = 0;
            for entry in std::fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if let Some(ext) = path.extension() {
                    if ext != "sst" {
                        continue;
                    }
                    size += std::fs::metadata(path).unwrap().len();
                }
            }
            size
        }

        let db_path = primary_path.clone().join("perpetual");
        let start = ObjectKey(ObjectID::ZERO, SequenceNumber::MIN);
        let end = ObjectKey(ObjectID::MAX, SequenceNumber::MAX);

        perpetual_db.objects.compact_range(&start, &end)?;
        let before_compaction_size = get_sst_size(&db_path);

        let mut effects = TransactionEffects::default();
        for object in to_delete {
            effects.unsafe_add_deleted_live_object_for_testing((
                object.0,
                object.1,
                ObjectDigest::MIN,
            ));
        }
        let registry = Registry::default();
        let metrics = AuthorityStorePruningMetrics::new(&registry);
        AuthorityStorePruner::prune_objects_and_indexes(
            vec![(0, effects)],
            &perpetual_db,
            0,
            metrics,
            0,
            None,
            &mut RetractionCursors::default(),
            true,
        )
        .await
        .unwrap();
        perpetual_db.objects.compact_range(&start, &end)?;
        let after_compaction_size = get_sst_size(&db_path);

        info!(
            "Before compaction disk size = {:?}, after compaction disk size = {:?}",
            before_compaction_size, after_compaction_size
        );
        ma::assert_le!(after_compaction_size, before_compaction_size);
        Ok(())
    }

    /// `prune_checkpoints` commits the perpetual-store batch, which deletes
    /// transaction data, before the checkpoint-store batch, which advances
    /// `HighestPruned`. Between the two writes the lowest available checkpoint
    /// must already exclude the pruned checkpoints; otherwise a reader admitted
    /// by it finds their effects missing.
    #[tokio::test]
    async fn lowest_available_checkpoint_excludes_effects_pruned_before_highest_pruned() {
        use crate::authority::test_authority_builder::TestAuthorityBuilder;
        use crate::execution_cache::build_execution_cache_from_env;
        use crate::storage::RocksDbStore;
        use sui_types::base_types::ExecutionDigests;
        use sui_types::message_envelope::Message;
        use sui_types::messages_checkpoint::{CheckpointContents, CheckpointDigest};
        use sui_types::storage::ReadStore;

        let state = TestAuthorityBuilder::new().build().await;
        let store = state.database_for_testing();
        let perpetual_db = store.perpetual_tables.clone();
        let checkpoint_store = state.get_checkpoint_store().clone();
        let reader = RocksDbStore::new(
            build_execution_cache_from_env(&Registry::new(), &store),
            state.committee_store().clone(),
            checkpoint_store.clone(),
        );
        assert_eq!(reader.get_lowest_available_checkpoint().unwrap(), 0);

        // Checkpoint 5 holds one transaction whose effects are in the perpetual store.
        let pruned_checkpoint = 5;
        let effects = TransactionEffects::default();
        let tx_digest = *effects.transaction_digest();
        perpetual_db
            .effects
            .insert(&effects.digest(), &effects)
            .unwrap();
        perpetual_db
            .executed_effects
            .insert(&tx_digest, &effects.digest())
            .unwrap();
        let contents =
            CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::new(
                tx_digest,
                effects.digest(),
            )]);

        let (perpetual_batch, checkpoints_batch) = AuthorityStorePruner::checkpoint_prune_batches(
            &perpetual_db,
            &checkpoint_store,
            pruned_checkpoint,
            vec![CheckpointDigest::random()],
            vec![contents],
            &vec![(pruned_checkpoint, effects.clone())],
        )
        .unwrap();

        perpetual_batch.write().unwrap();
        assert!(
            perpetual_db
                .effects
                .get(&effects.digest())
                .unwrap()
                .is_none()
        );
        assert!(
            perpetual_db
                .executed_effects
                .get(&tx_digest)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            checkpoint_store
                .get_highest_pruned_checkpoint_seq_number()
                .unwrap(),
            None,
        );
        assert_eq!(
            reader.get_lowest_available_checkpoint().unwrap(),
            pruned_checkpoint + 1,
        );

        // A crash here restarts the pruner from `HighestPruned`. A re-run that
        // stops below the checkpoint the lost run reached must not lower the
        // watermark, because that run's deletes are durable.
        let (rerun_perpetual_batch, _) = AuthorityStorePruner::checkpoint_prune_batches(
            &perpetual_db,
            &checkpoint_store,
            pruned_checkpoint - 2,
            vec![],
            vec![],
            &vec![],
        )
        .unwrap();
        rerun_perpetual_batch.write().unwrap();
        assert_eq!(
            reader.get_lowest_available_checkpoint().unwrap(),
            pruned_checkpoint + 1,
        );

        checkpoints_batch.write().unwrap();
        assert_eq!(
            checkpoint_store
                .get_highest_pruned_checkpoint_seq_number()
                .unwrap(),
            Some(pruned_checkpoint),
        );
        assert_eq!(
            reader.get_lowest_available_checkpoint().unwrap(),
            pruned_checkpoint + 1,
        );
    }

    /// Checkpoint `s` is in epoch `s / CHECKPOINTS_PER_EPOCH`, and the last one of each epoch
    /// ends it.
    #[cfg(not(tidehunter))]
    const CHECKPOINTS_PER_EPOCH: u64 = 5;

    /// Inserts the summaries and contents of `sequence_numbers` and marks the last one executed.
    #[cfg(not(tidehunter))]
    fn insert_executed_checkpoints(
        checkpoint_store: &crate::checkpoints::CheckpointStore,
        sequence_numbers: std::ops::RangeInclusive<u64>,
    ) {
        use crate::checkpoints::certified_checkpoint_for_testing;
        use sui_protocol_config::{ProtocolConfig, ProtocolVersion};
        use sui_types::base_types::ExecutionDigests;
        use sui_types::digests::{TransactionDigest, TransactionEffectsDigest};
        use sui_types::gas::GasCostSummary;
        use sui_types::messages_checkpoint::{
            CheckpointContents, CheckpointSummary, EndOfEpochData,
        };

        let protocol_config = ProtocolConfig::get_for_max_version_UNSAFE();
        let mut last = None;
        for sequence_number in sequence_numbers {
            let contents =
                CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::new(
                    TransactionDigest::random(),
                    TransactionEffectsDigest::ZERO,
                )]);
            let end_of_epoch_data = (sequence_number % CHECKPOINTS_PER_EPOCH
                == CHECKPOINTS_PER_EPOCH - 1)
                .then(|| EndOfEpochData {
                    next_epoch_committee: Vec::new(),
                    next_epoch_protocol_version: ProtocolVersion::MIN,
                    epoch_commitments: Vec::new(),
                });
            let checkpoint = certified_checkpoint_for_testing(CheckpointSummary::new(
                &protocol_config,
                sequence_number / CHECKPOINTS_PER_EPOCH,
                sequence_number,
                sequence_number,
                &contents,
                None,
                GasCostSummary::default(),
                end_of_epoch_data,
                0,
                Vec::new(),
                Vec::new(),
            ));
            checkpoint_store
                .insert_checkpoint_contents(contents)
                .unwrap();
            checkpoint_store
                .insert_verified_checkpoint(&checkpoint)
                .unwrap();
            last = Some(checkpoint);
        }
        checkpoint_store
            .set_highest_executed_checkpoint_subtle(&last.unwrap())
            .unwrap();
    }

    #[cfg(not(tidehunter))]
    fn stored_summaries(checkpoint_store: &crate::checkpoints::CheckpointStore) -> Vec<u64> {
        checkpoint_store
            .tables
            .certified_checkpoints
            .safe_iter()
            .map(|entry| entry.unwrap().0)
            .collect()
    }

    /// The checkpoint pruner deletes the summaries below `HighestPruned` other than genesis and
    /// the end-of-epoch ones. It keeps the summary just below the lowest available checkpoint,
    /// and both pruners keep advancing over the summaries that remain. A pruner whose watermark
    /// is below the deleted summaries reports the gap instead of stopping silently.
    #[cfg(not(tidehunter))]
    #[tokio::test]
    async fn pruners_advance_after_pruning_checkpoint_summaries() {
        use crate::authority::test_authority_builder::TestAuthorityBuilder;
        use crate::checkpoints::CheckpointStore;
        use crate::execution_cache::build_execution_cache_from_env;
        use crate::storage::RocksDbStore;
        use sui_config::node::AuthorityStorePruningConfig;
        use sui_types::storage::ReadStore;

        use super::{EPOCH_DURATION_MS_FOR_TESTING, PrunerWatermarks};

        async fn prune_objects(
            perpetual_db: &Arc<AuthorityPerpetualTables>,
            checkpoint_store: &Arc<CheckpointStore>,
            config: &AuthorityStorePruningConfig,
        ) -> anyhow::Result<()> {
            AuthorityStorePruner::prune_objects_for_eligible_epochs(
                perpetual_db,
                checkpoint_store,
                None,
                &mut RetractionCursors::default(),
                config.clone(),
                AuthorityStorePruningMetrics::new_for_test(),
                EPOCH_DURATION_MS_FOR_TESTING,
            )
            .await
        }

        async fn prune_checkpoints(
            perpetual_db: &Arc<AuthorityPerpetualTables>,
            checkpoint_store: &Arc<CheckpointStore>,
            config: &AuthorityStorePruningConfig,
        ) {
            AuthorityStorePruner::prune_checkpoints_for_eligible_epochs(
                perpetual_db,
                checkpoint_store,
                None,
                config.clone(),
                AuthorityStorePruningMetrics::new_for_test(),
                EPOCH_DURATION_MS_FOR_TESTING,
                &Arc::new(PrunerWatermarks::default()),
            )
            .await
            .unwrap();
        }

        let state = TestAuthorityBuilder::new().build().await;
        let store = state.database_for_testing();
        let perpetual_db = store.perpetual_tables.clone();
        let checkpoint_store = state.get_checkpoint_store().clone();
        let reader = RocksDbStore::new(
            build_execution_cache_from_env(&Registry::new(), &store),
            state.committee_store().clone(),
            checkpoint_store.clone(),
        );
        let config = AuthorityStorePruningConfig {
            num_epochs_to_retain: 0,
            num_epochs_to_retain_for_checkpoints: Some(2),
            smooth: false,
            ..Default::default()
        };

        // Epochs 0 to 5 end at checkpoints 4, 9, ..., 29, and epoch 6 is under way, so
        // checkpoints of epochs 0 to 4 are eligible for pruning.
        insert_executed_checkpoints(&checkpoint_store, 0..=32);
        prune_objects(&perpetual_db, &checkpoint_store, &config)
            .await
            .unwrap();
        prune_checkpoints(&perpetual_db, &checkpoint_store, &config).await;
        assert_eq!(
            perpetual_db.get_highest_pruned_checkpoint().unwrap(),
            Some(31)
        );
        assert_eq!(
            checkpoint_store
                .get_highest_pruned_checkpoint_seq_number()
                .unwrap(),
            Some(24)
        );
        let expected: Vec<_> = [0, 4, 9, 14, 19].into_iter().chain(24..=32).collect();
        assert_eq!(stored_summaries(&checkpoint_store), expected);

        // The summary at `HighestPruned`, kept above, resolves the first transaction of the
        // lowest available checkpoint.
        assert_eq!(reader.get_lowest_available_checkpoint().unwrap(), 25);
        assert!(reader.get_committee(0).is_some());

        // Epoch 6 ends at 34 and epoch 7 is under way: both pruners advance, and the summaries
        // of epoch 5 below the new floor go.
        insert_executed_checkpoints(&checkpoint_store, 33..=37);
        prune_objects(&perpetual_db, &checkpoint_store, &config)
            .await
            .unwrap();
        prune_checkpoints(&perpetual_db, &checkpoint_store, &config).await;
        assert_eq!(
            perpetual_db.get_highest_pruned_checkpoint().unwrap(),
            Some(36)
        );
        assert_eq!(
            checkpoint_store
                .get_highest_pruned_checkpoint_seq_number()
                .unwrap(),
            Some(29)
        );
        let expected: Vec<_> = [0, 4, 9, 14, 19, 24].into_iter().chain(29..=37).collect();
        assert_eq!(stored_summaries(&checkpoint_store), expected);

        perpetual_db
            .set_highest_pruned_checkpoint_without_wb(2)
            .unwrap();
        let error = prune_objects(&perpetual_db, &checkpoint_store, &config)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the summary of checkpoint 3 is missing"),
            "{error}"
        );
    }
}
