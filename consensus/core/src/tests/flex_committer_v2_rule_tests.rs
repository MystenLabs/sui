// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! FlexCommitter with the 3-round commit rule of Mysticeti v2 (multi-leader on v2).

use std::{collections::BTreeSet, sync::Arc};

use consensus_config::{AuthorityIndex, MultiLeaderConfig};
use consensus_types::block::{BlockRef, Round};
use parking_lot::RwLock;

use crate::{
    CommittedSubDag, TrustedCommit,
    block::{BlockAPI, genesis_blocks},
    commit::CommitAPI,
    context::Context,
    dag_state::DagState,
    flex_committer::FlexCommitter,
    leader_schedule_v3::NextCommitLeaderSchedule,
    storage::mem_store::MemStore,
    test_dag::{build_dag, build_dag_layer},
};

fn setup(num_authorities: usize) -> (Arc<Context>, Arc<RwLock<DagState>>, FlexCommitter) {
    telemetry_subscribers::init_for_testing();
    let (mut context, _) = Context::new_for_test(num_authorities);
    context
        .protocol_config
        .set_multi_leader_for_testing(Some(MultiLeaderConfig::new(100)));
    assert!(!context.protocol_config.enable_v3());
    let context = Arc::new(context);
    let dag_state = Arc::new(RwLock::new(DagState::new(
        context.clone(),
        Arc::new(MemStore::new()),
    )));
    let committer = FlexCommitter::new(context.clone(), dag_state.clone());
    (context, dag_state, committer)
}

fn authority(index: u32) -> AuthorityIndex {
    AuthorityIndex::new_for_test(index)
}

/// Builds every commit the DAG allows with a fixed set of leaders, and adds each commit to
/// DagState before trying the next one, like Core does.
fn commit_all(
    committer: &mut FlexCommitter,
    dag_state: &Arc<RwLock<DagState>>,
    allowed_leaders: &[u32],
) -> Vec<(TrustedCommit, CommittedSubDag)> {
    commit_all_with_groups(committer, dag_state, allowed_leaders, &[])
}

/// Like `commit_all`, with the allowed leaders leading in the given groups, one round per
/// group. Without groups every allowed leader leads every round.
fn commit_all_with_groups(
    committer: &mut FlexCommitter,
    dag_state: &Arc<RwLock<DagState>>,
    allowed_leaders: &[u32],
    leader_groups: &[&[u32]],
) -> Vec<(TrustedCommit, CommittedSubDag)> {
    let mut commits = vec![];
    loop {
        let next_commit_leaders = {
            let dag_state = dag_state.read();
            NextCommitLeaderSchedule {
                next_commit_index: dag_state.last_commit_index() + 1,
                min_next_leader_round: dag_state.last_commit_round() + 1,
                allowed_leaders: allowed_leaders.iter().map(|a| authority(*a)).collect(),
                leader_groups: leader_groups
                    .iter()
                    .map(|group| group.iter().map(|a| authority(*a)).collect())
                    .collect(),
                rounds_per_group: 1,
            }
        };
        let Some((commit, subdag)) = committer.try_commit(next_commit_leaders) else {
            break;
        };
        dag_state.write().add_commit(commit.clone());
        commits.push((commit, subdag));
    }
    commits
}

/// Authors of the blocks of `round` in the sub-dag. In the leader round of a commit these
/// are the committed leaders.
fn authors_at_round(subdag: &CommittedSubDag, round: Round) -> BTreeSet<AuthorityIndex> {
    subdag
        .blocks
        .iter()
        .filter(|b| b.round() == round)
        .map(|b| b.author())
        .collect()
}

fn authorities(indexes: &[u32]) -> BTreeSet<AuthorityIndex> {
    indexes.iter().map(|a| authority(*a)).collect()
}

fn refs_of(refs: &[BlockRef], authors: &[u32]) -> Vec<BlockRef> {
    refs.iter()
        .copied()
        .filter(|r| authors.contains(&(r.author.value() as u32)))
        .collect()
}

fn committed_leaders_metric(context: &Context, author: u32, commit_type: &str) -> u64 {
    let hostname = &context.committee.authority(authority(author)).hostname;
    context
        .metrics
        .node_metrics
        .committed_leaders_total
        .with_label_values(&[hostname, commit_type])
        .get()
}

fn decided_rounds_metric(context: &Context, decision: &str) -> u64 {
    context
        .metrics
        .node_metrics
        .decided_leader_rounds_total
        .with_label_values(&[decision])
        .get()
}

/// Builds rounds 1 to 3 where the leader slot of authority 0 in round 1 cannot be decided
/// directly, and returns the block references of round 3.
///
///   - Round 1: full layer.
///   - Round 2: authorities 0, 1, 2 link to the round 1 block of authority 0, authority 3
///     does not. So the block has 3 votes and 1 blame, with a quorum of 3.
///   - Round 3: authority 0 links to the round 2 blocks of 0, 1, 2, which makes its block
///     a certificate. Authorities 1, 2, 3 link to the round 2 blocks of 1, 2, 3, where
///     only two vote for the block. So there is 1 certificate, short of the quorum.
///
/// The round 1 blocks of authorities 1, 2, 3 have a quorum of certificates.
///
/// A side effect in round 2: only authority 0 links to its own round 2 block in round 3,
/// so that leader slot has a quorum of blames and is skipped directly.
fn build_rounds_with_undecided_slot(
    context: &Arc<Context>,
    dag_state: &Arc<RwLock<DagState>>,
) -> Vec<BlockRef> {
    let refs_round_1 = build_dag(context.clone(), dag_state.clone(), None, 1);
    let refs_round_1_without_0 = refs_of(&refs_round_1, &[1, 2, 3]);
    let refs_round_2 = build_dag_layer(
        vec![
            (authority(0), refs_round_1.clone()),
            (authority(1), refs_round_1.clone()),
            (authority(2), refs_round_1.clone()),
            (authority(3), refs_round_1_without_0),
        ],
        dag_state.clone(),
    );
    build_dag_layer(
        vec![
            (authority(0), refs_of(&refs_round_2, &[0, 1, 2])),
            (authority(1), refs_of(&refs_round_2, &[1, 2, 3])),
            (authority(2), refs_of(&refs_round_2, &[1, 2, 3])),
            (authority(3), refs_of(&refs_round_2, &[1, 2, 3])),
        ],
        dag_state.clone(),
    )
}

/// With the v2 rule a quorum of votes in the next round is not enough: the leaders are
/// committed when a quorum of certificates exists two rounds above them.
#[tokio::test]
async fn direct_commit_needs_certificates_two_rounds_above() {
    let (context, dag_state, mut committer) = setup(4);

    let refs_round_2 = build_dag(context.clone(), dag_state.clone(), None, 2);
    assert!(commit_all(&mut committer, &dag_state, &[0, 1, 2, 3]).is_empty());

    build_dag(context.clone(), dag_state.clone(), Some(refs_round_2), 3);
    let commits = commit_all(&mut committer, &dag_state, &[0, 1, 2, 3]);
    assert_eq!(commits.len(), 1);
    let (commit, subdag) = &commits[0];
    assert_eq!(commit.index(), 1);
    assert_eq!(commit.leader().round, 1);
    assert_eq!(authors_at_round(subdag, 1), authorities(&[0, 1, 2, 3]));
    assert_eq!(subdag.blocks.len(), 4);

    for author in 0..4 {
        assert_eq!(
            committed_leaders_metric(&context, author, "direct-commit"),
            1
        );
    }
    assert_eq!(decided_rounds_metric(&context, "direct"), 1);
    assert_eq!(decided_rounds_metric(&context, "indirect"), 0);
}

/// One commit per round, each with all its leaders, for as long as certificates exist.
#[tokio::test]
async fn commits_one_round_at_a_time() {
    let (context, dag_state, mut committer) = setup(4);
    build_dag(context.clone(), dag_state.clone(), None, 10);

    // Only authorities 1 and 3 lead. Blocks of 0 and 2 are committed one round later.
    let commits = commit_all(&mut committer, &dag_state, &[1, 3]);
    assert_eq!(commits.len(), 8);
    for (i, (commit, subdag)) in commits.iter().enumerate() {
        let leader_round = i as Round + 1;
        assert_eq!(commit.index(), leader_round);
        assert_eq!(commit.leader().round, leader_round);
        assert_eq!(authors_at_round(subdag, leader_round), authorities(&[1, 3]));
        if leader_round > 1 {
            assert_eq!(
                authors_at_round(subdag, leader_round - 1),
                authorities(&[0, 2])
            );
        }
    }
}

/// A leader without any link from the next round is skipped by a quorum of blames. The
/// round is still committed with the other leaders.
#[tokio::test]
async fn blamed_leader_is_skipped() {
    let (context, dag_state, mut committer) = setup(4);

    let refs_round_1 = build_dag(context.clone(), dag_state.clone(), None, 1);
    let refs_round_1_without_0 = refs_of(&refs_round_1, &[1, 2, 3]);
    build_dag(
        context.clone(),
        dag_state.clone(),
        Some(refs_round_1_without_0),
        3,
    );

    let commits = commit_all(&mut committer, &dag_state, &[0, 1, 2, 3]);
    assert_eq!(commits.len(), 1);
    let (commit, subdag) = &commits[0];
    assert_eq!(commit.leader().round, 1);
    assert_eq!(authors_at_round(subdag, 1), authorities(&[1, 2, 3]));
    assert_eq!(committed_leaders_metric(&context, 0, "direct-skip"), 1);
    assert_eq!(decided_rounds_metric(&context, "direct"), 1);
}

/// A leader slot which the direct rule cannot decide holds back its round, and the rounds
/// after it, until an anchor block 3 rounds above is committed. The slot is then committed
/// because the history of the anchor contains a certificate for it.
#[tokio::test]
async fn undecided_slot_is_committed_by_anchor() {
    let (context, dag_state, mut committer) = setup(4);
    let all_leaders = [0, 1, 2, 3];

    let refs_round_3 = build_rounds_with_undecided_slot(&context, &dag_state);

    // Rounds 2 and 3 have a quorum of certificates with rounds 4 and 5, but they cannot be
    // committed before round 1. The anchor of round 1 is a leader of round 4, which needs
    // round 6 to be committed.
    let refs_round_5 = build_dag(context.clone(), dag_state.clone(), Some(refs_round_3), 5);
    assert!(commit_all(&mut committer, &dag_state, &all_leaders).is_empty());

    build_dag(context.clone(), dag_state.clone(), Some(refs_round_5), 6);
    let commits = commit_all(&mut committer, &dag_state, &all_leaders);
    assert_eq!(commits.len(), 4);
    for (i, (commit, _)) in commits.iter().enumerate() {
        assert_eq!(commit.leader().round, i as Round + 1);
    }
    let leaders_by_round: Vec<_> = commits
        .iter()
        .map(|(commit, subdag)| authors_at_round(subdag, commit.leader().round))
        .collect();
    assert_eq!(
        leaders_by_round,
        vec![
            authorities(&all_leaders),
            authorities(&[1, 2, 3]),
            authorities(&all_leaders),
            authorities(&all_leaders),
        ]
    );

    assert_eq!(committed_leaders_metric(&context, 0, "indirect-commit"), 1);
    assert_eq!(committed_leaders_metric(&context, 0, "direct-skip"), 1);
    assert_eq!(committed_leaders_metric(&context, 0, "direct-commit"), 2);
    for author in 1..4 {
        assert_eq!(
            committed_leaders_metric(&context, author, "direct-commit"),
            4
        );
    }
    assert_eq!(decided_rounds_metric(&context, "indirect"), 1);
    assert_eq!(decided_rounds_metric(&context, "direct"), 3);
}

/// Same as above, but the certificate is not in the history of the anchor. Nobody can
/// have committed the slot directly, so it is skipped.
#[tokio::test]
async fn undecided_slot_is_skipped_by_anchor() {
    let (context, dag_state, mut committer) = setup(4);
    let all_leaders = [0, 1, 2, 3];

    let refs_round_3 = build_rounds_with_undecided_slot(&context, &dag_state);

    // No round 4 block links to the round 3 block of authority 0, which is the only
    // certificate for the round 1 block of authority 0.
    let refs_round_3_without_0 = refs_of(&refs_round_3, &[1, 2, 3]);
    build_dag(
        context.clone(),
        dag_state.clone(),
        Some(refs_round_3_without_0),
        6,
    );

    let commits = commit_all(&mut committer, &dag_state, &all_leaders);
    assert_eq!(commits.len(), 4);
    let leaders_by_round: Vec<_> = commits
        .iter()
        .map(|(commit, subdag)| authors_at_round(subdag, commit.leader().round))
        .collect();
    assert_eq!(
        leaders_by_round,
        vec![
            authorities(&[1, 2, 3]),
            authorities(&[1, 2, 3]),
            // The round 3 block of authority 0 has a quorum of blames in round 4.
            authorities(&[1, 2, 3]),
            authorities(&all_leaders),
        ]
    );

    // The skipped leader block of round 1 is still committed, as an ancestor of round 2.
    let (_, subdag_round_2) = &commits[1];
    assert!(authors_at_round(subdag_round_2, 1).contains(&authority(0)));

    assert_eq!(committed_leaders_metric(&context, 0, "indirect-skip"), 1);
    assert_eq!(committed_leaders_metric(&context, 0, "direct-skip"), 2);
    assert_eq!(committed_leaders_metric(&context, 0, "direct-commit"), 1);
    assert_eq!(decided_rounds_metric(&context, "indirect"), 1);
    assert_eq!(decided_rounds_metric(&context, "direct"), 3);
}

/// With leader groups, the leaders of a round are the group whose turn it is. The blocks of
/// the other authorities are committed one round later.
#[tokio::test]
async fn leader_groups_lead_in_turns() {
    let (context, dag_state, mut committer) = setup(4);
    build_dag(context.clone(), dag_state.clone(), None, 10);

    // One round per group: the group of a round is the round number modulo 3. Authority 0
    // is in two groups.
    let groups: [&[u32]; 3] = [&[0, 1], &[2], &[3, 0]];
    let commits = commit_all_with_groups(&mut committer, &dag_state, &[0, 1, 2, 3], &groups);
    assert_eq!(commits.len(), 8);
    for (i, (commit, subdag)) in commits.iter().enumerate() {
        let leader_round = i as Round + 1;
        assert_eq!(commit.index(), leader_round);
        assert_eq!(commit.leader().round, leader_round);
        let leaders = authorities(groups[leader_round as usize % groups.len()]);
        assert_eq!(authors_at_round(subdag, leader_round), leaders);
        if leader_round > 1 {
            // The rest of the previous round: everyone who did not lead it.
            let previous_leaders = authorities(groups[(leader_round as usize - 1) % groups.len()]);
            let previous_others: BTreeSet<_> = authorities(&[0, 1, 2, 3])
                .difference(&previous_leaders)
                .copied()
                .collect();
            assert_eq!(authors_at_round(subdag, leader_round - 1), previous_others);
        }
    }
    assert_eq!(decided_rounds_metric(&context, "direct"), 8);
    assert_eq!(decided_rounds_metric(&context, "indirect"), 0);
}

/// A group whose leaders are all down does not stop the commits. Its rounds are skipped by
/// blames, and the next round belongs to another group. This is what a single set of leaders
/// cannot do: there the next round has the same leaders.
#[tokio::test]
async fn round_of_a_dead_leader_group_is_skipped() {
    let (context, dag_state, mut committer) = setup(7);

    // Authorities 5 and 6 never propose. The 5 others are a quorum, and every block of
    // theirs links to all blocks of the previous round.
    let live: Vec<u32> = (0..5).collect();
    let mut refs: Vec<BlockRef> = genesis_blocks(&context)
        .iter()
        .map(|b| b.reference())
        .collect();
    for _ in 1..=12 {
        refs = build_dag_layer(
            live.iter().map(|a| (authority(*a), refs.clone())).collect(),
            dag_state.clone(),
        );
    }

    // The group of a round is the round number modulo 3, so the dead group leads rounds
    // 1, 4, 7 and 10.
    let groups: [&[u32]; 3] = [&[0, 1], &[5, 6], &[2, 3, 4]];
    let all: Vec<u32> = (0..7).collect();
    let commits = commit_all_with_groups(&mut committer, &dag_state, &all, &groups);

    // Rounds up to 10 have the two rounds above them which the direct rule needs.
    let leader_rounds: Vec<Round> = commits.iter().map(|(c, _)| c.leader().round).collect();
    assert_eq!(leader_rounds, vec![2, 3, 5, 6, 8, 9]);
    for (i, (commit, subdag)) in commits.iter().enumerate() {
        assert_eq!(commit.index(), i as u32 + 1);
        let leader_round = commit.leader().round;
        let leaders = authorities(groups[leader_round as usize % groups.len()]);
        assert_eq!(authors_at_round(subdag, leader_round), leaders);
    }
    // The blocks of a skipped round are committed with the next round.
    assert_eq!(
        authors_at_round(&commits[0].1, 1),
        authorities(&[0, 1, 2, 3, 4])
    );

    // Each dead leader was skipped by the direct rule. A decision is reported when a commit
    // passes its round, which leaves out round 10.
    for author in [5, 6] {
        assert_eq!(committed_leaders_metric(&context, author, "direct-skip"), 3);
    }
    assert_eq!(decided_rounds_metric(&context, "indirect"), 0);
}

/// Not a correctness test: prints how much time the commit rule takes per round with a
/// committee of mainnet size, where every block links to the whole previous round.
///
/// Blocks are accepted one at a time and the committer runs after each, as Core does.
/// `undecided_leader` makes half of the committee not link to the blocks of authority 0, so
/// its leader slot is never decided directly and every round waits for an anchor block.
///
/// The numbers only mean something with optimizations for this crate:
///
///   cargo nextest run -p consensus-core --lib --run-ignored ignored-only --no-capture \
///     --config 'profile.dev.package.consensus-core.opt-level=3' \
///     -E 'test(commit_rule_cost_with_large_committee)'
#[tokio::test]
#[ignore]
async fn commit_rule_cost_with_large_committee() {
    use std::time::{Duration, Instant};

    use crate::{
        block::{Slot, TestBlock, VerifiedBlock, genesis_blocks},
        leader_schedule::{LeaderSchedule, LeaderSwapTable},
        universal_committer::universal_committer_builder::UniversalCommitterBuilder,
    };

    const NUM_AUTHORITIES: usize = 120;
    const NUM_ROUNDS: Round = 16;

    // Builds the blocks of a round on top of `ancestors`, the blocks of the previous round.
    fn build_round(
        round: Round,
        ancestors: &[BlockRef],
        undecided_leader: bool,
    ) -> Vec<VerifiedBlock> {
        (0..NUM_AUTHORITIES as u32)
            .map(|author| {
                let ancestors: Vec<BlockRef> = ancestors
                    .iter()
                    .copied()
                    .filter(|a| {
                        !undecided_leader
                            || a.author.value() != 0
                            || author % 2 == 0
                            || a.round == 0
                    })
                    .collect();
                VerifiedBlock::new_for_test(
                    TestBlock::new(round, author)
                        .set_timestamp_ms(round as u64 * 100 + author as u64)
                        .set_ancestors(ancestors)
                        .build(),
                )
            })
            .collect()
    }

    struct Cost {
        total: Duration,
        max_call: Duration,
        num_calls: u32,
        num_commits: usize,
    }

    impl Cost {
        fn report(&self, label: &str) {
            println!(
                "{label:<44} {:>8.2} ms per round, {:>7.2} ms slowest call, {:>3} commits, {} calls",
                self.total.as_secs_f64() * 1000.0 / NUM_ROUNDS as f64,
                self.max_call.as_secs_f64() * 1000.0,
                self.num_commits,
                self.num_calls,
            );
        }
    }

    println!(
        "{NUM_AUTHORITIES} authorities, {NUM_ROUNDS} rounds, one committer run per accepted block"
    );

    for undecided_leader in [false, true] {
        // Single leader with UniversalCommitter, which is what runs today.
        {
            let (context, dag_state, _) = setup(NUM_AUTHORITIES);
            let leader_schedule = Arc::new(LeaderSchedule::new(
                context.clone(),
                LeaderSwapTable::default(),
            ));
            let committer =
                UniversalCommitterBuilder::new(context.clone(), leader_schedule, dag_state.clone())
                    .with_pipeline(true)
                    .build();
            let mut cost = Cost {
                total: Duration::ZERO,
                max_call: Duration::ZERO,
                num_calls: 0,
                num_commits: 0,
            };
            let mut last_decided = Slot::new_for_test(0, 0);
            let mut ancestors: Vec<BlockRef> = genesis_blocks(context.as_ref())
                .iter()
                .map(|b| b.reference())
                .collect();
            for round in 1..=NUM_ROUNDS {
                let blocks = build_round(round, &ancestors, undecided_leader);
                ancestors = blocks.iter().map(|b| b.reference()).collect();
                for block in blocks {
                    dag_state.write().accept_block(block);
                    let start = Instant::now();
                    let decided = committer.try_decide(last_decided);
                    let elapsed = start.elapsed();
                    cost.total += elapsed;
                    cost.max_call = cost.max_call.max(elapsed);
                    cost.num_calls += 1;
                    cost.num_commits += decided.len();
                    if let Some(last) = decided.last() {
                        last_decided = last.slot();
                    }
                }
            }
            cost.report(&format!(
                "1 leader, UniversalCommitter{}",
                if undecided_leader { ", stalled" } else { "" }
            ));
        }

        for num_leaders in [1u32, 25, 45, 80] {
            let (_context, dag_state, mut committer) = setup(NUM_AUTHORITIES);
            // Measure the rule alone, without the comparison with BaseCommitter.
            if let super::SlotDecider::V2(decider) = &mut committer.slot_decider {
                decider.set_cross_check(false);
            }
            let allowed_leaders: Vec<u32> = (0..num_leaders).collect();
            let mut cost = Cost {
                total: Duration::ZERO,
                max_call: Duration::ZERO,
                num_calls: 0,
                num_commits: 0,
            };
            let mut ancestors: Vec<BlockRef> = genesis_blocks(_context.as_ref())
                .iter()
                .map(|b| b.reference())
                .collect();
            for round in 1..=NUM_ROUNDS {
                let blocks = build_round(round, &ancestors, undecided_leader);
                ancestors = blocks.iter().map(|b| b.reference()).collect();
                for block in blocks {
                    dag_state.write().accept_block(block);
                    let start = Instant::now();
                    let commits = commit_all(&mut committer, &dag_state, &allowed_leaders);
                    let elapsed = start.elapsed();
                    cost.total += elapsed;
                    cost.max_call = cost.max_call.max(elapsed);
                    cost.num_calls += 1;
                    cost.num_commits += commits.len();
                }
            }
            cost.report(&format!(
                "{num_leaders} leaders, FlexCommitter with v2 rule{}",
                if undecided_leader { ", stalled" } else { "" }
            ));
        }
    }
}
