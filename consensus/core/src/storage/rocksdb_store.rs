// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, VecDeque},
    ops::Bound::{Excluded, Included},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use consensus_config::AuthorityIndex;
use consensus_types::block::{BlockDigest, BlockRef, Round, TransactionIndex};
use mysten_common::ZipDebugEqIteratorExt;
use sui_macros::fail_point;
#[cfg(not(tidehunter))]
use typed_store::rocks::{DBMapTableConfigMap, default_db_options};
use typed_store::{
    DBMapUtils, Map as _,
    metrics::SamplingInterval,
    rocks::{DBMap, MetricConf},
};

use super::{CommitInfo, Store, WriteBatch};
use crate::{
    block::{BlockAPI as _, SignedBlock, VerifiedBlock},
    block_witness::BlockWitness,
    commit::{CommitAPI as _, CommitDigest, CommitIndex, CommitRange, CommitRef, TrustedCommit},
    error::{ConsensusError, ConsensusResult},
};

/// Persistent storage with RocksDB.
pub struct RocksDBStore {
    tables: ConsensusTables,
    /// Whether `block_witnesses` may hold entries. It is false in epochs without block witnesses,
    /// so reads skip the witness lookup.
    has_witnesses: AtomicBool,
}

#[derive(DBMapUtils)]
#[cfg_attr(tidehunter, tidehunter)]
struct ConsensusTables {
    /// Stores SignedBlock by refs.
    blocks: DBMap<(Round, AuthorityIndex, BlockDigest), Bytes>,
    /// Stores the verified post-quantum witnesses of blocks, by block refs. A block without a
    /// witness has no entry.
    block_witnesses: DBMap<(Round, AuthorityIndex, BlockDigest), Bytes>,
    /// A secondary index that orders refs first by authors.
    #[rename = "digests"]
    digests_by_authorities: DBMap<(AuthorityIndex, Round, BlockDigest), ()>,
    /// Maps commit index to Commit.
    commits: DBMap<(CommitIndex, CommitDigest), Bytes>,
    /// Maps commit index to commit digest. The commit tree is rebuilt from it at startup, which
    /// reads 36 bytes per commit instead of the whole commit.
    commit_digests: DBMap<CommitIndex, CommitDigest>,
    /// Collects votes on commits.
    /// TODO: batch multiple votes into a single row.
    commit_votes: DBMap<(CommitIndex, CommitDigest, BlockRef), ()>,
    /// Stores info related to Commit that helps recovery.
    commit_info: DBMap<(CommitIndex, CommitDigest), CommitInfo>,
    /// Maps finalized commits to the transactions rejected in the commit.
    finalized_commits:
        DBMap<(CommitIndex, CommitDigest), BTreeMap<BlockRef, Vec<TransactionIndex>>>,
}

impl RocksDBStore {
    const BLOCKS_CF: &'static str = "blocks";
    const BLOCK_WITNESSES_CF: &'static str = "block_witnesses";
    const DIGESTS_BY_AUTHORITIES_CF: &'static str = "digests";
    const COMMITS_CF: &'static str = "commits";
    const COMMIT_DIGESTS_CF: &'static str = "commit_digests";
    const COMMIT_VOTES_CF: &'static str = "commit_votes";
    const COMMIT_INFO_CF: &'static str = "commit_info";
    const FINALIZED_COMMITS_CF: &'static str = "finalized_commits";

    /// Creates a new instance of RocksDB storage.
    #[cfg(not(tidehunter))]
    pub fn new(path: &str) -> Self {
        // Consensus data has high write throughput (all transactions) and is rarely read
        // (only during recovery and when helping peers catch up).
        let db_options =
            default_db_options().optimize_db_for_write_throughput(2, /* unlimited */ true);
        let mut metrics_conf = MetricConf::new("consensus");
        metrics_conf.read_sample_interval = SamplingInterval::new(Duration::from_secs(60), 0);
        let cf_options = default_db_options().optimize_for_no_deletion();
        let column_family_options = DBMapTableConfigMap::new(BTreeMap::from([
            (
                Self::BLOCKS_CF.to_string(),
                cf_options
                    .clone()
                    // Using larger block is ok since there is not much point reads on the cf.
                    .set_block_options(512, 128 << 10),
            ),
            // Witnesses are deleted below the witness floor, and FIFO compaction would keep the
            // deleted values and their tombstones until the epoch's store is dropped.
            (
                Self::BLOCK_WITNESSES_CF.to_string(),
                default_db_options().optimize_for_write_throughput(),
            ),
            (
                Self::DIGESTS_BY_AUTHORITIES_CF.to_string(),
                cf_options.clone(),
            ),
            (Self::COMMITS_CF.to_string(), cf_options.clone()),
            (Self::COMMIT_DIGESTS_CF.to_string(), cf_options.clone()),
            (Self::COMMIT_VOTES_CF.to_string(), cf_options.clone()),
            (Self::COMMIT_INFO_CF.to_string(), cf_options.clone()),
            (Self::FINALIZED_COMMITS_CF.to_string(), cf_options.clone()),
        ]));
        Self::with_tables(ConsensusTables::open_tables_read_write(
            path.into(),
            metrics_conf,
            Some(db_options.options),
            Some(column_family_options),
        ))
    }

    #[cfg(tidehunter)]
    pub fn new(path: &str) -> Self {
        tracing::warn!("Consensus store using tidehunter");
        use typed_store::tidehunter_util::{
            KeyIndexing, KeySpaceConfig, KeyType, ThConfig, default_mutex_count,
        };
        let mutexes = default_mutex_count();
        let index_digest_key = KeyIndexing::key_reduction(36, 0..12);
        let index_index_digest_key = KeyIndexing::key_reduction(40, 0..24);
        let commit_vote_key = KeyIndexing::key_reduction(76, 0..60);
        let u32_prefix = KeyType::from_prefix_bits(3 * 8);
        let u64_prefix = KeyType::from_prefix_bits(6 * 8);
        let configs = vec![
            (
                Self::BLOCKS_CF.to_string(),
                ThConfig::new_with_config_indexing(
                    index_index_digest_key.clone(),
                    mutexes,
                    u32_prefix,
                    KeySpaceConfig::new(),
                ),
            ),
            (
                Self::BLOCK_WITNESSES_CF.to_string(),
                ThConfig::new_with_config_indexing(
                    index_index_digest_key.clone(),
                    mutexes,
                    u32_prefix,
                    KeySpaceConfig::new(),
                ),
            ),
            (
                Self::DIGESTS_BY_AUTHORITIES_CF.to_string(),
                ThConfig::new_with_config_indexing(
                    index_index_digest_key.clone(),
                    mutexes,
                    u64_prefix,
                    KeySpaceConfig::new(),
                ),
            ),
            (
                Self::COMMITS_CF.to_string(),
                ThConfig::new_with_indexing(index_digest_key.clone(), mutexes, u32_prefix),
            ),
            (
                Self::COMMIT_DIGESTS_CF.to_string(),
                ThConfig::new(4, mutexes, u32_prefix),
            ),
            (
                Self::COMMIT_VOTES_CF.to_string(),
                ThConfig::new_with_config_indexing(
                    commit_vote_key,
                    mutexes,
                    u32_prefix,
                    KeySpaceConfig::new(),
                ),
            ),
            (
                Self::COMMIT_INFO_CF.to_string(),
                ThConfig::new_with_indexing(index_digest_key.clone(), mutexes, u32_prefix),
            ),
            (
                Self::FINALIZED_COMMITS_CF.to_string(),
                ThConfig::new_with_indexing(index_digest_key.clone(), mutexes, u32_prefix),
            ),
        ];
        Self::with_tables(ConsensusTables::open_tables_read_write(
            path.into(),
            MetricConf::new("consensus")
                .with_sampling(SamplingInterval::new(Duration::from_secs(60), 0))
                .with_th_batch_compression(),
            configs.into_iter().collect(),
        ))
    }

    fn with_tables(tables: ConsensusTables) -> Self {
        let has_witnesses = !tables.block_witnesses.is_empty();
        Self {
            tables,
            has_witnesses: AtomicBool::new(has_witnesses),
        }
    }
}

impl Store for RocksDBStore {
    fn write(&self, write_batch: WriteBatch) -> ConsensusResult<()> {
        fail_point!("consensus-store-before-write");

        let mut batch = self.tables.blocks.batch();
        for block in write_batch.blocks {
            let block_ref = block.reference();
            batch
                .insert_batch(
                    &self.tables.blocks,
                    [(
                        (block_ref.round, block_ref.author, block_ref.digest),
                        block.serialized(),
                    )],
                )
                .map_err(ConsensusError::RocksDBFailure)?;
            if let Some(witness) = block.witness() {
                self.has_witnesses.store(true, Ordering::Relaxed);
                batch
                    .insert_batch(
                        &self.tables.block_witnesses,
                        [(
                            (block_ref.round, block_ref.author, block_ref.digest),
                            witness.serialized(),
                        )],
                    )
                    .map_err(ConsensusError::RocksDBFailure)?;
            }
            batch
                .insert_batch(
                    &self.tables.digests_by_authorities,
                    [((block_ref.author, block_ref.round, block_ref.digest), ())],
                )
                .map_err(ConsensusError::RocksDBFailure)?;
            for vote in block.commit_votes() {
                batch
                    .insert_batch(
                        &self.tables.commit_votes,
                        [((vote.index, vote.digest, block_ref), ())],
                    )
                    .map_err(ConsensusError::RocksDBFailure)?;
            }
        }

        for commit in write_batch.commits {
            batch
                .insert_batch(
                    &self.tables.commits,
                    [((commit.index(), commit.digest()), commit.serialized())],
                )
                .map_err(ConsensusError::RocksDBFailure)?;
            batch
                .insert_batch(
                    &self.tables.commit_digests,
                    [(commit.index(), commit.digest())],
                )
                .map_err(ConsensusError::RocksDBFailure)?;
        }

        for (commit_ref, commit_info) in write_batch.commit_info {
            batch
                .insert_batch(
                    &self.tables.commit_info,
                    [((commit_ref.index, commit_ref.digest), commit_info)],
                )
                .map_err(ConsensusError::RocksDBFailure)?;
        }

        for (commit_ref, rejected_transactions) in write_batch.finalized_commits {
            batch
                .insert_batch(
                    &self.tables.finalized_commits,
                    [((commit_ref.index, commit_ref.digest), rejected_transactions)],
                )
                .map_err(ConsensusError::RocksDBFailure)?;
        }

        batch.write()?;
        fail_point!("consensus-store-after-write");
        Ok(())
    }

    fn read_blocks(&self, refs: &[BlockRef]) -> ConsensusResult<Vec<Option<VerifiedBlock>>> {
        let keys = refs
            .iter()
            .map(|r| (r.round, r.author, r.digest))
            .collect::<Vec<_>>();
        let serialized = self.tables.blocks.multi_get(keys.iter())?;
        let witnesses = if self.has_witnesses.load(Ordering::Relaxed) {
            self.tables.block_witnesses.multi_get(keys.iter())?
        } else {
            vec![None; keys.len()]
        };
        let mut blocks = vec![];
        for ((key, serialized), witness) in
            refs.iter().zip_debug_eq(serialized).zip_debug_eq(witnesses)
        {
            if let Some(serialized) = serialized {
                let signed_block: SignedBlock =
                    bcs::from_bytes(&serialized).map_err(ConsensusError::MalformedBlock)?;
                // Only accepted blocks should have been written to storage.
                let mut block = VerifiedBlock::new_verified(signed_block, serialized);
                // Makes sure block data is not corrupted, by comparing digests.
                assert_eq!(*key, block.reference());
                // Only verified witnesses are written to storage.
                if let Some(witness) = witness {
                    let witness = BlockWitness::from_bytes(witness).map_err(|e| {
                        ConsensusError::MalformedBlockWitness(format!("{key}: {e:?}"))
                    })?;
                    block = block.with_witness(Arc::new(witness));
                }
                blocks.push(Some(block));
            } else {
                blocks.push(None);
            }
        }
        Ok(blocks)
    }

    fn contains_blocks(&self, refs: &[BlockRef]) -> ConsensusResult<Vec<bool>> {
        let refs = refs
            .iter()
            .map(|r| (r.round, r.author, r.digest))
            .collect::<Vec<_>>();
        let exist = self.tables.blocks.multi_contains_keys(refs)?;
        Ok(exist)
    }

    fn scan_blocks_by_author(
        &self,
        author: AuthorityIndex,
        start_round: Round,
    ) -> ConsensusResult<Vec<VerifiedBlock>> {
        self.scan_blocks_by_author_in_range(author, start_round, Round::MAX, usize::MAX)
    }

    fn scan_blocks_by_author_in_range(
        &self,
        author: AuthorityIndex,
        start_round: Round,
        end_round: Round,
        limit: usize,
    ) -> ConsensusResult<Vec<VerifiedBlock>> {
        let mut refs = vec![];
        for kv in self.tables.digests_by_authorities.safe_range_iter((
            Included((author, start_round, BlockDigest::MIN)),
            Excluded((author, end_round, BlockDigest::MIN)),
        )) {
            let ((author, round, digest), _) = kv?;
            refs.push(BlockRef::new(round, author, digest));
            if refs.len() >= limit {
                break;
            }
        }
        let results = self.read_blocks(refs.as_slice())?;
        let mut blocks = Vec::with_capacity(refs.len());
        for (r, block) in refs.into_iter().zip_debug_eq(results) {
            blocks.push(
                block.unwrap_or_else(|| panic!("Storage inconsistency: block {:?} not found!", r)),
            );
        }
        Ok(blocks)
    }

    // The method returns the last `num_of_rounds` rounds blocks by author in round ascending order.
    // When a `before_round` is defined then the blocks of round `<=before_round` are returned. If not
    // then the max value for round will be used as cut off.
    fn scan_last_blocks_by_author(
        &self,
        author: AuthorityIndex,
        num_of_rounds: u64,
        before_round: Option<Round>,
    ) -> ConsensusResult<Vec<VerifiedBlock>> {
        let before_round = before_round.unwrap_or(Round::MAX);
        let mut refs = VecDeque::new();
        for kv in self
            .tables
            .digests_by_authorities
            .reversed_safe_iter_with_bounds(
                Some((author, Round::MIN, BlockDigest::MIN)),
                Some((author, before_round, BlockDigest::MAX)),
            )?
            .take(num_of_rounds as usize)
        {
            let ((author, round, digest), _) = kv?;
            refs.push_front(BlockRef::new(round, author, digest));
        }
        let refs_slice = refs.make_contiguous();
        let results = self.read_blocks(refs_slice)?;
        let mut blocks = vec![];
        for (r, block) in refs.into_iter().zip_debug_eq(results) {
            blocks.push(
                block.unwrap_or_else(|| panic!("Storage inconsistency: block {:?} not found!", r)),
            );
        }
        Ok(blocks)
    }

    fn delete_block_witnesses(&self, refs: &[BlockRef]) -> ConsensusResult<()> {
        // Keys are deleted one by one: Tidehunter does not support range deletes.
        let mut batch = self.tables.block_witnesses.batch();
        batch
            .delete_batch(
                &self.tables.block_witnesses,
                refs.iter().map(|r| (r.round, r.author, r.digest)),
            )
            .map_err(ConsensusError::RocksDBFailure)?;
        batch.write().map_err(ConsensusError::RocksDBFailure)?;
        Ok(())
    }

    fn read_last_commit(&self) -> ConsensusResult<Option<TrustedCommit>> {
        let Some(result) = self
            .tables
            .commits
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
        else {
            return Ok(None);
        };
        let ((_index, digest), serialized) = result?;
        let commit = TrustedCommit::new_trusted(
            bcs::from_bytes(&serialized).map_err(ConsensusError::MalformedCommit)?,
            serialized,
        );
        assert_eq!(commit.digest(), digest);
        Ok(Some(commit))
    }

    fn scan_commits(&self, range: CommitRange) -> ConsensusResult<Vec<TrustedCommit>> {
        let mut commits = vec![];
        for result in self.tables.commits.safe_range_iter((
            Included((range.start(), CommitDigest::MIN)),
            Included((range.end(), CommitDigest::MAX)),
        )) {
            let ((_index, digest), serialized) = result?;
            let commit = TrustedCommit::new_trusted(
                bcs::from_bytes(&serialized).map_err(ConsensusError::MalformedCommit)?,
                serialized,
            );
            assert_eq!(commit.digest(), digest);
            commits.push(commit);
        }
        Ok(commits)
    }

    fn scan_commit_refs(&self, range: CommitRange) -> ConsensusResult<Vec<CommitRef>> {
        let mut refs = vec![];
        for result in self
            .tables
            .commit_digests
            .safe_range_iter(range.start()..=range.end())
        {
            let (index, digest) = result?;
            refs.push(CommitRef::new(index, digest));
        }
        Ok(refs)
    }

    fn read_commit_votes(&self, commit_index: CommitIndex) -> ConsensusResult<Vec<BlockRef>> {
        let mut votes = Vec::new();
        for vote in self.tables.commit_votes.safe_range_iter((
            Included((commit_index, CommitDigest::MIN, BlockRef::MIN)),
            Included((commit_index, CommitDigest::MAX, BlockRef::MAX)),
        )) {
            let ((_, _, block_ref), _) = vote?;
            votes.push(block_ref);
        }
        Ok(votes)
    }

    fn read_last_commit_info(&self) -> ConsensusResult<Option<(CommitRef, CommitInfo)>> {
        let Some(result) = self
            .tables
            .commit_info
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
        else {
            return Ok(None);
        };
        let (key, commit_info) = result.map_err(ConsensusError::RocksDBFailure)?;
        Ok(Some((CommitRef::new(key.0, key.1), commit_info)))
    }

    fn read_last_finalized_commit(&self) -> ConsensusResult<Option<CommitRef>> {
        let Some(result) = self
            .tables
            .finalized_commits
            .reversed_safe_iter_with_bounds(None, None)?
            .next()
        else {
            return Ok(None);
        };
        let ((index, digest), _) = result.map_err(ConsensusError::RocksDBFailure)?;
        Ok(Some(CommitRef::new(index, digest)))
    }

    fn read_rejected_transactions(
        &self,
        commit_ref: CommitRef,
    ) -> ConsensusResult<Option<BTreeMap<BlockRef, Vec<TransactionIndex>>>> {
        let result = self
            .tables
            .finalized_commits
            .get(&(commit_ref.index, commit_ref.digest))?;
        Ok(result)
    }
}
