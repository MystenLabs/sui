// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use consensus_config::{AuthorityIndex, Committee, Stake};
use consensus_types::block::{BlockRef, Round};
use itertools::Itertools as _;
use parking_lot::RwLock;

use crate::{
    BlockAPI, VerifiedBlock,
    base_committer::{BaseCommitter, BaseCommitterOptions},
    block::Slot,
    commit::{DEFAULT_WAVE_LENGTH, LeaderStatus},
    context::Context,
    dag_state::DagState,
    leader_schedule::{LeaderSchedule, LeaderSwapTable},
};

#[cfg(test)]
#[path = "tests/base_slot_decider_tests.rs"]
mod base_slot_decider_tests;

/// Number of blocks accepted in the rounds which the direct rule reads for one leader round.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirectRuleInputs {
    num_voting_blocks: usize,
    num_decision_blocks: usize,
}

/// Decides leader slots for `FlexCommitter` with the 3-round commit rule of Mysticeti v2,
/// which is safe with the v2 fault model (3f+1).
///
/// The rule is the one of `BaseCommitter`, which `UniversalCommitter` runs for single leader
/// commits. `BaseCommitter` decides one slot per call and scans two rounds of the DAG each
/// time, which costs too much with tens of leaders per round. So the rule is written a
/// second time here, to decide all the slots of a round in one pass over these rounds.
///
/// `BaseCommitter` stays the reference: with `cross_check` set, every answer is compared
/// with its answer for the same slot, and a difference panics.
pub(crate) struct BaseSlotDecider {
    context: Arc<Context>,
    dag_state: Arc<RwLock<DagState>>,
    /// One per pipeline stage, so that every round is the leader round of exactly one of
    /// them. Indexed by `leader round % DEFAULT_WAVE_LENGTH`.
    committers: Vec<BaseCommitter>,
    /// On in builds with debug assertions, which includes tests.
    cross_check: bool,
}

impl BaseSlotDecider {
    /// Minimum number of rounds between a leader and the anchor block which decides it
    /// indirectly. The anchor must be above the round of the leader's certificates.
    pub(crate) const INDIRECT_COMMIT_DEPTH: Round = DEFAULT_WAVE_LENGTH;

    pub(crate) fn new(context: Arc<Context>, dag_state: Arc<RwLock<DagState>>) -> Self {
        // FlexCommitter decides which authorities lead a round and passes the slots in.
        // BaseCommitter only reads its leader schedule in `elect_leader()`, which is never
        // called here.
        let unused_leader_schedule = Arc::new(LeaderSchedule::new(
            context.clone(),
            LeaderSwapTable::default(),
        ));
        let committers = (0..DEFAULT_WAVE_LENGTH)
            .map(|round_offset| {
                BaseCommitter::new(
                    context.clone(),
                    unused_leader_schedule.clone(),
                    dag_state.clone(),
                    BaseCommitterOptions {
                        wave_length: DEFAULT_WAVE_LENGTH,
                        leader_offset: 0,
                        round_offset,
                    },
                )
            })
            .collect();
        Self {
            context,
            dag_state,
            committers,
            cross_check: cfg!(debug_assertions),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_cross_check(&mut self, cross_check: bool) {
        self.cross_check = cross_check;
    }

    /// The direct rule reads the leader round and the two rounds above it. A vote or a blame
    /// is a block one round above the leader, and a certificate is a block two rounds above.
    /// A leader block which arrives later cannot have votes among the blocks already there,
    /// because a block is accepted after its ancestors. So for the slots of `leader_round`
    /// the rule gives the same answers until one of these two numbers grows.
    pub(crate) fn direct_rule_inputs(&self, leader_round: Round) -> DirectRuleInputs {
        let dag_state = self.dag_state.read();
        DirectRuleInputs {
            num_voting_blocks: dag_state.num_blocks_at_round(leader_round + 1),
            num_decision_blocks: dag_state.num_blocks_at_round(leader_round + 2),
        }
    }

    /// Applies the direct rule to `leader_slots`, which must all be in `leader_round`. A slot
    /// is skipped with a quorum of blames in the next round, and committed when one of its
    /// blocks has a quorum of certificates two rounds above.
    pub(crate) fn try_direct_decide_round(
        &self,
        leader_round: Round,
        leader_slots: &[Slot],
    ) -> Vec<LeaderStatus> {
        assert!(leader_slots.iter().all(|s| s.round == leader_round));
        let statuses = self.direct_decide_round(leader_round, leader_slots);
        if self.cross_check {
            for (slot, status) in leader_slots.iter().zip_eq(statuses.iter()) {
                let expected = self.reference_direct_decide(*slot);
                assert_eq!(
                    *status, expected,
                    "Direct decision for {slot} differs from BaseCommitter"
                );
            }
        }
        statuses
    }

    /// Applies the indirect rule to `leader_slots`, which must be in the same round. A slot
    /// is committed when the history of `anchor_block` contains a certificate for one of its
    /// blocks, and it is skipped otherwise. So no slot stays undecided.
    pub(crate) fn try_indirect_decide(
        &self,
        anchor_block: &VerifiedBlock,
        leader_slots: &[Slot],
    ) -> Vec<LeaderStatus> {
        assert!(!leader_slots.is_empty());
        let leader_round = leader_slots[0].round;
        assert!(leader_slots.iter().all(|s| s.round == leader_round));
        assert!(
            leader_round + Self::INDIRECT_COMMIT_DEPTH <= anchor_block.round(),
            "Anchor block {} is too close to leader round {}",
            anchor_block.reference(),
            leader_round,
        );

        let statuses = self.indirect_decide_round(anchor_block, leader_round, leader_slots);
        if self.cross_check {
            for (slot, status) in leader_slots.iter().zip_eq(statuses.iter()) {
                let expected = self.reference_indirect_decide(anchor_block, *slot);
                assert_eq!(
                    *status,
                    expected,
                    "Indirect decision for {slot} with anchor {} differs from BaseCommitter",
                    anchor_block.reference()
                );
            }
        }
        statuses
    }

    /// Whether a quorum of blocks exists two rounds above `leader_round`.
    ///
    /// A commit needs a quorum of certificates, which are blocks in that round. Before it
    /// exists the direct rule is not run at all, also for skips. A skip only needs the round
    /// above the leader, so it is found later than possible. This does not delay any commit:
    /// a round is committed when one of its leaders is, and an anchor block must be a
    /// committed leader too. Both need the same quorum.
    fn has_decision_round_quorum(dag_state: &DagState, leader_round: Round) -> bool {
        dag_state.threshold_clock_round() >= leader_round + DEFAULT_WAVE_LENGTH
    }

    fn direct_decide_round(&self, leader_round: Round, leader_slots: &[Slot]) -> Vec<LeaderStatus> {
        let dag_state = self.dag_state.read();
        if !Self::has_decision_round_quorum(&dag_state, leader_round) {
            return leader_slots
                .iter()
                .map(|slot| LeaderStatus::Undecided(*slot))
                .collect();
        }
        let committee = &self.context.committee;
        let voting_blocks = dag_state.get_uncommitted_blocks_at_round(leader_round + 1);
        let decision_blocks = dag_state.get_uncommitted_blocks_at_round(leader_round + 2);

        // A voting block blames a leader when none of its ancestors is from that authority.
        let mut blames = StakeCounter::new(leader_slots.len(), committee.size());
        let mut linked_authorities = vec![false; committee.size()];
        for voting_block in &voting_blocks {
            linked_authorities.fill(false);
            for ancestor in voting_block.ancestors() {
                linked_authorities[ancestor.author.value()] = true;
            }
            for (slot_index, slot) in leader_slots.iter().enumerate() {
                if !linked_authorities[slot.authority.value()] {
                    blames.add(slot_index, voting_block.author(), committee);
                }
            }
        }
        // A slot with a quorum of blames is skipped without looking at certificates.
        let skipped: Vec<bool> = (0..leader_slots.len())
            .map(|slot_index| blames.reached_quorum(slot_index, committee))
            .collect();

        // A leader block is committed when a quorum of decision blocks are certificates for
        // it. Like BaseCommitter, look for them only when the decision round has a quorum of
        // stake, where an authority counts once per block it has in the round.
        let mut leader_votes = LeaderVotes::new(
            &dag_state,
            committee,
            leader_round,
            leader_slots,
            &skipped,
            &voting_blocks,
        );
        let mut certificates =
            StakeCounter::new(leader_votes.leader_blocks.len(), committee.size());
        let decision_round_stake: Stake = decision_blocks
            .iter()
            .map(|block| committee.stake(block.author()))
            .sum();
        if committee.reached_quorum(decision_round_stake) {
            for decision_block in &decision_blocks {
                leader_votes.for_each_certified(&dag_state, committee, decision_block, |index| {
                    certificates.add(index, decision_block.author(), committee)
                });
            }
        }

        let mut statuses: Vec<LeaderStatus> = leader_slots
            .iter()
            .zip_eq(skipped.iter())
            .map(|(slot, skipped)| {
                if *skipped {
                    LeaderStatus::Skip(*slot)
                } else {
                    LeaderStatus::Undecided(*slot)
                }
            })
            .collect();
        for (index, (slot_index, leader_block)) in leader_votes.leader_blocks.iter().enumerate() {
            if !certificates.reached_quorum(index, committee) {
                continue;
            }
            // There can be at most one block with enough support in a slot, otherwise the
            // BFT assumption is broken.
            if let LeaderStatus::Commit(other_block) = &statuses[*slot_index] {
                panic!(
                    "More than one candidate for {}: {} and {}",
                    leader_slots[*slot_index],
                    other_block.reference(),
                    leader_block.reference()
                );
            }
            statuses[*slot_index] = LeaderStatus::Commit(leader_block.clone());
        }
        statuses
    }

    fn indirect_decide_round(
        &self,
        anchor_block: &VerifiedBlock,
        leader_round: Round,
        leader_slots: &[Slot],
    ) -> Vec<LeaderStatus> {
        let dag_state = self.dag_state.read();
        let committee = &self.context.committee;
        let voting_blocks = dag_state.get_uncommitted_blocks_at_round(leader_round + 1);
        let no_slot_skipped = vec![false; leader_slots.len()];
        let mut leader_votes = LeaderVotes::new(
            &dag_state,
            committee,
            leader_round,
            leader_slots,
            &no_slot_skipped,
            &voting_blocks,
        );

        // The blocks which can be certificates are those in the decision round which are
        // linked to the anchor.
        let potential_certificates = dag_state.ancestors_at_round(anchor_block, leader_round + 2);
        let mut certified = vec![false; leader_votes.leader_blocks.len()];
        for potential_certificate in &potential_certificates {
            leader_votes.for_each_certified(
                &dag_state,
                committee,
                potential_certificate,
                |index| certified[index] = true,
            );
        }

        let mut statuses: Vec<LeaderStatus> = leader_slots
            .iter()
            .map(|slot| LeaderStatus::Skip(*slot))
            .collect();
        for (index, (slot_index, leader_block)) in leader_votes.leader_blocks.iter().enumerate() {
            if !certified[index] {
                continue;
            }
            // There can be at most one certified block in a slot, otherwise the BFT
            // assumption is broken.
            if let LeaderStatus::Commit(other_block) = &statuses[*slot_index] {
                panic!(
                    "More than one certified leader in {}: {} and {}",
                    leader_slots[*slot_index],
                    other_block.reference(),
                    leader_block.reference()
                );
            }
            statuses[*slot_index] = LeaderStatus::Commit(leader_block.clone());
        }
        statuses
    }

    /// Returns the committer whose waves start at `leader_round`.
    fn committer(&self, leader_round: Round) -> &BaseCommitter {
        let committer = &self.committers[(leader_round % DEFAULT_WAVE_LENGTH) as usize];
        debug_assert_eq!(
            committer.leader_round(committer.wave_number(leader_round)),
            leader_round
        );
        committer
    }

    /// The direct rule of `BaseCommitter` for one slot.
    fn reference_direct_decide(&self, slot: Slot) -> LeaderStatus {
        if !Self::has_decision_round_quorum(&self.dag_state.read(), slot.round) {
            return LeaderStatus::Undecided(slot);
        }
        self.committer(slot.round).try_direct_decide(slot)
    }

    /// The indirect rule of `BaseCommitter` for one slot.
    fn reference_indirect_decide(&self, anchor_block: &VerifiedBlock, slot: Slot) -> LeaderStatus {
        self.committer(slot.round)
            .decide_leader_from_anchor(anchor_block, slot)
    }
}

/// The leader blocks of one round which are being decided, with the votes they have from
/// the blocks of the next round.
struct LeaderVotes {
    voting_round: Round,
    num_authorities: usize,
    /// Each leader block comes with the index of its slot among the slots being decided.
    leader_blocks: Vec<(usize, VerifiedBlock)>,
    /// The blocks of the voting round, each with the indexes in `leader_blocks` which it
    /// votes for. They are grouped by author, because a lookup by author and then by digest
    /// is much cheaper here than hashing block references: one evaluation of a round does
    /// about (committee size)^2 of these lookups.
    votes: Vec<Vec<(BlockRef, Vec<usize>)>>,

    // Working state of `for_each_certified()`. A value which equals `call` was set during the
    // current call, so nothing has to be cleared between calls.
    call: u32,
    // Per leader block, the stake voting for it among the ancestors of the block being checked.
    vote_stake: Vec<(u32, Stake)>,
    // Per leader block and authority, whether a vote of the authority was counted.
    vote_counted: Vec<u32>,
    // Leader blocks with at least one vote among the ancestors of the block being checked.
    voted_leader_blocks: Vec<usize>,
}

impl LeaderVotes {
    /// Collects the blocks in `leader_slots` and their votes. A block votes for a leader
    /// block when the leader block is its ancestor. With several ancestors in one slot,
    /// which block verification does not allow, only the first one counts.
    fn new(
        dag_state: &DagState,
        committee: &Committee,
        leader_round: Round,
        leader_slots: &[Slot],
        skipped: &[bool],
        voting_blocks: &[VerifiedBlock],
    ) -> Self {
        let num_authorities = committee.size();
        let mut leader_blocks = Vec::new();
        // Per author, the leader blocks being decided with their indexes in `leader_blocks`.
        let mut leader_blocks_by_author: Vec<Vec<(BlockRef, usize)>> =
            vec![Vec::new(); num_authorities];
        for (slot_index, slot) in leader_slots.iter().enumerate() {
            if skipped[slot_index] {
                continue;
            }
            for leader_block in dag_state.get_uncommitted_blocks_at_slot(*slot) {
                leader_blocks_by_author[slot.authority.value()]
                    .push((leader_block.reference(), leader_blocks.len()));
                leader_blocks.push((slot_index, leader_block));
            }
        }

        let mut votes: Vec<Vec<(BlockRef, Vec<usize>)>> = vec![Vec::new(); num_authorities];
        let mut linked_slots = vec![false; num_authorities];
        for voting_block in voting_blocks {
            linked_slots.fill(false);
            let mut voted = Vec::new();
            for ancestor in voting_block.ancestors() {
                if ancestor.round != leader_round
                    || std::mem::replace(&mut linked_slots[ancestor.author.value()], true)
                {
                    continue;
                }
                for (leader_ref, index) in &leader_blocks_by_author[ancestor.author.value()] {
                    if leader_ref == ancestor {
                        voted.push(*index);
                    }
                }
            }
            votes[voting_block.author().value()].push((voting_block.reference(), voted));
        }

        Self {
            voting_round: leader_round + 1,
            num_authorities,
            vote_stake: vec![(0, 0); leader_blocks.len()],
            vote_counted: vec![0; leader_blocks.len() * num_authorities],
            voted_leader_blocks: Vec::new(),
            leader_blocks,
            votes,
            call: 0,
        }
    }

    /// Calls `certified` with the index of each leader block for which `block` is a
    /// certificate: its ancestors hold a quorum of votes for the leader block, where an
    /// authority counts once.
    fn for_each_certified(
        &mut self,
        dag_state: &DagState,
        committee: &Committee,
        block: &VerifiedBlock,
        mut certified: impl FnMut(usize),
    ) {
        self.call += 1;
        self.voted_leader_blocks.clear();
        for ancestor in block.ancestors() {
            // Only a block in the round above the leader can have it as an ancestor.
            if ancestor.round != self.voting_round {
                continue;
            }
            let Some((_, voted)) = self.votes[ancestor.author.value()]
                .iter()
                .find(|(voting_ref, _)| voting_ref == ancestor)
            else {
                panic!(
                    "Block not found in storage: {:?}, and is not below gc_round: {}",
                    ancestor,
                    dag_state.gc_round()
                );
            };
            for index in voted {
                let counted =
                    &mut self.vote_counted[index * self.num_authorities + ancestor.author.value()];
                if *counted == self.call {
                    continue;
                }
                *counted = self.call;
                let (stake_call, stake) = &mut self.vote_stake[*index];
                if *stake_call != self.call {
                    *stake_call = self.call;
                    *stake = 0;
                    self.voted_leader_blocks.push(*index);
                }
                *stake += committee.stake(ancestor.author);
            }
        }
        for index in &self.voted_leader_blocks {
            if committee.reached_quorum(self.vote_stake[*index].1) {
                certified(*index);
            }
        }
    }
}

/// Adds up stake for a list of items, where an authority counts once per item.
struct StakeCounter {
    num_authorities: usize,
    // Per item and authority.
    counted: Vec<bool>,
    // Per item.
    stake: Vec<Stake>,
}

impl StakeCounter {
    fn new(num_items: usize, num_authorities: usize) -> Self {
        Self {
            num_authorities,
            counted: vec![false; num_items * num_authorities],
            stake: vec![0; num_items],
        }
    }

    fn add(&mut self, item: usize, authority: AuthorityIndex, committee: &Committee) {
        let counted = &mut self.counted[item * self.num_authorities + authority.value()];
        if !*counted {
            *counted = true;
            self.stake[item] += committee.stake(authority);
        }
    }

    fn reached_quorum(&self, item: usize, committee: &Committee) -> bool {
        committee.reached_quorum(self.stake[item])
    }
}
