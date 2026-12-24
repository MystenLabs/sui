// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{DBMetrics, StorageType, rocks::MetricConf, util::ensure_database_type};
use bincode::Options;
use mysten_metrics::RegistryID;
use prometheus::{HistogramTimer, Registry};
use serde::de::DeserializeOwned;
use std::env;
use std::path::Path;
use std::sync::Arc;
use tidehunter::compressed_batch::BatchCodec;
use tidehunter::config::Config;
use tidehunter::db::Db;
use tidehunter::iterators::db_iterator::DbIterator;
use tidehunter::key_shape::KeyShape;
use tidehunter::metrics::Metrics;
pub use tidehunter::{
    Decision, WalPosition,
    key_shape::{KeyIndexing, KeyShapeBuilder, KeySpaceConfig, KeyType},
    minibytes::Bytes,
};
use typed_store_error::TypedStoreError;

#[derive(Clone)]
pub struct ThConfig {
    key_indexing: KeyIndexing,
    key_type: KeyType,
    mutexes: usize,
    config: KeySpaceConfig,
    pub prefix: Option<Vec<u8>>,
}

pub fn open(path: &Path, key_shape: KeyShape, metric_conf: &MetricConf) -> (Arc<Db>, RegistryID) {
    std::fs::create_dir_all(path).expect("failed to open tidehunter db");
    let registry_service = &DBMetrics::get().registry_serivce;
    let registry = new_db_registry(metric_conf.db_name.clone());
    let registry_id = registry_service.add(registry.clone());
    let metrics = Metrics::new_in(&registry);
    ensure_database_type(path, StorageType::TideHunter).expect("failed to open tidehunter db");
    // `Db::open` reconciles the declared shape against the persisted registry
    // (matching by name; supports reorder/add/remove). Callers resolve each
    // column family's handle by name via `Db::ks`.
    let db = Db::open(path, key_shape, Arc::new(thdb_config(metric_conf)), metrics)
        .expect("failed to open tidehunter db");
    destroy_undeclared_key_spaces(&db, path);
    db.start_periodic_snapshot();
    (db, registry_id)
}

/// Destroys key spaces that exist in the database but are no longer declared
/// in the `KeyShape`, i.e. tables that were removed from the DBMap struct.
/// `Db::open` retains such key spaces internally (data preserved, not
/// exposed); destroying them persists a registry tombstone so their data is
/// dropped and disk space is reclaimed through the regular GC cadences.
fn destroy_undeclared_key_spaces(db: &Db, path: &Path) {
    let registry = Db::load_key_shape(path).expect("failed to load tidehunter key shape registry");
    for ks in registry.iter_ks() {
        if ks.destroyed() || db.try_ks(ks.name()).is_some() {
            continue;
        }
        tracing::warn!(
            "destroying tidehunter key space '{}': present in database but not declared",
            ks.name()
        );
        db.destroy_key_space(ks.name())
            .expect("failed to destroy tidehunter key space");
    }
}

fn new_db_registry(name: String) -> Registry {
    let labels = [("db".to_string(), name)].into_iter().collect();
    Registry::new_custom(None, Some(labels)).expect("failed to create registry")
}

pub fn add_key_space(builder: &mut KeyShapeBuilder, name: &str, config: &ThConfig) {
    // `add_key_space_config_indexing` returns `&mut KeyShapeBuilder`; the
    // canonical handle is no longer assigned here. It is resolved by name from
    // the `KeySpaces` returned by `open` (see the DBMapUtils derive macro).
    builder.add_key_space_config_indexing(
        name,
        config.key_indexing.clone(),
        config.mutexes,
        config.key_type,
        config.config.clone(),
    );
}

fn parse_env_usize(name: &str, minimum: usize) -> Option<usize> {
    env::var(name).ok().map(|value| {
        let parsed = value
            .parse::<usize>()
            .unwrap_or_else(|_| panic!("Failed to parse {name}"));
        assert!(parsed >= minimum, "{name} must be at least {minimum}");
        println!("Using {name} from env variable {parsed}");
        parsed
    })
}

fn parse_env_bool(name: &str) -> Option<bool> {
    env::var(name).ok().map(|value| {
        let parsed = value
            .parse::<bool>()
            .unwrap_or_else(|_| panic!("Failed to parse {name}"));
        println!("Using {name} from env variable {parsed}");
        parsed
    })
}

fn parse_env_pct(name: &str) -> Option<u8> {
    env::var(name).ok().map(|value| parse_pct(name, &value))
}

/// Parses a percentage in `1..=100`.
fn parse_pct(name: &str, value: &str) -> u8 {
    let parsed = value
        .parse::<u8>()
        .unwrap_or_else(|_| panic!("Failed to parse {name}"));
    assert!(
        (1..=100).contains(&parsed),
        "{name} must be between 1 and 100"
    );
    println!("Using {name} from env variable {parsed}");
    parsed
}

pub fn default_max_dirty_keys() -> usize {
    parse_env_usize("TH_DEFAULT_MAX_DIRTY_KEYS", 1).unwrap_or(1024)
}

fn thdb_config(metric_conf: &MetricConf) -> Config {
    let frag_size = if let Ok(frag_size) = env::var("TH_FRAG_SIZE") {
        let frag_size = frag_size.parse().expect("Failed to parse TH_FRAG_SIZE");
        assert!(frag_size > 0, "TH_FRAG_SIZE must be more then 0");
        assert!(
            frag_size % (4 * 1024) == 0,
            "TH_FRAG_SIZE must be page aligned({frag_size} given)"
        );
        println!("Using frag size from env variable {frag_size}");
        frag_size
    } else {
        #[cfg(debug_assertions)]
        {
            32 * 1024 * 1024
        } // 32 Mb for tests
        #[cfg(not(debug_assertions))]
        {
            1024 * 1024 * 1024
        } // 1 Gb for prod
    };
    #[cfg(debug_assertions)]
    let max_maps = 4;
    #[cfg(not(debug_assertions))]
    let max_maps = 8; // 8Gb of mapped space for prod
    let max_maps = parse_env_usize("TH_MAX_MAPS", 1).unwrap_or(max_maps);
    let max_maps = if metric_conf.db_name.starts_with("perpetual") {
        max_maps * 2
    } else {
        max_maps
    };
    let max_index_maps = Some(parse_env_usize("TH_MAX_INDEX_MAPS", 3).unwrap_or(3));
    #[cfg(debug_assertions)]
    let commit_pool_size = 0;
    #[cfg(not(debug_assertions))]
    let commit_pool_size = 8; // Use thread pool to commit large batches
    #[cfg(debug_assertions)]
    let num_flusher_threads = 1;
    #[cfg(not(debug_assertions))]
    let num_flusher_threads = 4;
    let batch_codec = metric_conf
        .enable_th_batch_compression
        .then_some(BatchCodec::Lz4);
    let compressed_batch_cache_bytes = metric_conf.enable_th_batch_compression.then(|| {
        parse_env_usize("TH_COMPRESSED_BATCH_CACHE_BYTES", 1).unwrap_or(4 * 1024 * 1024 * 1024)
    });
    let default_config = Config::default();
    // Whole-blob cache for index blobs that aged out of the index WAL mmap window. Only the
    // perpetual db grows micro-cell sections to most of a fragment (fullnodes keep every object
    // version until pruning, and all system objects share one micro-cell); elsewhere the
    // admission floor keeps every blob out and the cache would only cost its bookkeeping.
    // The budget is twice the fragment size, so a blob at the fragment ceiling and the fills in
    // flight around it fit; it is never below the floor, which `Config::validate` requires.
    // TH_INDEX_BLOB_CACHE_BYTES=0 disables the cache.
    let index_blob_cache_min_bytes = parse_env_usize("TH_INDEX_BLOB_CACHE_MIN_BYTES", 0)
        .unwrap_or(default_config.index_blob_cache_min_bytes);
    let index_blob_cache_bytes = if metric_conf.db_name.starts_with("perpetual") {
        parse_env_usize("TH_INDEX_BLOB_CACHE_BYTES", 0)
            .unwrap_or((2 * frag_size as usize).max(index_blob_cache_min_bytes))
    } else {
        0
    };
    let index_blob_cache_bytes = (index_blob_cache_bytes > 0).then_some(index_blob_cache_bytes);
    let mut config = Config {
        frag_size,
        // run snapshot every 8 Gb written to wal
        snapshot_written_bytes: parse_env_usize("TH_SNAPSHOT_WRITTEN_BYTES", 1)
            .unwrap_or(8 * 1024 * 1024 * 1024) as u64,
        // force unloading dirty index entries if behind 7.5 Gb of wal
        snapshot_unload_threshold: parse_env_usize("TH_SNAPSHOT_UNLOAD_THRESHOLD", 1)
            .unwrap_or(15 * 1024 * 1024 * 1024 / 2) as u64,
        unload_jitter_pct: 30,
        max_dirty_keys: default_max_dirty_keys(),
        max_maps,
        max_index_maps,
        commit_pool_size,
        num_flusher_threads,
        batch_codec,
        compressed_batch_cache_bytes,
        index_blob_cache_bytes,
        index_blob_cache_min_bytes,
        // A relocation run copies the live records below its target position before it deletes
        // the WAL prefix, so a run over the whole prunable range needs disk space for all of that
        // live data at once. TH_RELOCATION_MAX_RECLAIM_PCT limits how far one run advances to
        // that percent of the WAL. The pruner starts one run per epoch, so a limit below
        // 100 / (epochs retained) lets the WAL grow past the configured retention.
        relocation_max_reclaim_pct: parse_env_pct("TH_RELOCATION_MAX_RECLAIM_PCT").unwrap_or(100),
        ..default_config
    };

    if parse_env_bool("TH_AUTOSHARD").unwrap_or(false) {
        config.with_index_auto_sharding();
    }

    // The side WAL the `objects` records are promoted to; see `promote_objects`.
    if metric_conf.db_name.starts_with("perpetual") && promote_objects() {
        config.wal_generations = 2;
    }

    config
}

/// Whether the perpetual database keeps long-lived `objects` records in a second WAL
/// generation (`TH_PROMOTE_OBJECTS=true`). Relocation then moves the records that survive it
/// into a side WAL once, instead of copying them to the WAL tail again on every pass.
///
/// The setting cannot be switched off again once a relocation pass has promoted records: the
/// database then no longer opens with a single WAL generation.
pub fn promote_objects() -> bool {
    parse_env_bool("TH_PROMOTE_OBJECTS").unwrap_or(false)
}

#[cfg(not(debug_assertions))]
pub fn default_mutex_count() -> usize {
    parse_env_usize("TH_DEFAULT_MUTEX_COUNT", 1).unwrap_or(1024)
}

#[cfg(debug_assertions)]
pub fn default_mutex_count() -> usize {
    parse_env_usize("TH_DEFAULT_MUTEX_COUNT", 1).unwrap_or(16)
}

pub fn default_value_cache_size() -> usize {
    parse_env_usize("TH_DEFAULT_VALUE_CACHE_SIZE", 1).unwrap_or(1000)
}

pub(crate) fn apply_range_bounds(
    iterator: &mut DbIterator,
    lower_bound: Option<Vec<u8>>,
    upper_bound: Option<Vec<u8>>,
    prefix: &Option<Vec<u8>>,
) {
    // Bounds come from `be_fix_int_ser(K)` which still includes the typed-store
    // length prefix. Tidehunter stores keys with the prefix stripped, so the
    // bounds must be stripped to match — same transform every other key path uses.
    if let Some(lower_bound) = lower_bound {
        iterator.set_lower_bound(transform_th_key(&lower_bound, prefix));
    }
    if let Some(upper_bound) = upper_bound {
        iterator.set_upper_bound(transform_th_key(&upper_bound, prefix));
    }
}

pub(crate) fn transform_th_iterator<'a, K, V>(
    iterator: impl Iterator<
        Item = Result<
            (tidehunter::minibytes::Bytes, tidehunter::minibytes::Bytes),
            tidehunter::db::DbError,
        >,
    > + 'a,
    prefix: &'a Option<Vec<u8>>,
    timer: HistogramTimer,
) -> impl Iterator<Item = Result<(K, V), TypedStoreError>> + 'a
where
    K: DeserializeOwned,
    V: DeserializeOwned,
{
    let config = bincode::DefaultOptions::new()
        .with_big_endian()
        .with_fixint_encoding();
    iterator.map(move |item| {
        item.map_err(|e| TypedStoreError::RocksDBError(format!("tidehunter error {:?}", e)))
            .and_then(|(raw_key, raw_value)| {
                let _timer = &timer;
                let key = match prefix {
                    Some(prefix) => {
                        let mut buffer = Vec::with_capacity(raw_key.len() + prefix.len());
                        buffer.extend_from_slice(prefix);
                        buffer.extend_from_slice(&raw_key);
                        config.deserialize(&buffer)
                    }
                    None => config.deserialize(&raw_key),
                };
                let value = bcs::from_bytes(&raw_value);
                match (key, value) {
                    (Ok(k), Ok(v)) => Ok((k, v)),
                    (Err(e), _) => Err(TypedStoreError::SerializationError(e.to_string())),
                    (_, Err(e)) => Err(TypedStoreError::SerializationError(e.to_string())),
                }
            })
    })
}

pub(crate) fn transform_th_key(key: &[u8], prefix: &Option<Vec<u8>>) -> Vec<u8> {
    match prefix {
        Some(prefix) => key[prefix.len()..].to_vec(),
        None => key.to_vec(),
    }
}

pub(crate) fn typed_store_error_from_th_error(err: tidehunter::db::DbError) -> TypedStoreError {
    TypedStoreError::RocksDBError(format!("tidehunter error: {:?}", err))
}

impl ThConfig {
    pub fn new(key_size: usize, mutexes: usize, key_type: KeyType) -> Self {
        Self {
            key_indexing: KeyIndexing::fixed(key_size),
            mutexes,
            key_type,
            config: KeySpaceConfig::default(),
            prefix: None,
        }
    }
    pub fn new_with_indexing(key_indexing: KeyIndexing, mutexes: usize, key_type: KeyType) -> Self {
        Self {
            key_indexing,
            mutexes,
            key_type,
            config: KeySpaceConfig::default(),
            prefix: None,
        }
    }

    pub fn new_with_config_indexing(
        key_indexing: KeyIndexing,
        mutexes: usize,
        key_type: KeyType,
        config: KeySpaceConfig,
    ) -> Self {
        Self {
            key_indexing,
            mutexes,
            key_type,
            config,
            prefix: None,
        }
    }

    pub fn new_with_config(
        key_size: usize,
        mutexes: usize,
        key_type: KeyType,
        config: KeySpaceConfig,
    ) -> Self {
        Self::new_with_config_indexing(KeyIndexing::fixed(key_size), mutexes, key_type, config)
    }

    pub fn new_with_rm_prefix(
        key_size: usize,
        mutexes: usize,
        key_type: KeyType,
        config: KeySpaceConfig,
        prefix: Vec<u8>,
    ) -> Self {
        Self::new_with_rm_prefix_indexing(
            KeyIndexing::fixed(key_size),
            mutexes,
            key_type,
            config,
            prefix,
        )
    }

    pub fn new_with_rm_prefix_indexing(
        key_indexing: KeyIndexing,
        mutexes: usize,
        key_type: KeyType,
        config: KeySpaceConfig,
        prefix: Vec<u8>,
    ) -> Self {
        Self {
            key_indexing,
            mutexes,
            key_type,
            config,
            prefix: Some(prefix),
        }
    }

    pub fn with_config(mut self, config: KeySpaceConfig) -> Self {
        self.config = config;
        self
    }
}

pub fn default_cells_per_mutex() -> usize {
    1
}

#[cfg(test)]
mod tests {
    use super::parse_pct;

    #[test]
    fn parse_pct_accepts_range_bounds() {
        assert_eq!(parse_pct("TEST_PCT", "1"), 1);
        assert_eq!(parse_pct("TEST_PCT", "10"), 10);
        assert_eq!(parse_pct("TEST_PCT", "100"), 100);
    }

    #[test]
    #[should_panic(expected = "TEST_PCT must be between 1 and 100")]
    fn parse_pct_rejects_zero() {
        parse_pct("TEST_PCT", "0");
    }

    #[test]
    #[should_panic(expected = "TEST_PCT must be between 1 and 100")]
    fn parse_pct_rejects_above_100() {
        parse_pct("TEST_PCT", "101");
    }

    #[test]
    #[should_panic(expected = "Failed to parse TEST_PCT")]
    fn parse_pct_rejects_non_numeric() {
        parse_pct("TEST_PCT", "ten");
    }
}
