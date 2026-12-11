// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
#[cfg(tidehunter)]
use crate::authority::epoch_marker_key::EPOCH_MARKER_KEY_SIZE;
use crate::authority::epoch_marker_key::EpochMarkerKey;
use serde::{Deserialize, Serialize};
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use sui_types::base_types::SequenceNumber;
use sui_types::effects::{TransactionEffects, TransactionEvents};
use sui_types::global_state_hash::GlobalStateHash;
use sui_types::messages_consensus::SharedTransactionDenyConfig;
use sui_types::storage::{MarkerValue, ObjectOrTombstone};
use typed_store::metrics::SamplingInterval;
use typed_store::rocks::{DBBatch, DBMap, MetricConf};
#[cfg(not(tidehunter))]
use typed_store::rocks::{DBMapTableConfigMap, DBOptions, default_db_options, read_size_from_env};
use typed_store::traits::Map;

use crate::authority::authority_store_types::{
    StoreObject, StoreObjectValue, StoreObjectWrapper, get_store_object, try_construct_object,
};
use crate::authority::epoch_start_configuration::EpochStartConfiguration;
use typed_store::{DBMapUtils, DbIterator};

#[cfg(not(tidehunter))]
const ENV_VAR_OBJECTS_BLOCK_CACHE_SIZE: &str = "OBJECTS_BLOCK_CACHE_MB";
#[cfg(not(tidehunter))]
pub(crate) const ENV_VAR_LOCKS_BLOCK_CACHE_SIZE: &str = "LOCKS_BLOCK_CACHE_MB";
#[cfg(not(tidehunter))]
const ENV_VAR_TRANSACTIONS_BLOCK_CACHE_SIZE: &str = "TRANSACTIONS_BLOCK_CACHE_MB";
#[cfg(not(tidehunter))]
const ENV_VAR_EFFECTS_BLOCK_CACHE_SIZE: &str = "EFFECTS_BLOCK_CACHE_MB";

/// Options to apply to every column family of the `perpetual` DB.
#[derive(Default)]
pub struct AuthorityPerpetualTablesOptions {
    /// Whether to enable write stalling on all column families.
    pub enable_write_stall: bool,
    /// On tidehunter, attach the per-keyspace objects compactor that retains
    /// only the latest version per ObjectID. Mutually exclusive with the
    /// object pruner — see `AuthorityStorePruner::new`.
    pub enable_objects_compactor: bool,
}

impl AuthorityPerpetualTablesOptions {
    /// Whether a node runs the tidehunter objects compactor: validators, which never prune, and
    /// any node configured with `num_epochs_to_retain = 0`, the setting the compactor replaces.
    /// Always `false` on RocksDB builds, which have no compactor.
    pub fn objects_compactor_enabled(is_validator: bool, num_epochs_to_retain: u64) -> bool {
        cfg!(tidehunter) && (is_validator || num_epochs_to_retain == 0)
    }

    #[cfg(not(tidehunter))]
    fn apply_to(&self, mut db_options: DBOptions) -> DBOptions {
        if !self.enable_write_stall {
            db_options = db_options.disable_write_throttling();
        }
        db_options
    }
}

/// AuthorityPerpetualTables contains data that must be preserved from one epoch to the next.
#[derive(DBMapUtils)]
#[cfg_attr(tidehunter, tidehunter)]
pub struct AuthorityPerpetualTables {
    /// This is a map between the object (ID, version) and the latest state of the object, namely the
    /// state that is needed to process new transactions.
    /// State is represented by `StoreObject` enum, which is either a move module or a move object.
    ///
    /// Note that while this map can store all versions of an object, we will eventually
    /// prune old object versions from the db.
    ///
    /// IMPORTANT: object versions must *only* be pruned if they appear as inputs in some
    /// TransactionEffects. Simply pruning all objects but the most recent is an error!
    /// This is because there can be partially executed transactions whose effects have not yet
    /// been written out, and which must be retried. But, they cannot be retried unless their input
    /// objects are still accessible!
    pub(crate) objects: DBMap<ObjectKey, StoreObjectWrapper>,

    /// This is a map between the transaction digest and the corresponding transaction that's known to be
    /// executable. This means that it may have been executed locally, or it may have been synced through
    /// state-sync but hasn't been executed yet.
    pub(crate) transactions: DBMap<TransactionDigest, TrustedTransaction>,

    /// A map between the transaction digest of a certificate to the effects of its execution.
    /// We store effects into this table in two different cases:
    /// 1. When a transaction is synced through state_sync, we store the effects here. These effects
    ///    are known to be final in the network, but may not have been executed locally yet.
    /// 2. When the transaction is executed locally on this node, we store the effects here. This means that
    ///    it's possible to store the same effects twice (once for the synced transaction, and once for the executed).
    ///
    /// It's also possible for the effects to be reverted if the transaction didn't make it into the epoch.
    pub(crate) effects: DBMap<TransactionEffectsDigest, TransactionEffects>,

    /// Transactions that have been executed locally on this node. We need this table since the `effects` table
    /// doesn't say anything about the execution status of the transaction on this node. When we wait for transactions
    /// to be executed, we wait for them to appear in this table. When we revert transactions, we remove them from both
    /// tables.
    pub(crate) executed_effects: DBMap<TransactionDigest, TransactionEffectsDigest>,

    // Events keyed by the digest of the transaction that produced them.
    pub(crate) events_2: DBMap<TransactionDigest, TransactionEvents>,

    // Loaded (and unchanged) runtime object references.
    pub(crate) unchanged_loaded_runtime_objects: DBMap<TransactionDigest, Vec<ObjectKey>>,

    /// DEPRECATED in favor of the table of the same name in authority_per_epoch_store.
    /// Please do not add new accessors/callsites.
    /// When transaction is executed via checkpoint executor, we store association here
    pub(crate) executed_transactions_to_checkpoint:
        DBMap<TransactionDigest, (EpochId, CheckpointSequenceNumber)>,

    // Finalized root state hash for epoch, to be included in CheckpointSummary
    // of last checkpoint of epoch. These values should only ever be written once
    // and never changed
    pub(crate) root_state_hash_by_epoch:
        DBMap<EpochId, (CheckpointSequenceNumber, GlobalStateHash)>,

    /// Parameters of the system fixed at the epoch start
    pub(crate) epoch_start_configuration: DBMap<(), EpochStartConfiguration>,

    /// A singleton table that stores latest pruned checkpoint. Used to keep objects pruner progress
    pub(crate) pruned_checkpoint: DBMap<(), CheckpointSequenceNumber>,

    /// Expected total amount of SUI in the network. This is expected to remain constant
    /// throughout the lifetime of the network. We check it at the end of each epoch if
    /// expensive checks are enabled. We cannot use 10B today because in tests we often
    /// inject extra gas objects into genesis.
    pub(crate) expected_network_sui_amount: DBMap<(), u64>,

    /// Expected imbalance between storage fund balance and the sum of storage rebate of all live objects.
    /// This could be non-zero due to bugs in earlier protocol versions.
    /// This number is the result of storage_fund_balance - sum(storage_rebate).
    pub(crate) expected_storage_fund_imbalance: DBMap<(), i64>,

    /// Table that stores the set of received objects and deleted objects and the version at
    /// which they were received. This is used to prevent possible race conditions around receiving
    /// objects (since they are not locked by the transaction manager) and for tracking shared
    /// objects that have been deleted. This table is meant to be pruned per-epoch, and all
    /// previous epochs other than the current epoch may be pruned safely.
    pub(crate) object_per_epoch_marker_table: DBMap<(EpochId, ObjectKey), MarkerValue>,
    pub(crate) object_per_epoch_marker_table_v2: DBMap<EpochMarkerKey, MarkerValue>,

    /// Tracks executed transaction digests across epochs.
    /// Used to support address balance gas payments feature.
    /// This table uses epoch-prefixed keys to support efficient pruning via range delete.
    pub(crate) executed_transaction_digests: DBMap<(EpochId, TransactionDigest), ()>,

    /// A singleton table recording the highest checkpoint whose transaction
    /// outputs (objects, effects, etc.) are durably committed to this store.
    /// It is written in the *same* atomic batch as those outputs (see
    /// `AuthorityStore::build_db_batch` and the checkpoint executor), so it is
    /// always consistent with the live object set even after an unclean stop.
    ///
    /// This differs from the checkpoint store's `highest_executed` watermark,
    /// which is bumped in a separate write after the outputs are committed: an
    /// abrupt stop can leave the object writes durable while `highest_executed`
    /// still lags. Consumers that read the live object set directly (e.g. the
    /// embedded rpc-store's bulk restore) use this watermark instead, so they
    /// never observe objects beyond the checkpoint they think they are at.
    ///
    /// IMPORTANT: TideHunter keyspaces are order-sensitive once written to disk.
    /// Keep new keyspaces append-only to preserve compatibility with existing DBs.
    pub(crate) highest_committed_checkpoint: DBMap<(), CheckpointSequenceNumber>,

    /// Most recent `UpdateTransactionDenyConfig` consensus message accepted from each
    /// allowlisted peer authority. Persisted across epochs so we can rebuild the
    /// merged effective deny config after a node restart. Pruned at epoch transitions
    /// when a peer is no longer in the active committee.
    pub(crate) shared_transaction_deny_configs: DBMap<AuthorityName, SharedTransactionDenyConfig>,

    /// Singleton: the highest generation this node has ever broadcast in an
    /// `UpdateTransactionDenyConfig` message.
    pub(crate) last_broadcast_deny_generation: DBMap<(), u64>,

    /// A singleton table recording the highest checkpoint whose transactions,
    /// effects, events and unchanged loaded runtime objects the checkpoint
    /// pruner (`prune_checkpoints`) has deleted. It is written in the same
    /// atomic batch as those deletes, so it never lags them. Tidehunter
    /// relocation filters remove these rows by epoch separately and do not
    /// advance it.
    ///
    /// The checkpoint store's `HighestPruned` watermark is written in a later,
    /// separate batch (it lives in another database), so it can briefly, or
    /// after an unclean stop, trail the deletes. Readers that judge whether a
    /// checkpoint's transaction data is still available take the maximum of
    /// both. The pruner itself resumes from `HighestPruned`, so a crash
    /// between the two writes re-runs the deletes, which are idempotent.
    pub(crate) pruned_effects_checkpoint: DBMap<(), CheckpointSequenceNumber>,
}

impl AuthorityPerpetualTables {
    pub fn path(parent_path: &Path) -> PathBuf {
        parent_path.join("perpetual")
    }

    #[cfg(not(tidehunter))]
    pub fn open(
        parent_path: &Path,
        db_options_override: Option<AuthorityPerpetualTablesOptions>,
        _pruner_watermark: Option<Arc<AtomicU64>>,
    ) -> Self {
        let db_options_override = db_options_override.unwrap_or_default();
        let db_options = db_options_override
            .apply_to(default_db_options().optimize_db_for_write_throughput(4, false));
        let table_options = DBMapTableConfigMap::new(BTreeMap::from([
            (
                "objects".to_string(),
                objects_table_config(db_options.clone()),
            ),
            (
                "transactions".to_string(),
                transactions_table_config(db_options.clone()),
            ),
            (
                "effects".to_string(),
                effects_table_config(db_options.clone()),
            ),
        ]));

        Self::open_tables_read_write(
            Self::path(parent_path),
            MetricConf::new("perpetual")
                .with_sampling(SamplingInterval::new(Duration::from_secs(60), 0)),
            Some(db_options.options),
            Some(table_options),
        )
    }

    #[cfg(tidehunter)]
    pub fn open(
        parent_path: &Path,
        db_options_override: Option<AuthorityPerpetualTablesOptions>,
        pruner_watermark: Option<Arc<AtomicU64>>,
    ) -> Self {
        use crate::authority::authority_store_pruner::apply_relocation_filter;
        tracing::warn!("AuthorityPerpetualTables using tidehunter");
        use typed_store::tidehunter_util::{
            Bytes, Decision, KeyIndexing, KeySpaceConfig, KeyType, ThConfig,
            default_cells_per_mutex, default_max_dirty_keys, default_mutex_count,
            default_value_cache_size,
        };
        let mutexes = default_mutex_count() * 2;
        let transaction_mutexes = mutexes * 4;
        let value_cache_size = default_value_cache_size();
        // effectively disables pruning if not set
        let pruner_watermark = pruner_watermark.unwrap_or(Arc::new(AtomicU64::new(0)));

        let bloom_config = KeySpaceConfig::new().with_bloom_filter(0.001, 32_000);
        let objects_compactor = |iter: &mut dyn DoubleEndedIterator<Item = &Bytes>| {
            let mut retain = HashSet::new();
            let mut previous: Option<&[u8]> = None;
            const OID_SIZE: usize = 32;
            for key in iter.rev() {
                if let Some(prev) = previous
                    && prev == &key[..OID_SIZE]
                {
                    continue;
                }
                previous = Some(&key[..OID_SIZE]);
                retain.insert(key.clone());
            }
            retain
        };
        let mut digest_prefix = vec![0; 8];
        digest_prefix[7] = 32;
        let uniform_key = KeyType::uniform(default_cells_per_mutex());
        let epoch_prefix_key = KeyType::from_prefix_bits(9 * 8 + 4);
        // TransactionDigest is serialized with an 8-byte prefix, so we include it in the key calculation
        let epoch_tx_digest_prefix_key =
            KeyType::from_prefix_bits((8/*EpochId*/ + 8/*TransactionDigest prefix*/) * 8 + 12);
        let object_indexing = KeyIndexing::fixed(32 + 8); //  KeyIndexing::key_reduction(32 + 8, 16..(32 + 8));
        let mut objects_config = KeySpaceConfig::new()
            .with_max_dirty_keys(16 * default_max_dirty_keys())
            .with_value_cache_size(2 * value_cache_size);
        if matches!(db_options_override, Some(options) if options.enable_objects_compactor) {
            objects_config = objects_config.with_compactor(Box::new(objects_compactor));
        }

        let configs = vec![
            (
                "objects".to_string(),
                ThConfig::new_with_config_indexing(
                    object_indexing,
                    mutexes * 4,
                    KeyType::uniform(1),
                    objects_config,
                ),
            ),
            (
                "transactions".to_string(),
                ThConfig::new_with_rm_prefix_indexing(
                    KeyIndexing::key_reduction(32, 0..16),
                    transaction_mutexes,
                    uniform_key,
                    KeySpaceConfig::new()
                        .with_value_cache_size(2 * value_cache_size)
                        .with_relocation_filter(|_, _| Decision::Remove),
                    digest_prefix.clone(),
                ),
            ),
            (
                "effects".to_string(),
                ThConfig::new_with_rm_prefix_indexing(
                    KeyIndexing::key_reduction(32, 0..16),
                    transaction_mutexes,
                    uniform_key,
                    apply_relocation_filter(
                        bloom_config.clone().with_value_cache_size(value_cache_size),
                        pruner_watermark.clone(),
                        |effects: TransactionEffects| effects.executed_epoch(),
                        false,
                    ),
                    digest_prefix.clone(),
                ),
            ),
            (
                "executed_effects".to_string(),
                ThConfig::new_with_rm_prefix_indexing(
                    KeyIndexing::key_reduction(32, 0..16),
                    transaction_mutexes,
                    uniform_key,
                    bloom_config
                        .clone()
                        .with_value_cache_size(value_cache_size)
                        .with_relocation_filter(|_, _| Decision::Remove),
                    digest_prefix.clone(),
                ),
            ),
            (
                "events".to_string(),
                ThConfig::new_with_rm_prefix(
                    32 + 8,
                    mutexes,
                    uniform_key,
                    KeySpaceConfig::default().with_relocation_filter(|_, _| Decision::Remove),
                    digest_prefix.clone(),
                ),
            ),
            (
                "events_2".to_string(),
                ThConfig::new_with_rm_prefix(
                    32,
                    mutexes,
                    uniform_key,
                    KeySpaceConfig::default().with_relocation_filter(|_, _| Decision::Remove),
                    digest_prefix.clone(),
                ),
            ),
            (
                "unchanged_loaded_runtime_objects".to_string(),
                ThConfig::new_with_rm_prefix(
                    32,
                    mutexes,
                    uniform_key,
                    KeySpaceConfig::default().with_relocation_filter(|_, _| Decision::Remove),
                    digest_prefix.clone(),
                ),
            ),
            (
                "executed_transactions_to_checkpoint".to_string(),
                ThConfig::new_with_rm_prefix(
                    32,
                    mutexes,
                    uniform_key,
                    apply_relocation_filter(
                        KeySpaceConfig::default(),
                        pruner_watermark.clone(),
                        |(epoch_id, _): (EpochId, CheckpointSequenceNumber)| epoch_id,
                        false,
                    ),
                    digest_prefix.clone(),
                ),
            ),
            (
                "root_state_hash_by_epoch".to_string(),
                ThConfig::new(8, 1, KeyType::uniform(1)),
            ),
            (
                "epoch_start_configuration".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
            (
                "pruned_checkpoint".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
            (
                "expected_network_sui_amount".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
            (
                "expected_storage_fund_imbalance".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
            (
                "object_per_epoch_marker_table".to_string(),
                ThConfig::new_with_config_indexing(
                    KeyIndexing::VariableLength,
                    mutexes,
                    epoch_prefix_key,
                    apply_relocation_filter(
                        KeySpaceConfig::default(),
                        pruner_watermark.clone(),
                        |(epoch_id, _): (EpochId, ObjectKey)| epoch_id,
                        true,
                    ),
                ),
            ),
            (
                "object_per_epoch_marker_table_v2".to_string(),
                ThConfig::new_with_config_indexing(
                    KeyIndexing::fixed(EPOCH_MARKER_KEY_SIZE),
                    mutexes,
                    epoch_prefix_key,
                    apply_relocation_filter(
                        bloom_config.clone(),
                        pruner_watermark.clone(),
                        |k: EpochMarkerKey| k.0,
                        true,
                    ),
                ),
            ),
            (
                "executed_transaction_digests".to_string(),
                ThConfig::new_with_config_indexing(
                    // EpochId + (TransactionDigest)
                    KeyIndexing::fixed(8 + (32 + 8)),
                    transaction_mutexes,
                    epoch_tx_digest_prefix_key,
                    apply_relocation_filter(
                        bloom_config.clone(),
                        pruner_watermark.clone(),
                        |(epoch_id, _): (EpochId, TransactionDigest)| epoch_id,
                        true,
                    ),
                ),
            ),
            (
                "highest_committed_checkpoint".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
            (
                "shared_transaction_deny_configs".to_string(),
                // AuthorityName encodes to 104 bytes via BCS (8-byte tuple-struct
                // prefix + 96-byte BLS12381 pubkey), matching authority_capabilities_v2.
                // Tiny table (one row per allowlisted committee member).
                ThConfig::new(104, 1, KeyType::uniform(1)),
            ),
            (
                "last_broadcast_deny_generation".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
            (
                "pruned_effects_checkpoint".to_string(),
                ThConfig::new(0, 1, KeyType::uniform(1)),
            ),
        ];
        Self::open_tables_read_write(
            Self::path(parent_path),
            MetricConf::new("perpetual")
                .with_sampling(SamplingInterval::new(Duration::from_secs(60), 0)),
            configs.into_iter().collect(),
        )
    }

    #[cfg(not(tidehunter))]
    pub fn open_readonly(parent_path: &Path) -> AuthorityPerpetualTablesReadOnly {
        Self::get_read_only_handle(
            Self::path(parent_path),
            None,
            None,
            MetricConf::new("perpetual_readonly"),
        )
    }

    #[cfg(tidehunter)]
    pub fn open_readonly(parent_path: &Path) -> Self {
        Self::open(parent_path, None, None)
    }

    #[cfg(tidehunter)]
    pub fn force_rebuild_control_region(&self) -> anyhow::Result<()> {
        self.objects.db.force_rebuild_control_region()
    }

    /// Wait for tidehunter background threads to finish before allowing the caller
    /// to e.g. rename the database directory. Consumes `Arc<Self>` so all internal
    /// `Arc<Database>` clones held by the column family `DBMap`s are released as
    /// part of the drop, leaving only the `Arc<Database>` extracted here.
    #[cfg(tidehunter)]
    pub fn wait_for_tidehunter_background_threads(self: Arc<Self>) {
        let strong = Arc::strong_count(&self);
        if strong != 1 {
            println!(
                "WARNING: wait_for_tidehunter_background_threads called with Arc<AuthorityPerpetualTables> strong_count={} (expected 1); other clones will keep DBMap.db Arc<Database> alive past drop(self) and the inner Database wait will warn/timeout",
                strong,
            );
        }
        let db = self.objects.db.clone();
        drop(self);
        db.wait_for_tidehunter_background_threads();
    }

    // This is used by indexer to find the correct version of dynamic field child object.
    // We do not store the version of the child object, but because of lamport timestamp,
    // we know the child must have version number less then or eq to the parent.
    pub fn find_object_lt_or_eq_version(
        &self,
        object_id: ObjectID,
        version: SequenceNumber,
    ) -> SuiResult<Option<Object>> {
        let mut iter = self.objects.reversed_safe_iter_with_bounds(
            Some(ObjectKey::min_for_id(&object_id)),
            Some(ObjectKey(object_id, version)),
        )?;
        match iter.next() {
            Some(Ok((key, o))) => self.object(&key, o),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// The newest row of `object_id` at or below `version`: the object, or the tombstone if it
    /// was deleted or wrapped there. Reads the table directly, so it sees only versions the
    /// writeback cache has committed.
    ///
    /// The pruner deletes the versions it prunes with range deletes, which the table's read
    /// options ignore, so a range-deleted version stays readable until compaction drops it.
    /// Compaction can drop a newer one before an older one, so this can return a pruned version
    /// older than the one that replaced it. Callers tell a pruned version apart.
    pub fn find_object_or_tombstone_lt_or_eq_version(
        &self,
        object_id: ObjectID,
        version: SequenceNumber,
    ) -> SuiResult<Option<ObjectOrTombstone>> {
        let mut iter = self.objects.reversed_safe_iter_with_bounds(
            Some(ObjectKey::min_for_id(&object_id)),
            Some(ObjectKey(object_id, version)),
        )?;
        let Some((key, value)) = iter.next().transpose()? else {
            return Ok(None);
        };
        if let Some(tombstone) = self.tombstone_reference(&key, &value)? {
            return Ok(Some(ObjectOrTombstone::Tombstone(tombstone)));
        }
        Ok(self.object(&key, value)?.map(ObjectOrTombstone::Object))
    }

    /// Iterate the versions of `object_id` within `versions`, oldest first, or newest first if
    /// `descending`, each a live object or the tombstone at which the object was deleted or
    /// wrapped. Reads the table directly, so it sees only versions the writeback cache has
    /// committed.
    pub fn object_versions_iter(
        &self,
        object_id: ObjectID,
        versions: RangeInclusive<SequenceNumber>,
        descending: bool,
    ) -> SuiResult<impl Iterator<Item = SuiResult<ObjectOrTombstone>> + '_> {
        let low = ObjectKey(object_id, *versions.start());
        let high = ObjectKey(object_id, *versions.end());
        let rows = if descending {
            self.objects
                .reversed_safe_iter_with_bounds(Some(low), Some(high))?
        } else {
            self.objects.safe_range_iter(low..=high)
        };
        Ok(rows.map(|row| {
            let (key, value) = row?;
            if let Some(tombstone) = self.tombstone_reference(&key, &value)? {
                return Ok(ObjectOrTombstone::Tombstone(tombstone));
            }
            let object = self
                .object(&key, value)?
                .expect("Non tombstone store object could not be converted to object");
            Ok(ObjectOrTombstone::Object(object))
        }))
    }

    fn construct_object(
        &self,
        object_key: &ObjectKey,
        store_object: StoreObjectValue,
    ) -> Result<Object, SuiError> {
        try_construct_object(object_key, store_object)
    }

    // Constructs `sui_types::object::Object` from `StoreObjectWrapper`.
    // Returns `None` if object was deleted/wrapped
    pub fn object(
        &self,
        object_key: &ObjectKey,
        store_object: StoreObjectWrapper,
    ) -> Result<Option<Object>, SuiError> {
        let StoreObject::Value(store_object) = store_object.migrate().into_inner() else {
            return Ok(None);
        };
        Ok(Some(self.construct_object(object_key, *store_object)?))
    }

    pub fn object_reference(
        &self,
        object_key: &ObjectKey,
        store_object: StoreObjectWrapper,
    ) -> Result<ObjectRef, SuiError> {
        let obj_ref = match store_object.migrate().into_inner() {
            StoreObject::Value(object) => self
                .construct_object(object_key, *object)?
                .compute_object_reference(),
            StoreObject::Deleted => (
                object_key.0,
                object_key.1,
                ObjectDigest::OBJECT_DIGEST_DELETED,
            ),
            StoreObject::Wrapped => (
                object_key.0,
                object_key.1,
                ObjectDigest::OBJECT_DIGEST_WRAPPED,
            ),
        };
        Ok(obj_ref)
    }

    pub fn tombstone_reference(
        &self,
        object_key: &ObjectKey,
        store_object: &StoreObjectWrapper,
    ) -> Result<Option<ObjectRef>, SuiError> {
        let obj_ref = match store_object.inner() {
            StoreObject::Deleted => Some((
                object_key.0,
                object_key.1,
                ObjectDigest::OBJECT_DIGEST_DELETED,
            )),
            StoreObject::Wrapped => Some((
                object_key.0,
                object_key.1,
                ObjectDigest::OBJECT_DIGEST_WRAPPED,
            )),
            _ => None,
        };
        Ok(obj_ref)
    }

    pub fn get_latest_object_ref_or_tombstone(
        &self,
        object_id: ObjectID,
    ) -> Result<Option<ObjectRef>, SuiError> {
        let mut iterator = self.objects.reversed_safe_iter_with_bounds(
            Some(ObjectKey::min_for_id(&object_id)),
            Some(ObjectKey::max_for_id(&object_id)),
        )?;

        if let Some(Ok((object_key, value))) = iterator.next()
            && object_key.0 == object_id
        {
            return Ok(Some(self.object_reference(&object_key, value)?));
        }
        Ok(None)
    }

    pub fn get_latest_object_or_tombstone(
        &self,
        object_id: ObjectID,
    ) -> Result<Option<(ObjectKey, StoreObjectWrapper)>, SuiError> {
        let mut iterator = self.objects.reversed_safe_iter_with_bounds(
            Some(ObjectKey::min_for_id(&object_id)),
            Some(ObjectKey::max_for_id(&object_id)),
        )?;

        if let Some(Ok((object_key, value))) = iterator.next()
            && object_key.0 == object_id
        {
            return Ok(Some((object_key, value)));
        }
        Ok(None)
    }

    pub fn get_recovery_epoch_at_restart(&self) -> SuiResult<EpochId> {
        Ok(self
            .epoch_start_configuration
            .get(&())?
            .expect("Must have current epoch.")
            .epoch_start_state()
            .epoch())
    }

    pub fn set_epoch_start_configuration(
        &self,
        epoch_start_configuration: &EpochStartConfiguration,
    ) -> SuiResult {
        let mut wb = self.epoch_start_configuration.batch();
        wb.insert_batch(
            &self.epoch_start_configuration,
            std::iter::once(((), epoch_start_configuration)),
        )?;
        wb.write()?;
        Ok(())
    }

    pub fn get_highest_pruned_checkpoint(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        self.pruned_checkpoint.get(&())
    }

    pub fn set_highest_pruned_checkpoint(
        &self,
        wb: &mut DBBatch,
        checkpoint_number: CheckpointSequenceNumber,
    ) -> SuiResult {
        wb.insert_batch(&self.pruned_checkpoint, [((), checkpoint_number)])?;
        Ok(())
    }

    pub fn get_highest_committed_checkpoint(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        self.highest_committed_checkpoint.get(&())
    }

    /// Stage the highest-committed-checkpoint watermark into `wb`: the higher of
    /// `checkpoint_number` and the stored value. Must be called on the same batch that commits
    /// the checkpoint's transaction outputs so the watermark and the outputs land atomically.
    /// After an unclean stop, the executor commits checkpoints again from the one after its
    /// highest executed checkpoint, below outputs the store already holds, so the watermark keeps
    /// the highest checkpoint whose outputs the store holds.
    pub fn set_highest_committed_checkpoint(
        &self,
        wb: &mut DBBatch,
        checkpoint_number: CheckpointSequenceNumber,
    ) -> SuiResult {
        let highest = self
            .get_highest_committed_checkpoint()?
            .map_or(checkpoint_number, |stored| stored.max(checkpoint_number));
        wb.insert_batch(&self.highest_committed_checkpoint, [((), highest)])?;
        Ok(())
    }

    pub fn set_highest_committed_checkpoint_without_wb(
        &self,
        checkpoint_number: CheckpointSequenceNumber,
    ) -> SuiResult {
        let mut wb = self.highest_committed_checkpoint.batch();
        self.set_highest_committed_checkpoint(&mut wb, checkpoint_number)?;
        wb.write()?;
        Ok(())
    }

    pub fn get_highest_pruned_effects_checkpoint(
        &self,
    ) -> Result<Option<CheckpointSequenceNumber>, TypedStoreError> {
        self.pruned_effects_checkpoint.get(&())
    }

    /// Stage the pruned-effects watermark into `wb`. Must be called on the
    /// same batch that deletes the checkpoints' transaction data.
    pub fn set_highest_pruned_effects_checkpoint(
        &self,
        wb: &mut DBBatch,
        checkpoint_number: CheckpointSequenceNumber,
    ) -> SuiResult {
        wb.insert_batch(&self.pruned_effects_checkpoint, [((), checkpoint_number)])?;
        Ok(())
    }

    pub fn get_transaction(
        &self,
        digest: &TransactionDigest,
    ) -> SuiResult<Option<TrustedTransaction>> {
        let Some(transaction) = self.transactions.get(digest)? else {
            return Ok(None);
        };
        Ok(Some(transaction))
    }

    pub fn list_transactions_from(
        &self,
        start: Option<TransactionDigest>,
        limit: usize,
    ) -> Result<Vec<TransactionDigest>, typed_store::TypedStoreError> {
        let iter = self.transactions.safe_iter_with_bounds(start, None);
        let mut result = Vec::with_capacity(limit);
        for item in iter.take(limit) {
            let (digest, _) = item?;
            result.push(digest);
        }
        Ok(result)
    }

    pub fn get_executed_effects_digest(
        &self,
        tx_digest: &TransactionDigest,
    ) -> Result<Option<TransactionEffectsDigest>, typed_store::TypedStoreError> {
        self.executed_effects.get(tx_digest)
    }

    pub fn get_effects_by_digest(
        &self,
        effects_digest: &TransactionEffectsDigest,
    ) -> Result<Option<TransactionEffects>, typed_store::TypedStoreError> {
        self.effects.get(effects_digest)
    }

    /// Batch insert executed transaction digests for a given epoch.
    /// Used by formal snapshot restore to backfill transaction digests from the previous epoch.
    pub fn insert_executed_transaction_digests_batch(
        &self,
        epoch: EpochId,
        digests: impl Iterator<Item = TransactionDigest>,
    ) -> SuiResult {
        let mut batch = self.executed_transaction_digests.batch();
        batch.insert_batch(
            &self.executed_transaction_digests,
            digests.map(|digest| ((epoch, digest), ())),
        )?;
        batch.write()?;
        Ok(())
    }

    pub fn get_effects(&self, digest: &TransactionDigest) -> SuiResult<Option<TransactionEffects>> {
        let Some(effect_digest) = self.executed_effects.get(digest)? else {
            return Ok(None);
        };
        Ok(self.effects.get(&effect_digest)?)
    }

    pub(crate) fn was_transaction_executed_in_last_epoch(
        &self,
        digest: &TransactionDigest,
        current_epoch: EpochId,
    ) -> bool {
        if current_epoch == 0 {
            return false;
        }
        self.executed_transaction_digests
            .contains_key(&(current_epoch - 1, *digest))
            .expect("db error")
    }

    // DEPRECATED as the backing table has been moved to authority_per_epoch_store.
    // Please do not add new accessors/callsites.
    pub fn get_checkpoint_sequence_number(
        &self,
        digest: &TransactionDigest,
    ) -> SuiResult<Option<(EpochId, CheckpointSequenceNumber)>> {
        Ok(self.executed_transactions_to_checkpoint.get(digest)?)
    }

    pub fn set_highest_pruned_checkpoint_without_wb(
        &self,
        checkpoint_number: CheckpointSequenceNumber,
    ) -> SuiResult {
        let mut wb = self.pruned_checkpoint.batch();
        self.set_highest_pruned_checkpoint(&mut wb, checkpoint_number)?;
        wb.write()?;
        Ok(())
    }

    pub fn database_is_empty(&self) -> SuiResult<bool> {
        Ok(self.objects.safe_iter().next().is_none())
    }

    pub fn iter_live_object_set(&self, include_wrapped_object: bool) -> LiveSetIter<'_> {
        LiveSetIter {
            iter: Box::new(self.objects.safe_iter()),
            tables: self,
            prev: None,
            include_wrapped_object,
        }
    }

    pub fn range_iter_live_object_set(
        &self,
        lower_bound: Option<ObjectID>,
        upper_bound: Option<ObjectID>,
        include_wrapped_object: bool,
    ) -> LiveSetIter<'_> {
        let lower_bound = lower_bound.as_ref().map(ObjectKey::min_for_id);
        let upper_bound = upper_bound.as_ref().map(ObjectKey::max_for_id);

        LiveSetIter {
            iter: Box::new(self.objects.safe_iter_with_bounds(lower_bound, upper_bound)),
            tables: self,
            prev: None,
            include_wrapped_object,
        }
    }

    pub fn checkpoint_db(&self, path: &Path) -> SuiResult {
        // This checkpoints the entire db and not just objects table
        self.objects.checkpoint_db(path).map_err(Into::into)
    }

    pub fn insert_root_state_hash(
        &self,
        epoch: EpochId,
        last_checkpoint_of_epoch: CheckpointSequenceNumber,
        hash: GlobalStateHash,
    ) -> SuiResult {
        self.root_state_hash_by_epoch
            .insert(&epoch, &(last_checkpoint_of_epoch, hash))?;
        Ok(())
    }

    pub fn insert_object_test_only(&self, object: Object) -> SuiResult {
        let object_reference = object.compute_object_reference();
        let wrapper = get_store_object(object);
        let mut wb = self.objects.batch();
        wb.insert_batch(
            &self.objects,
            std::iter::once((ObjectKey::from(object_reference), wrapper)),
        )?;
        wb.write()?;
        Ok(())
    }

    // fallible get object methods for sui-tool, which may need to attempt to read a corrupted database
    pub fn get_object_fallible(&self, object_id: &ObjectID) -> SuiResult<Option<Object>> {
        let obj_entry = self
            .objects
            .reversed_safe_iter_with_bounds(None, Some(ObjectKey::max_for_id(object_id)))?
            .next();

        match obj_entry.transpose()? {
            Some((ObjectKey(obj_id, version), obj)) if obj_id == *object_id => {
                Ok(self.object(&ObjectKey(obj_id, version), obj)?)
            }
            _ => Ok(None),
        }
    }

    pub fn get_object_by_key_fallible(
        &self,
        object_id: &ObjectID,
        version: VersionNumber,
    ) -> SuiResult<Option<Object>> {
        Ok(self
            .objects
            .get(&ObjectKey(*object_id, version))?
            .and_then(|object| {
                self.object(&ObjectKey(*object_id, version), object)
                    .expect("object construction error")
            }))
    }
}

impl ObjectStore for AuthorityPerpetualTables {
    /// Read an object and return it, or Ok(None) if the object was not found.
    fn get_object(&self, object_id: &ObjectID) -> Option<Object> {
        self.get_object_fallible(object_id).expect("db error")
    }

    fn get_object_by_key(&self, object_id: &ObjectID, version: VersionNumber) -> Option<Object> {
        self.get_object_by_key_fallible(object_id, version)
            .expect("db error")
    }
}

pub struct LiveSetIter<'a> {
    iter: DbIterator<'a, (ObjectKey, StoreObjectWrapper)>,
    tables: &'a AuthorityPerpetualTables,
    prev: Option<(ObjectKey, StoreObjectWrapper)>,
    /// Whether a wrapped object is considered as a live object.
    include_wrapped_object: bool,
}

#[derive(Eq, PartialEq, Debug, Clone, Deserialize, Serialize, Hash)]
pub enum LiveObject {
    Normal(Object),
    Wrapped(ObjectKey),
}

impl LiveObject {
    pub fn object_id(&self) -> ObjectID {
        match self {
            LiveObject::Normal(obj) => obj.id(),
            LiveObject::Wrapped(key) => key.0,
        }
    }

    pub fn version(&self) -> SequenceNumber {
        match self {
            LiveObject::Normal(obj) => obj.version(),
            LiveObject::Wrapped(key) => key.1,
        }
    }

    pub fn object_reference(&self) -> ObjectRef {
        match self {
            LiveObject::Normal(obj) => obj.compute_object_reference(),
            LiveObject::Wrapped(key) => (key.0, key.1, ObjectDigest::OBJECT_DIGEST_WRAPPED),
        }
    }
}

impl LiveSetIter<'_> {
    fn store_object_wrapper_to_live_object(
        &self,
        object_key: ObjectKey,
        store_object: StoreObjectWrapper,
    ) -> Option<LiveObject> {
        match store_object.migrate().into_inner() {
            StoreObject::Value(object) => {
                let object = self
                    .tables
                    .construct_object(&object_key, *object)
                    .expect("Constructing object from store cannot fail");
                Some(LiveObject::Normal(object))
            }
            StoreObject::Wrapped => {
                if self.include_wrapped_object {
                    Some(LiveObject::Wrapped(object_key))
                } else {
                    None
                }
            }
            StoreObject::Deleted => None,
        }
    }
}

impl Iterator for LiveSetIter<'_> {
    type Item = LiveObject;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(Ok((next_key, next_value))) = self.iter.next() {
                let prev = self.prev.take();
                self.prev = Some((next_key, next_value));

                if let Some((prev_key, prev_value)) = prev
                    && prev_key.0 != next_key.0
                {
                    let live_object =
                        self.store_object_wrapper_to_live_object(prev_key, prev_value);
                    if live_object.is_some() {
                        return live_object;
                    }
                }
                continue;
            }
            if let Some((key, value)) = self.prev.take() {
                let live_object = self.store_object_wrapper_to_live_object(key, value);
                if live_object.is_some() {
                    return live_object;
                }
            }
            return None;
        }
    }
}

// These functions are used to initialize the DB tables
#[cfg(not(tidehunter))]
fn objects_table_config(db_options: DBOptions) -> DBOptions {
    db_options
        .optimize_for_write_throughput()
        .optimize_for_read(read_size_from_env(ENV_VAR_OBJECTS_BLOCK_CACHE_SIZE).unwrap_or(5 * 1024))
}

#[cfg(not(tidehunter))]
fn transactions_table_config(db_options: DBOptions) -> DBOptions {
    db_options
        .optimize_for_write_throughput()
        .optimize_for_point_lookup(
            read_size_from_env(ENV_VAR_TRANSACTIONS_BLOCK_CACHE_SIZE).unwrap_or(512),
        )
}

#[cfg(not(tidehunter))]
fn effects_table_config(db_options: DBOptions) -> DBOptions {
    db_options
        .optimize_for_write_throughput()
        .optimize_for_point_lookup(
            read_size_from_env(ENV_VAR_EFFECTS_BLOCK_CACHE_SIZE).unwrap_or(1024),
        )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[cfg(not(tidehunter))]
    use sui_types::base_types::SuiAddress;
    #[cfg(not(tidehunter))]
    use sui_types::object::Owner;

    #[test]
    fn objects_compactor_enabled_only_on_tidehunter() {
        let enabled = AuthorityPerpetualTablesOptions::objects_compactor_enabled;
        // RocksDB has no compactor, so its full nodes may combine retention 0 with rpc indexing.
        assert_eq!(enabled(false, 0), cfg!(tidehunter));
        assert_eq!(enabled(true, 2), cfg!(tidehunter));
        // Full nodes that retain old object versions keep the object pruner.
        assert!(!enabled(false, 2));
    }

    /// Committing a checkpoint below the stored highest committed checkpoint, as after an
    /// unclean stop, leaves the watermark where it was; a higher one raises it.
    #[tokio::test]
    async fn highest_committed_checkpoint_never_falls() {
        let dir = tempfile::tempdir().unwrap();
        let tables = AuthorityPerpetualTables::open(dir.path(), None, None);
        let commit = |checkpoint| {
            let mut batch = tables.highest_committed_checkpoint.batch();
            tables
                .set_highest_committed_checkpoint(&mut batch, checkpoint)
                .unwrap();
            batch.write().unwrap();
            tables.get_highest_committed_checkpoint().unwrap()
        };

        assert_eq!(commit(10), Some(10));
        assert_eq!(commit(7), Some(10));
        assert_eq!(commit(11), Some(11));
    }

    /// Version `version` of `id`, written by `previous_transaction`.
    #[cfg(not(tidehunter))]
    pub(crate) fn object_version(
        id: ObjectID,
        version: u64,
        previous_transaction: TransactionDigest,
    ) -> Object {
        let mut object = Object::with_id_owner_version_for_testing(
            id,
            SequenceNumber::from_u64(version),
            Owner::AddressOwner(SuiAddress::ZERO),
        )
        .into_inner();
        object.previous_transaction = previous_transaction;
        object.into()
    }

    /// Write `versions` of one object, oldest first, and range-delete all but the newest, as the
    /// pruner does once the newest replaces them. The oldest is flushed to an SST file first; the
    /// others share the range delete's memtable, so the flush after it drops them while the
    /// oldest survives until compaction. The table's scans, which ignore range deletions, then
    /// read the oldest for a bound between the second one and the newest. `flush_dir` is a
    /// directory the two database checkpoints that flush the memtables are written under.
    #[cfg(not(tidehunter))]
    pub(crate) fn write_and_prune_all_but_newest(
        tables: &AuthorityPerpetualTables,
        flush_dir: &Path,
        versions: &[Object],
    ) {
        let [oldest, rest @ ..] = versions else {
            panic!("no versions to write");
        };
        let newest = rest.last().expect("one version cannot be pruned");
        let insert = |object: &Object| {
            tables
                .objects
                .insert(
                    &ObjectKey(object.id(), object.version()),
                    &get_store_object(object.clone()),
                )
                .unwrap();
        };
        // A database checkpoint flushes every column family's memtable; `DBMap::flush` flushes
        // only the default one.
        let flush = |name: &str| {
            tables.objects.checkpoint_db(&flush_dir.join(name)).unwrap();
        };
        insert(oldest);
        flush("first");
        rest.iter().for_each(insert);
        let mut batch = tables.objects.batch();
        batch
            .schedule_delete_range(
                &tables.objects,
                &ObjectKey(oldest.id(), oldest.version()),
                &ObjectKey(newest.id(), newest.version()),
            )
            .unwrap();
        batch.write().unwrap();
        flush("second");
    }
}
