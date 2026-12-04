// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared test fixture for commit-related tests.
//! Used by both commit_finalizer.rs tests and randomized_tests.rs.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound::Included;
use std::sync::Arc;

use consensus_config::{AuthorityIndex, MultiLeaderConfig, Stake};
use consensus_types::block::{BlockDigest, BlockRef};
use consensus_types::block::{Round, TransactionIndex};
use mysten_metrics::monitored_mpsc::unbounded_channel;
use parking_lot::RwLock;
use rand::prelude::SliceRandom;
use rand::{Rng, rngs::StdRng};

use crate::Transaction;
use crate::block::{BlockTransactionVotes, TestBlock, genesis_blocks};
use crate::{
    block::{BlockAPI, VerifiedBlock},
    block_manager::BlockManager,
    block_verifier::NoopBlockVerifier,
    commit::{CommittedSubDag, DecidedLeader},
    commit_finalizer::CommitFinalizer,
    context::Context,
    dag_state::DagState,
    flex_committer::FlexCommitter,
    leader_schedule::{LeaderSchedule, LeaderSwapTable},
    leader_schedule_v3::LeaderScheduleV3,
    linearizer::Linearizer,
    storage::mem_store::MemStore,
    transaction_vote_tracker::TransactionVoteTracker,
    universal_committer::{
        UniversalCommitter, universal_committer_builder::UniversalCommitterBuilder,
    },
};

/// A test fixture that provides all the components needed for testing commit processing,
/// similar to the actual logic in Core::try_commit() and CommitFinalizer::run().
pub struct CommitTestFixture {
    pub context: Arc<Context>,
    pub linearizer: Linearizer,
    pub transaction_vote_tracker: TransactionVoteTracker,
    pub commit_finalizer: CommitFinalizer,

    dag_state: Arc<RwLock<DagState>>,
    block_manager: BlockManager,
    committer: UniversalCommitter,
    /// Set when the context has multi-leader commits. Commits are then built by FlexCommitter
    /// from the leaders LeaderScheduleV3 allows, similar to Core::try_commit_v3().
    multi_leader: Option<(FlexCommitter, LeaderScheduleV3)>,
}

impl CommitTestFixture {
    /// Creates a new CommitTestFixture from a context.
    pub fn new(context: Arc<Context>) -> Self {
        let leader_schedule = Arc::new(LeaderSchedule::new(
            context.clone(),
            LeaderSwapTable::default(),
        ));
        let dag_state = Arc::new(RwLock::new(DagState::new(
            context.clone(),
            Arc::new(MemStore::new()),
        )));

        // Create committer with pipelining and only 1 leader per leader round
        let committer =
            UniversalCommitterBuilder::new(context.clone(), leader_schedule, dag_state.clone())
                .with_pipeline(true)
                .build();

        let multi_leader = context.protocol_config.multi_leader_commits().then(|| {
            (
                FlexCommitter::new(context.clone(), dag_state.clone()),
                LeaderScheduleV3::new(context.clone(), vec![0; context.committee.size()]),
            )
        });

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());

        let linearizer = Linearizer::new(context.clone(), dag_state.clone());
        let transaction_vote_tracker = TransactionVoteTracker::new(
            context.clone(),
            Arc::new(NoopBlockVerifier {}),
            dag_state.clone(),
        );
        let (commit_sender, _commit_receiver) = unbounded_channel("consensus_commit_output");
        let commit_finalizer = CommitFinalizer::new(
            context.clone(),
            dag_state.clone(),
            transaction_vote_tracker.clone(),
            commit_sender,
        );

        Self {
            context,
            linearizer,
            transaction_vote_tracker,
            commit_finalizer,
            dag_state,
            block_manager,
            committer,
            multi_leader,
        }
    }

    /// Creates a new CommitTestFixture with more options.
    pub fn with_options(
        num_authorities: usize,
        authority_index: u32,
        gc_depth: Option<u32>,
    ) -> Self {
        Self::new(Self::context_with_options(
            num_authorities,
            authority_index,
            gc_depth,
        ))
    }

    pub fn context_with_options(
        num_authorities: usize,
        authority_index: u32,
        gc_depth: Option<u32>,
    ) -> Arc<Context> {
        let (mut context, _keys) = Context::new_for_test(num_authorities);
        if let Some(gc_depth) = gc_depth {
            context.protocol_config.set_gc_depth_for_testing(gc_depth);
        }
        // Skipping equivocation validation is necessary when testing with equivocators.
        // Also it is ok when only testing the commit code path.
        context.parameters.internal.skip_equivocation_validation = true;
        Arc::new(context.with_authority_index(AuthorityIndex::new_for_test(authority_index)))
    }

    /// Same as `context_with_options()`, with multi-leader commits on the v2 fault model.
    /// The leader schedule is recomputed every `leader_schedule_update_interval` commits.
    pub fn multi_leader_context_with_options(
        num_authorities: usize,
        authority_index: u32,
        gc_depth: Option<u32>,
        multi_leader: MultiLeaderConfig,
        leader_schedule_update_interval: u32,
    ) -> Arc<Context> {
        let (mut context, _keys) = Context::new_for_test(num_authorities);
        if let Some(gc_depth) = gc_depth {
            context.protocol_config.set_gc_depth_for_testing(gc_depth);
        }
        context
            .protocol_config
            .set_multi_leader_for_testing(Some(multi_leader));
        context
            .protocol_config
            .set_leader_schedule_update_interval_for_testing(leader_schedule_update_interval);
        context.parameters.internal.skip_equivocation_validation = true;
        Arc::new(context.with_authority_index(AuthorityIndex::new_for_test(authority_index)))
    }

    // Adds the blocks to the transaction vote tracker and then tries to accept them via BlockManager.
    /// This registers the blocks for reject vote tracking (with no reject votes).
    pub fn try_accept_blocks(&mut self, blocks: Vec<VerifiedBlock>) {
        self.transaction_vote_tracker
            .add_voted_blocks(blocks.iter().map(|b| (b.clone(), vec![])).collect());
        self.block_manager.try_accept_blocks(blocks);
    }

    /// Adds blocks to the transaction vote tracker and dag state.
    /// This registers the blocks for reject vote tracking (with no reject votes).
    pub fn add_blocks(&self, blocks: Vec<VerifiedBlock>) {
        let blocks_and_votes = blocks.iter().map(|b| (b.clone(), vec![])).collect();
        self.transaction_vote_tracker
            .add_voted_blocks(blocks_and_votes);
        self.dag_state.write().accept_blocks(blocks);
    }

    pub fn add_blocks_with_own_votes(
        &self,
        blocks_and_votes: Vec<(VerifiedBlock, Vec<TransactionIndex>)>,
    ) {
        let blocks = blocks_and_votes.iter().map(|(b, _)| b.clone()).collect();
        self.transaction_vote_tracker
            .add_voted_blocks(blocks_and_votes);
        self.dag_state.write().accept_blocks(blocks);
    }

    /// Checks if the block manager has no suspended blocks.
    #[cfg(test)]
    pub(crate) fn has_no_suspended_blocks(&self) -> bool {
        self.block_manager.is_empty()
    }

    /// Tries to decide leaders, process and finalize commits, returning finalized commits
    /// and the updated last_decided slot.
    pub async fn try_commit(
        &mut self,
        last_decided: crate::block::Slot,
    ) -> (Vec<CommittedSubDag>, crate::block::Slot) {
        let (finalized, last_decided, _) = self.try_commit_with_skip_count(last_decided).await;
        (finalized, last_decided)
    }

    /// Tries to decide leaders and returns the number of skipped leaders alongside
    /// finalized commits. This is useful for asserting Byzantine test scenarios.
    pub(crate) async fn try_commit_with_skip_count(
        &mut self,
        last_decided: crate::block::Slot,
    ) -> (Vec<CommittedSubDag>, crate::block::Slot, usize) {
        if self.multi_leader.is_some() {
            // FlexCommitter keeps its own position, and skipped slots produce no output.
            return (self.try_commit_multi_leader().await, last_decided, 0);
        }
        let sequence = self.committer.try_decide(last_decided);
        let new_last_decided = sequence
            .last()
            .map(|leader| leader.slot())
            .unwrap_or(last_decided);
        let skipped = sequence
            .iter()
            .filter(|leader| matches!(leader, DecidedLeader::Skip(_)))
            .count();
        let finalized = self.process_commits(sequence).await;
        (finalized, new_last_decided, skipped)
    }

    /// Builds every commit the DAG allows with multi-leader commits and processes them
    /// through the commit finalizer, similar to Core::try_commit_v3(), Core::post_commit()
    /// and CommitFinalizer::run().
    async fn try_commit_multi_leader(&mut self) -> Vec<CommittedSubDag> {
        let mut finalized_commits = vec![];
        loop {
            let (committer, leader_schedule) = self.multi_leader.as_mut().unwrap();
            let next_commit_leaders = leader_schedule.next_commit_leader_schedule();
            let Some((commit, subdag)) = committer.try_commit(next_commit_leaders) else {
                break;
            };
            if !self.context.protocol_config.enable_v3() {
                self.assert_leaders_have_certificates(&subdag);
            }
            self.dag_state.write().add_commit(commit);
            // The GC round may have advanced with the commit.
            self.block_manager
                .try_unsuspend_blocks_for_latest_gc_round();
            self.multi_leader
                .as_mut()
                .unwrap()
                .1
                .add_commit(subdag.clone());

            assert!(subdag.decided_with_local_blocks);
            let finalized = self.commit_finalizer.process_commit(subdag).await.unwrap();
            finalized_commits.extend(finalized);
        }
        finalized_commits
    }

    /// Checks what the v2 CommitFinalizer relies on when a commit has several leaders: each
    /// committed leader has a certificate in the local DAG, which is a block two rounds
    /// above the leader with a quorum of votes for it among its ancestors.
    ///
    /// The voters have the leader in their history, and so every block which the leader
    /// brings into the commit. Their votes on the transactions of these blocks are therefore
    /// cast already, and they are in the local DAG. This is why a transaction without any
    /// reject vote seen locally can be finalized as soon as the commit is decided.
    ///
    /// Must be called before the commit is added to DagState.
    fn assert_leaders_have_certificates(&self, subdag: &CommittedSubDag) {
        let dag_state = self.dag_state.read();
        let committee = &self.context.committee;
        let leader_round = subdag.leader.round;
        let voting_blocks = dag_state.get_uncommitted_blocks_at_round(leader_round + 1);
        let decision_blocks = dag_state.get_uncommitted_blocks_at_round(leader_round + 2);
        for leader in subdag.blocks.iter().filter(|b| b.round() == leader_round) {
            let votes: BTreeSet<BlockRef> = voting_blocks
                .iter()
                .filter(|block| block.ancestors().contains(&leader.reference()))
                .map(|block| block.reference())
                .collect();
            let has_certificate = decision_blocks.iter().any(|block| {
                let voters: BTreeSet<AuthorityIndex> = block
                    .ancestors()
                    .iter()
                    .filter(|ancestor| votes.contains(ancestor))
                    .map(|ancestor| ancestor.author)
                    .collect();
                let stake: Stake = voters.iter().map(|voter| committee.stake(*voter)).sum();
                committee.reached_quorum(stake)
            });
            assert!(
                has_certificate,
                "Committed leader {} has no certificate in the local DAG",
                leader.reference()
            );
        }
    }

    /// Process decided leaders through linearizer and commit finalizer,
    /// similar to Core::try_commit() and CommitFinalizer::run().
    ///
    /// This extracts leader blocks from DecidedLeader::Commit, creates CommittedSubDags
    /// via the linearizer, and processes them through the commit finalizer.
    pub(crate) async fn process_commits(
        &mut self,
        sequence: Vec<DecidedLeader>,
    ) -> Vec<CommittedSubDag> {
        // Extract leader blocks from DecidedLeader::Commit (skip Skip decisions)
        let leaders: Vec<VerifiedBlock> = sequence
            .into_iter()
            .filter_map(|d| match d {
                DecidedLeader::Commit(block, _) => Some(block),
                DecidedLeader::Skip(_) => None,
            })
            .collect();

        if leaders.is_empty() {
            return vec![];
        }

        // Use linearizer to create CommittedSubDag
        let committed_sub_dags = self.linearizer.handle_commit(leaders);

        // After handle_commit(), the GC round is updated. We need to unsuspend any blocks that were
        // suspended because of missing ancestors that are now GC'ed.
        self.block_manager
            .try_unsuspend_blocks_for_latest_gc_round();

        // Process through commit finalizer
        let mut finalized_commits = vec![];
        for mut subdag in committed_sub_dags {
            subdag.decided_with_local_blocks = true;
            let finalized = self.commit_finalizer.process_commit(subdag).await.unwrap();
            finalized_commits.extend(finalized);
        }

        finalized_commits
    }
}

/// Compare commit sequences across all runs, asserting they are identical.
/// Returns the shortest commit sequence for additional assertions if needed.
pub fn assert_commit_sequences_match(
    commit_sequences: Vec<Vec<CommittedSubDag>>,
) -> Vec<CommittedSubDag> {
    let (shortest_idx, shortest_sequence) = commit_sequences
        .iter()
        .enumerate()
        .min_by_key(|(_, seq)| seq.len())
        .expect("commit_sequences should not be empty");

    for (run, commit_sequence) in commit_sequences.iter().enumerate() {
        // Since INDIRECT_REJECT_DEPTH is 3, the maximum number of commits buffered in CommitFinalizer is 3.
        // And because of the direct finalization optimization, it might happen the last 3 commits are pending in
        // one run but all finalized in another.
        assert!(
            commit_sequence.len() <= shortest_sequence.len() + 3,
            "Commit sequence at run {run} is more than 3 commits longer than shortest (run {shortest_idx}): {} vs {}",
            commit_sequence.len(),
            shortest_sequence.len()
        );

        #[allow(clippy::disallowed_methods)]
        // Intentional zip: comparing prefix between sequences of varying lengths
        for (commit_index, (c1, c2)) in commit_sequence
            .iter()
            .zip(shortest_sequence.iter())
            .enumerate()
        {
            assert_eq!(
                c1.leader, c2.leader,
                "Leader mismatch at run {run} commit {commit_index}"
            );
            assert_eq!(
                c1.commit_ref, c2.commit_ref,
                "Commit sequence mismatch at run {run} commit {commit_index}"
            );
            assert_eq!(
                c1.rejected_transactions_by_block, c2.rejected_transactions_by_block,
                "Rejected transactions mismatch at run {run} commit {commit_index}"
            );
        }
    }

    let mut total_transactions = 0;
    let mut rejected_transactions = 0;
    let mut reject_votes = 0;
    let mut blocks = 4;
    for commit in shortest_sequence.iter() {
        total_transactions += commit
            .blocks
            .iter()
            .map(|block| block.transactions().len())
            .sum::<usize>();
        rejected_transactions += commit
            .rejected_transactions_by_block
            .values()
            .map(|transactions| transactions.len())
            .sum::<usize>();
        reject_votes += commit
            .blocks
            .iter()
            .map(|block| block.transaction_votes().len())
            .sum::<usize>();
        blocks += commit.blocks.len();
    }

    tracing::info!(
        "Finished comparing commit sequences. Commits: {}, Blocks: {}, Total transactions: {}, Rejected transactions: {}, Reject votes: {}",
        shortest_sequence.len(),
        blocks,
        total_transactions,
        rejected_transactions,
        reject_votes
    );

    shortest_sequence.clone()
}

// ---- RandomDag, RandomDagConfig and RandomDagIterator ----

/// Configuration for generating a randomized DAG.
pub struct RandomDagConfig {
    // Number of distinct authorities creating blocks.
    pub num_authorities: usize,
    // Number of rounds to generate.
    pub num_rounds: Round,
    // Number of transactions per block.
    pub num_transactions: u32,
    // Percentage chance of transactions to randomly reject.
    pub reject_percentage: u8,
    // Each element specifies the authority index, and the number of equivocators
    // that are acting under this authority.
    pub equivocators: Vec<(AuthorityIndex, u16)>,
}

/// A randomly generated DAG for testing commit patterns with reject votes.
pub struct RandomDag {
    context: Arc<Context>,
    pub blocks: Vec<VerifiedBlock>,
    num_rounds: Round,
}

impl RandomDag {
    /// Creates a new RandomDag with generated blocks containing transactions and reject votes.
    pub fn new(context: Arc<Context>, rng: &mut StdRng, config: RandomDagConfig) -> Self {
        let RandomDagConfig {
            num_authorities: _,
            num_rounds,
            num_transactions,
            reject_percentage,
            equivocators,
        } = config;

        let committee = &context.committee;
        let quorum_threshold = committee.quorum_threshold();
        let total_stake = committee.total_stake();

        // Create instance ID for each authority and equivocators.
        let mut instances: Vec<InstanceID> = committee.authorities().map(|(a, _)| (a, 0)).collect();
        for (authority, num_equivocators) in equivocators {
            for i in 1..=num_equivocators {
                instances.push((authority, i));
            }
        }

        let genesis_blocks = genesis_blocks(&context)
            .into_iter()
            .map(|b| (b.author(), b))
            .collect::<BTreeMap<AuthorityIndex, VerifiedBlock>>();
        let last_round_blocks: Vec<VerifiedBlock> = genesis_blocks.values().cloned().collect();

        // Store all blocks for lookup and range search.
        let mut all_blocks: BTreeMap<BlockRef, VerifiedBlock> = BTreeMap::new();
        // Initialize with genesis blocks.
        for block in &last_round_blocks {
            all_blocks.insert(block.reference(), block.clone());
        }

        // Track the latest block per instance. Equivocators start from the same genesis blocks per authority.
        let mut latest_blocks = instances
            .iter()
            .map(|&(a, i)| {
                let b = genesis_blocks.get(&a).unwrap();
                ((a, i), b.clone())
            })
            .collect::<BTreeMap<InstanceID, VerifiedBlock>>();

        // Track included blocks per instance (simulates link_causal_history).
        let mut included_refs = BTreeMap::<InstanceID, BTreeSet<BlockRef>>::new();

        for r in 1..=num_rounds {
            // Select random quorum-or-more stake to produce blocks this round.
            let target_stake = rng.gen_range(quorum_threshold..=total_stake);

            // Select random instances to produce blocks this round.
            // Equivocations are allowed when multiple instances from the same authority propose at
            // the same slot.
            let mut proposers = instances.clone();
            proposers.shuffle(rng);
            let mut selected_stake = 0;
            // Ensure stake across equivocations are counted only once.
            let mut selected_authorities = vec![false; committee.size()];
            let selected_proposers: Vec<_> = proposers
                .into_iter()
                .take_while(|instance| {
                    if selected_stake >= target_stake {
                        return false;
                    }
                    if !selected_authorities[instance.0.value()] {
                        selected_authorities[instance.0.value()] = true;
                        selected_stake += committee.stake(instance.0);
                    }
                    true
                })
                .collect();

            let mut current_round_blocks = Vec::new();
            for instance_id in selected_proposers {
                let block = build_block_for_instance(
                    &context,
                    &instances,
                    rng,
                    r,
                    instance_id,
                    num_transactions,
                    reject_percentage,
                    &all_blocks,
                    &mut latest_blocks,
                    &mut included_refs,
                );
                current_round_blocks.push((instance_id, block));
            }

            // Update state with current round blocks.
            for (instance_id, block) in current_round_blocks {
                all_blocks.insert(block.reference(), block.clone());
                latest_blocks.insert(instance_id, block);
            }
        }

        RandomDag {
            context,
            blocks: all_blocks.values().cloned().collect(),
            num_rounds,
        }
    }

    /// Creates a RandomDag from existing blocks.
    pub fn from_blocks(context: Arc<Context>, blocks: Vec<VerifiedBlock>) -> Self {
        let num_rounds = blocks.iter().map(|b| b.round()).max().unwrap_or(0);
        RandomDag {
            context,
            blocks,
            num_rounds,
        }
    }

    /// Creates an iterator yielding blocks in constrained random order.
    pub fn random_iter<'a>(
        &'a self,
        rng: &'a mut StdRng,
        max_step: Round,
    ) -> RandomDagIterator<'a> {
        RandomDagIterator::new(self, rng, max_step)
    }
}

// Identifies a consensus instance, by its authority index and another index to differentiate between equivocators.
type InstanceID = (AuthorityIndex, u16);

/// Builds a single block for the given consensus instance at the specified round.
fn build_block_for_instance(
    context: &Arc<Context>,
    instances: &[InstanceID],
    rng: &mut StdRng,
    round: Round,
    own_instance: InstanceID,
    num_transactions: u32,
    reject_percentage: u8,
    all_blocks: &BTreeMap<BlockRef, VerifiedBlock>,
    latest_blocks: &mut BTreeMap<InstanceID, VerifiedBlock>,
    included_refs: &mut BTreeMap<InstanceID, BTreeSet<BlockRef>>,
) -> VerifiedBlock {
    let committee = &context.committee;
    let quorum_threshold = committee.quorum_threshold();
    let own_authority = own_instance.0;

    // Select blocks from the previous round until quorum stake is reached.
    let prev_round = round - 1;
    let mut prev_round_blocks: Vec<_> = all_blocks
        .range((
            Included(BlockRef::new(
                prev_round,
                AuthorityIndex::MIN,
                BlockDigest::MIN,
            )),
            Included(BlockRef::new(
                prev_round,
                AuthorityIndex::MAX,
                BlockDigest::MAX,
            )),
        ))
        .map(|(_, b)| b)
        .cloned()
        .collect();
    prev_round_blocks.shuffle(rng);
    let mut parent_stake: Stake = 0;
    // Ensure only one block gets selected per authority, regardless of equivocations.
    let mut selected_authorities = vec![false; committee.size()];
    let quorum_parents: Vec<_> = prev_round_blocks
        .into_iter()
        .filter_map(|b| {
            if parent_stake >= quorum_threshold {
                return None;
            }
            if selected_authorities[b.author().value()] {
                return None;
            }
            selected_authorities[b.author().value()] = true;
            parent_stake += committee.stake(b.author());
            Some(b)
        })
        .collect();

    // Find so far unselected instances.
    let mut unselected_instances: Vec<_> = instances
        .iter()
        .filter(|(authority, _)| !selected_authorities[authority.value()])
        .cloned()
        .collect();

    // Randomly select extra blocks to link to among ancestors.
    unselected_instances.shuffle(rng);
    // Use min of two uniform samples to bias toward fewer additional ancestors
    // while maintaining non-zero probability for all counts.
    let extra_count = rng
        .gen_range(0..=unselected_instances.len())
        .min(rng.gen_range(0..=unselected_instances.len()));
    let additional_ancestor_blocks: Vec<_> = unselected_instances[0..extra_count]
        .iter()
        .filter_map(|&(authority, instance)| {
            if selected_authorities[authority.value()] {
                return None;
            }
            let block = latest_blocks.get(&(authority, instance))?;
            assert!(
                block.round() < round,
                "latest_blocks should only contain blocks from previous rounds"
            );
            selected_authorities[authority.value()] = true;
            Some(block.clone())
        })
        .collect();

    // Combine ancestors: quorum parents + extra ancestors from unselected authorities + own latest block if necessary.
    let mut ancestor_blocks = quorum_parents;
    ancestor_blocks.extend(additional_ancestor_blocks);
    if !ancestor_blocks.iter().any(|b| b.author() == own_authority) {
        ancestor_blocks.push(latest_blocks[&own_instance].clone());
    }
    let ancestors: Vec<_> = ancestor_blocks.iter().map(|b| b.reference()).collect();

    // Find newly connected blocks via BFS (similar to link_causal_history).
    let mut newly_connected = Vec::new();
    let mut queue = VecDeque::from_iter(ancestors.iter().copied());
    while let Some(block_ref) = queue.pop_front() {
        if block_ref.round == 0 {
            continue; // Skip genesis blocks.
        }
        if included_refs
            .entry(own_instance)
            .or_default()
            .contains(&block_ref)
        {
            continue; // Already included.
        }
        included_refs
            .entry(own_instance)
            .or_default()
            .insert(block_ref);
        newly_connected.push(block_ref);
        // Traverse ancestors.
        if let Some(block) = all_blocks.get(&block_ref) {
            queue.extend(block.ancestors().iter().cloned());
        }
    }

    // Generate random reject votes for newly connected blocks only.
    let votes: Vec<_> = newly_connected
        .iter()
        .filter(|_| reject_percentage > 0)
        .filter_map(|&block_ref| {
            let rejects: Vec<_> = (0..num_transactions)
                .filter(|_| rng.gen_range(0..100) < reject_percentage)
                .map(|idx| idx as TransactionIndex)
                .collect();
            (!rejects.is_empty()).then_some(BlockTransactionVotes { block_ref, rejects })
        })
        .collect();

    let transactions: Vec<_> = (0..num_transactions)
        .map(|_| Transaction::new(vec![1_u8; 16]))
        .collect();

    let timestamp = (round as u64) * 1000 + (own_authority.value() as u64) + rng.gen_range(0..100);

    VerifiedBlock::new_for_test(
        TestBlock::new(round, own_authority.value() as u32)
            .set_transactions(transactions)
            .set_transaction_votes(votes)
            .set_ancestors(ancestors)
            .set_timestamp_ms(timestamp)
            .build(),
    )
}

/// Per-round state for iteration.
#[derive(Clone, Default)]
struct RoundState {
    // Total stake of visited blocks in this round.
    visited_stake: Stake,
    // Authors with a block visited in this round. Equivocations only count once
    // toward the quorum stake that controls the delivery window.
    visited_authors: BTreeSet<AuthorityIndex>,
    // Indices of unvisited blocks in this round.
    unvisited: Vec<usize>,
}

/// Iterator yielding blocks in constrained random order. Selects from rounds
/// `completed_round + 1` to `quorum_round + max_step`, simulating arrival with delays.
pub struct RandomDagIterator<'a> {
    dag: &'a RandomDag,
    rng: &'a mut StdRng,
    quorum_threshold: Stake,
    max_step: Round,
    // Highest round where all prior rounds have quorum stake visited.
    quorum_round: Round,
    // Highest round where all prior rounds have all blocks visited.
    completed_round: Round,
    // State of each round.
    round_states: Vec<RoundState>,
    // Number of blocks remaining to visit.
    num_remaining: usize,
}

impl<'a> RandomDagIterator<'a> {
    fn new(dag: &'a RandomDag, rng: &'a mut StdRng, max_step: Round) -> Self {
        let num_rounds = dag.num_rounds as usize;
        let committee = &dag.context.committee;
        let quorum_threshold = committee.quorum_threshold();

        let mut round_states: Vec<RoundState> = vec![RoundState::default(); num_rounds + 1];

        for (idx, block) in dag.blocks.iter().enumerate() {
            let round = block.round() as usize;
            round_states[round].unvisited.push(idx);
        }

        let num_remaining = dag.blocks.len();

        Self {
            dag,
            rng,
            max_step,
            quorum_round: 0,
            completed_round: 0,
            quorum_threshold,
            round_states,
            num_remaining,
        }
    }
}

impl Iterator for RandomDagIterator<'_> {
    type Item = VerifiedBlock;

    /// The high level algorithm is to randomly select a block from unvisited blocks,
    /// up to quorum_round + max_step round.
    /// It is possible a sequence of blocks are suspended until their common ancestors
    /// gets selected and accepted.
    ///
    /// An alternative approach is to keep track of selected blocks, and only select blocks without
    /// missing dependencies. Even though block selection order is also randomized, this approach
    /// seems to have less test coverage, and was unable to expose errors when incorrect logic was
    /// introduced to CommitFinalizer.
    fn next(&mut self) -> Option<Self::Item> {
        if self.num_remaining == 0 {
            return None;
        }

        // Eligible rounds: from first unvisited to quorum_round + max_step.
        let min_round = self.completed_round as usize + 1;
        let max_round =
            ((self.quorum_round + self.max_step) as usize).min(self.round_states.len() - 1);
        let eligible_rounds = min_round..=max_round;

        let total_candidates: usize = eligible_rounds
            .clone()
            .map(|r| self.round_states[r].unvisited.len())
            .sum();

        if total_candidates == 0 {
            return None;
        }

        // Select random candidate by index across eligible rounds.
        let mut selection = self.rng.gen_range(0..total_candidates);
        let mut selected_round = 0;
        let mut selected_pos = 0;

        for r in eligible_rounds {
            let count = self.round_states[r].unvisited.len();
            if selection < count {
                selected_round = r;
                selected_pos = selection;
                break;
            }
            selection -= count;
        }

        // Get block index and remove from unvisited.
        let block_idx = self.round_states[selected_round]
            .unvisited
            .swap_remove(selected_pos);
        let block = self.dag.blocks[block_idx].clone();

        // Update visited stake for this round.
        let round_state = &mut self.round_states[selected_round];
        if round_state.visited_authors.insert(block.author()) {
            round_state.visited_stake += self.dag.context.committee.stake(block.author());
        }
        self.num_remaining -= 1;

        // Advance completed_round while next round has all blocks visited.
        while self
            .round_states
            .get(self.completed_round as usize + 1)
            .is_some_and(|s| s.unvisited.is_empty())
        {
            self.completed_round += 1;
        }

        // Advance quorum_round while next round has quorum stake visited.
        while self
            .round_states
            .get(self.quorum_round as usize + 1)
            .is_some_and(|s| s.visited_stake >= self.quorum_threshold)
        {
            self.quorum_round += 1;
        }

        Some(block)
    }
}
