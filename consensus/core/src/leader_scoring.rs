// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use consensus_config::AuthorityIndex;
use consensus_types::block::BlockRef;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

use crate::{
    block::BlockAPI,
    commit::{CommitRange, CommittedSubDag},
    context::Context,
};

#[derive(Clone, Default, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ReputationScores {
    /// Score per authority. Vec index is the `AuthorityIndex`.
    pub(crate) scores_per_authority: Vec<u64>,
    // The range of commits these scores were calculated from.
    pub(crate) commit_range: CommitRange,
}

impl ReputationScores {
    pub(crate) fn new(commit_range: CommitRange, scores_per_authority: Vec<u64>) -> Self {
        Self {
            scores_per_authority,
            commit_range,
        }
    }

    pub(crate) fn highest_score(&self) -> u64 {
        *self.scores_per_authority.iter().max().unwrap_or(&0)
    }

    // Returns the authorities index with score tuples.
    pub(crate) fn authorities_by_score(&self, context: Arc<Context>) -> Vec<(AuthorityIndex, u64)> {
        self.scores_per_authority
            .iter()
            .enumerate()
            .map(|(index, score)| {
                (
                    context
                        .committee
                        .to_authority_index(index)
                        .expect("Should be a valid AuthorityIndex"),
                    *score,
                )
            })
            .collect()
    }

    pub(crate) fn update_metrics(&self, context: Arc<Context>) {
        for (index, score) in self.scores_per_authority.iter().enumerate() {
            let authority_index = context
                .committee
                .to_authority_index(index)
                .expect("Should be a valid AuthorityIndex");
            let authority = context.committee.authority(authority_index);
            if !authority.hostname.is_empty() {
                context
                    .metrics
                    .node_metrics
                    .reputation_scores
                    .with_label_values(&[&authority.hostname])
                    .set(*score as i64);
            }
        }
    }
}

/// ScoringSubdag represents the scoring votes in a collection of subdags across
/// multiple commits.
/// These subdags are "scoring" for the purposes of leader schedule change. As
/// new subdags are added, the DAG is traversed and votes for leaders are recorded
/// and scored along with stake. On a leader schedule change, finalized reputation
/// scores will be calculated based on the votes & stake collected in this struct.
pub(crate) struct ScoringSubdag {
    pub(crate) context: Arc<Context>,
    pub(crate) commit_range: Option<CommitRange>,
    // Only includes committed leaders for now.
    // TODO: Include skipped leaders as well
    pub(crate) leaders: FxHashSet<BlockRef>,
    // Maps each vote to its slot in `voters`.
    pub(crate) votes: FxHashMap<BlockRef, usize>,
    // One bitset per vote of the authorities whose strongly linked blocks include the vote,
    // `words_per_vote` words each. A flat vector keeps clearing cheap at a schedule change.
    voters: Vec<u64>,
    words_per_vote: usize,
    // Running distributed vote score per authority: the sum, over the authority's votes, of the
    // stake of distinct authorities including each vote.
    scores_per_authority: Vec<u64>,
}

impl ScoringSubdag {
    pub(crate) fn new(context: Arc<Context>) -> Self {
        let num_authorities = context.committee.size();
        Self {
            context,
            commit_range: None,
            leaders: FxHashSet::default(),
            votes: FxHashMap::default(),
            voters: Vec::new(),
            words_per_vote: num_authorities.div_ceil(64),
            scores_per_authority: vec![0; num_authorities],
        }
    }

    pub(crate) fn add_subdags(&mut self, committed_subdags: &[CommittedSubDag]) {
        let _s = self
            .context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["ScoringSubdag::add_unscored_committed_subdags"])
            .start_timer();
        for subdag in committed_subdags {
            // If the commit range is not set, then set it to the range of the first
            // committed subdag index.
            if let Some(commit_range) = &mut self.commit_range {
                commit_range.extend_to(subdag.commit_ref.index);
            } else {
                self.commit_range = Some(CommitRange::new(
                    subdag.commit_ref.index..=subdag.commit_ref.index,
                ));
            }

            // Add the committed leader to the list of leaders we will be scoring.
            tracing::trace!("Adding new committed leader {} for scoring", subdag.leader);
            self.leaders.insert(subdag.leader);

            // Check each block in subdag. Blocks are in order so we should traverse the
            // oldest blocks first
            for block in &subdag.blocks {
                for ancestor in block.ancestors() {
                    // Weak links may point to blocks with lower round numbers
                    // than strong links.
                    if ancestor.round != block.round().saturating_sub(1) {
                        continue;
                    }

                    // If a blocks strong linked ancestor is in leaders, then
                    // it's a vote for leader.
                    if self.leaders.contains(ancestor) {
                        // There should never be duplicate references to blocks
                        // with strong linked ancestors to leader.
                        tracing::trace!(
                            "Found a vote {} for leader {ancestor} from authority {}",
                            block.reference(),
                            block.author()
                        );
                        let slot = self.voters.len() / self.words_per_vote;
                        assert!(
                            self.votes.insert(block.reference(), slot).is_none(),
                            "Vote {block} already exists. Duplicate vote found for leader {ancestor}"
                        );
                        self.voters
                            .resize(self.voters.len() + self.words_per_vote, 0);
                    }

                    if let Some(slot) = self.votes.get(ancestor) {
                        // Vote is strongly linked to a future block, so we
                        // consider this a distributed vote.
                        tracing::trace!(
                            "Found a distributed vote {ancestor} from authority {}",
                            ancestor.author
                        );
                        // Each authority counts once per vote, even with equivocating blocks.
                        let voter = block.author().value();
                        let word = &mut self.voters[slot * self.words_per_vote + voter / 64];
                        let bit = 1u64 << (voter % 64);
                        if *word & bit == 0 {
                            *word |= bit;
                            self.scores_per_authority[ancestor.author] +=
                                self.context.committee.stake(block.author());
                        }
                    }
                }
            }
        }
    }

    // Iterate through votes and calculate scores for each authority based on
    // distributed vote scoring strategy.
    pub(crate) fn calculate_distributed_vote_scores(&self) -> ReputationScores {
        let scores_per_authority = self.distributed_votes_scores();

        // TODO: Normalize scores
        ReputationScores::new(
            self.commit_range
                .clone()
                .expect("CommitRange should be set if calculate_scores is called."),
            scores_per_authority,
        )
    }

    /// This scoring strategy aims to give scores based on overall vote distribution.
    /// Instead of only giving one point for each vote that is included in 2f+1
    /// blocks. We give a score equal to the amount of stake of all blocks that
    /// included the vote.
    fn distributed_votes_scores(&self) -> Vec<u64> {
        self.scores_per_authority.clone()
    }

    pub(crate) fn scored_subdags_count(&self) -> usize {
        if let Some(commit_range) = &self.commit_range {
            commit_range.size()
        } else {
            0
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.leaders.is_empty() && self.votes.is_empty() && self.commit_range.is_none()
    }

    pub(crate) fn clear(&mut self) {
        self.leaders.clear();
        self.votes.clear();
        self.voters.clear();
        self.scores_per_authority.fill(0);
        self.commit_range = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_dag_builder::DagBuilder;

    #[tokio::test]
    async fn test_reputation_scores_authorities_by_score() {
        let context = Arc::new(Context::new_for_test(4).0);
        let scores = ReputationScores::new((1..=300).into(), vec![4, 1, 1, 3]);
        let authorities = scores.authorities_by_score(context);
        assert_eq!(
            authorities,
            vec![
                (AuthorityIndex::new_for_test(0), 4),
                (AuthorityIndex::new_for_test(1), 1),
                (AuthorityIndex::new_for_test(2), 1),
                (AuthorityIndex::new_for_test(3), 3),
            ]
        );
    }

    #[tokio::test]
    async fn test_reputation_scores_update_metrics() {
        let context = Arc::new(Context::new_for_test(4).0);
        let scores = ReputationScores::new((1..=300).into(), vec![1, 2, 4, 3]);
        scores.update_metrics(context.clone());
        let metrics = context.metrics.node_metrics.reputation_scores.clone();
        assert_eq!(
            metrics
                .get_metric_with_label_values(&["test_host_0"])
                .unwrap()
                .get(),
            1
        );
        assert_eq!(
            metrics
                .get_metric_with_label_values(&["test_host_1"])
                .unwrap()
                .get(),
            2
        );
        assert_eq!(
            metrics
                .get_metric_with_label_values(&["test_host_2"])
                .unwrap()
                .get(),
            4
        );
        assert_eq!(
            metrics
                .get_metric_with_label_values(&["test_host_3"])
                .unwrap()
                .get(),
            3
        );
    }

    #[tokio::test]
    async fn test_scoring_subdag() {
        telemetry_subscribers::init_for_testing();
        let context = Arc::new(Context::new_for_test(4).0);

        // Populate fully connected test blocks for round 0 ~ 3, authorities 0 ~ 3.
        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=3).build();
        // Build round 4 but with just the leader block
        dag_builder
            .layer(4)
            .authorities(vec![
                AuthorityIndex::new_for_test(1),
                AuthorityIndex::new_for_test(2),
                AuthorityIndex::new_for_test(3),
            ])
            .skip_block()
            .build();

        let mut scoring_subdag = ScoringSubdag::new(context.clone());

        for (sub_dag, _commit) in dag_builder.get_sub_dag_and_commits(1..=4) {
            scoring_subdag.add_subdags(&[sub_dag]);
        }

        let scores = scoring_subdag.calculate_distributed_vote_scores();
        assert_eq!(scores.scores_per_authority, vec![5, 5, 5, 5]);
        assert_eq!(scores.commit_range, (1..=4).into());
    }

    /// Computes distributed vote scores with a set of voters per vote, as an independent
    /// reference for the running scores in `ScoringSubdag`.
    fn reference_scores(context: &Context, subdags: &[CommittedSubDag]) -> Vec<u64> {
        use std::collections::{BTreeMap, BTreeSet, HashSet};
        let mut leaders = HashSet::new();
        let mut votes = BTreeMap::<BlockRef, BTreeSet<AuthorityIndex>>::new();
        for subdag in subdags {
            leaders.insert(subdag.leader);
            for block in &subdag.blocks {
                for ancestor in block.ancestors() {
                    if ancestor.round != block.round().saturating_sub(1) {
                        continue;
                    }
                    if leaders.contains(ancestor) {
                        votes.insert(block.reference(), BTreeSet::new());
                    }
                    if let Some(voters) = votes.get_mut(ancestor) {
                        voters.insert(block.author());
                    }
                }
            }
        }
        let mut scores = vec![0; context.committee.size()];
        for (vote, voters) in votes {
            scores[vote.author.value()] += voters
                .iter()
                .map(|voter| context.committee.stake(*voter))
                .sum::<u64>();
        }
        scores
    }

    #[tokio::test]
    async fn test_scoring_subdag_matches_reference_with_large_committee() {
        // 130 authorities need 3 words per vote bitset.
        let (context, _) = Context::new_for_test(130);
        let context = Arc::new(context);

        let mut dag_builder = DagBuilder::new(context.clone());
        dag_builder.layers(1..=4).build();
        // An equivocating authority and missing blocks change who includes each vote.
        dag_builder
            .layer(5)
            .authorities(vec![AuthorityIndex::new_for_test(7)])
            .equivocate(2)
            .build();
        dag_builder
            .layer(6)
            .authorities((100..130).map(AuthorityIndex::new_for_test).collect())
            .skip_block()
            .build();
        dag_builder.layers(7..=12).build();

        let subdags = dag_builder
            .get_sub_dag_and_commits(1..=12)
            .into_iter()
            .map(|(subdag, _)| subdag)
            .collect::<Vec<_>>();
        assert!(subdags.len() > 2);

        let mut scoring_subdag = ScoringSubdag::new(context.clone());
        for subdag in &subdags {
            scoring_subdag.add_subdags(std::slice::from_ref(subdag));
        }
        let expected = reference_scores(&context, &subdags);
        assert!(expected.iter().any(|score| *score > 0));
        assert_eq!(
            scoring_subdag
                .calculate_distributed_vote_scores()
                .scores_per_authority,
            expected
        );

        // Clearing starts a fresh window with the same results.
        scoring_subdag.clear();
        assert!(scoring_subdag.is_empty());
        for subdag in &subdags {
            scoring_subdag.add_subdags(std::slice::from_ref(subdag));
        }
        assert_eq!(
            scoring_subdag
                .calculate_distributed_vote_scores()
                .scores_per_authority,
            expected
        );
    }
}
