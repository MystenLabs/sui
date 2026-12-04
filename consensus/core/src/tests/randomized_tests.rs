// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::env;

use std::sync::Arc;

use consensus_config::{AuthorityIndex, LeaderRotationConfig, MultiLeaderConfig};
use rand::{Rng as _, SeedableRng as _, rngs::StdRng};

use crate::{
    CommittedSubDag,
    block::{BlockAPI, Slot},
    commit::DEFAULT_WAVE_LENGTH,
    commit_test_fixture::{
        CommitTestFixture, RandomDag, RandomDagConfig, assert_commit_sequences_match,
    },
    context::Context,
    test_dag::{RandomDagEquivocationConfig, create_random_dag},
};

const NUM_RUNS: u32 = 100;
// The equivocation test covers 12 fixed DAG configurations, so a smaller number
// of deterministic delivery permutations keeps the regular CI suite responsive.
const EQUIVOCATION_DELIVERY_PERMUTATIONS: u32 = 10;
const MAX_STEP: u32 = 3;

/// Test builds a randomized dag with the following conditions:
/// - Links to 2f+1 minimum ancestors
/// - Links to leader of previous round.
///
/// Should result in a direct commit for every round.
#[tokio::test]
async fn test_randomized_dag_all_direct_commit() {
    let seed = random_test_seed();
    let num_authorities = 7;
    let num_rounds = 1000;
    let include_leader_percentage = 100;

    let context = CommitTestFixture::context_with_options(num_authorities, 0, Some(6));
    let dag_builder = create_random_dag(
        seed,
        include_leader_percentage,
        num_rounds,
        context.clone(),
        RandomDagEquivocationConfig::default(),
    );
    let all_blocks = dag_builder.blocks.values().cloned().collect::<Vec<_>>();

    // Collect finalized commit sequences from each run
    let mut commit_sequences = vec![];

    for _ in 0..NUM_RUNS {
        tracing::info!(
            "Running test with {num_authorities} authorities & {num_rounds} rounds in the DAG with seed {seed}..."
        );

        let mut fixture = CommitTestFixture::new(context.clone());
        fixture.add_blocks(all_blocks.clone());

        let last_decided = Slot::new_for_test(0, 0);
        let (finalized_commits, _) = fixture.try_commit(last_decided).await;
        commit_sequences.push(finalized_commits);
    }

    let last_commit_sequence = assert_commit_sequences_match(commit_sequences);
    assert_eq!(last_commit_sequence.len(), (num_rounds - 2) as usize);
}

/// Test builds a randomized dag with the following conditions:
/// - Links to 2f+1 minimum ancestors
/// - Links to leader of previous round 50% of the time.
///
/// Blocks are delivered via RandomDagIterator in a constrained random order based on
/// quorum rounds, simulating realistic block arrival patterns. After each accepted
/// block we will try_commit() and if there is a committed sequence we will update
/// last_decided and continue. We do this from the perspective of different
/// authorities who receive the blocks in different orders and ensure the resulting
/// sequence is the same for all authorities. The resulting sequence will include
/// Commit & Skip decisions and potentially will stop before coming to a decision
/// on all waves as we may have an Undecided leader somewhere early in the sequence.
///
/// Additionally, this test processes commits through the Linearizer and CommitFinalizer
/// incrementally after each try_commit() call, similar to the production flow.
#[tokio::test]
async fn test_randomized_dag_and_decision_sequence() {
    let seed = random_test_seed();
    let mut rng = StdRng::seed_from_u64(seed);
    let num_authorities = 7;
    let num_rounds = 1000;
    let include_leader_percentage = 50;

    let context = CommitTestFixture::context_with_options(num_authorities, 0, Some(6));
    let dag_builder = create_random_dag(
        seed,
        include_leader_percentage,
        num_rounds,
        context.clone(),
        RandomDagEquivocationConfig::default(),
    );
    let all_blocks = dag_builder.blocks.values().cloned().collect::<Vec<_>>();

    // Create RandomDag from existing blocks for using RandomDagIterator
    let dag = RandomDag::from_blocks(context.clone(), all_blocks);

    // Collect finalized commit sequences from each run
    let mut commit_sequences = vec![];

    for _ in 0..NUM_RUNS {
        tracing::info!(
            "Running test with {num_authorities} authorities & {num_rounds} rounds in the DAG with seed {seed}..."
        );

        let mut fixture = CommitTestFixture::new(context.clone());
        let mut finalized_commits = vec![];
        let mut last_decided = Slot::new_for_test(0, 0);

        // Use RandomDagIterator to deliver blocks in constrained random order
        for block in dag.random_iter(&mut rng, MAX_STEP) {
            fixture.try_accept_blocks(vec![block]);

            let (finalized, new_last_decided) = fixture.try_commit(last_decided).await;
            finalized_commits.extend(finalized);
            last_decided = new_last_decided;
        }

        assert!(fixture.has_no_suspended_blocks());
        commit_sequences.push(finalized_commits);
    }

    assert_commit_sequences_match(commit_sequences);
}

/// Randomized delivery must not make honest authorities commit divergent sequences
/// when up to F Byzantine authorities equivocate in a round.
#[tokio::test]
async fn test_randomized_dag_with_equivocations() {
    let num_authorities = 7;
    let num_rounds = 100;
    // Fixed base seeds make failures reproducible while exercising distinct choices
    // of equivocating authorities and minimal-parent links.
    let max_safe_equivocators = (num_authorities - 1) / 3;
    for (leader_config_index, include_leader_percentage) in [100u64, 50].into_iter().enumerate() {
        for (equivocation_config_index, equivocations_per_authority) in
            [1usize, 2].into_iter().enumerate()
        {
            let equivocation_config = RandomDagEquivocationConfig {
                equivocation_rate: 100,
                // Deliberately above F: the generator must cap this at F.
                max_equivocators: usize::MAX,
                equivocations_per_authority,
            };
            // Derive a per-configuration seed so the 4 (include_leader_percentage,
            // equivocations_per_authority) configurations under one base seed select
            // different (but still deterministic and reproducible) Byzantine
            // authority sets, instead of all 4 reusing the same shuffle draw from
            // the base seed. StdRng::seed_from_u64 hashes its input, so nearby inputs
            // like these produce decorrelated states.
            let config_index = (leader_config_index * 2 + equivocation_config_index) as u64;

            for seed in [7u64, 42, 2026] {
                let dag_seed = seed.wrapping_mul(4).wrapping_add(config_index);
                let context = CommitTestFixture::context_with_options(num_authorities, 0, Some(6));
                let dag_builder = create_random_dag(
                    dag_seed,
                    include_leader_percentage,
                    num_rounds,
                    context.clone(),
                    equivocation_config,
                );
                let all_blocks = dag_builder.blocks.values().cloned().collect::<Vec<_>>();
                let dag = RandomDag::from_blocks(context.clone(), all_blocks);
                let mut delivery_rng = StdRng::seed_from_u64(seed);
                let mut commit_sequences = vec![];
                let mut skipped_leaders = 0;

                for _ in 0..EQUIVOCATION_DELIVERY_PERMUTATIONS {
                    let mut fixture = CommitTestFixture::new(context.clone());
                    let mut finalized_commits = vec![];
                    let mut last_decided = Slot::new_for_test(0, 0);

                    for block in dag.random_iter(&mut delivery_rng, MAX_STEP) {
                        fixture.try_accept_blocks(vec![block]);
                        let (finalized, new_last_decided, skipped) =
                            fixture.try_commit_with_skip_count(last_decided).await;
                        finalized_commits.extend(finalized);
                        last_decided = new_last_decided;
                        skipped_leaders += skipped;
                    }

                    assert!(fixture.has_no_suspended_blocks());
                    commit_sequences.push(finalized_commits);
                }

                let commits = assert_commit_sequences_match(commit_sequences);
                if include_leader_percentage == 100 {
                    // With every voter linking the leader, a skip can only come from
                    // votes splitting across an equivocating leader's forks. At lower
                    // include_leader_percentage, honest leaders can also be skipped by
                    // blame alone, so skipped_leaders > 0 no longer implies an
                    // equivocating leader was hit.
                    assert!(
                        skipped_leaders > 0,
                        "equivocations did not cause any leader to be skipped for \
                         base_seed={seed} dag_seed={dag_seed} \
                         include_leader_percentage={include_leader_percentage} \
                         equivocations_per_authority={equivocations_per_authority}"
                    );
                    let last_commit_round = commits
                        .last()
                        .expect("honest quorum did not make progress")
                        .leader
                        .round;
                    // BaseCommitter::try_indirect_decide requires an anchor at least
                    // one wave length above the leader slot it resolves, and stops at
                    // the first undecided anchor. Each of the up to
                    // `max_safe_equivocators` Byzantine leaders can leave its own slot
                    // undecided until a further DEFAULT_WAVE_LENGTH rounds of blocks
                    // arrive, so stacking all of them one wave apart near the tip
                    // pushes the last leader round guaranteed to be decided down to:
                    let min_decidable_round =
                        num_rounds - 2 - DEFAULT_WAVE_LENGTH * max_safe_equivocators as u32;
                    assert!(
                        last_commit_round >= min_decidable_round,
                        "honest quorum stopped making progress at round {last_commit_round} \
                         (expected >= {min_decidable_round}) for base_seed={seed} \
                         dag_seed={dag_seed} include_leader_percentage={include_leader_percentage} \
                         equivocations_per_authority={equivocations_per_authority}"
                    );
                }
            }
        }
    }
}

/// Multi-leader commits on the v2 fault model, with DAGs where each block links to a
/// minimal quorum of parents, so many leader slots can only be decided by an anchor.
///
/// Nodes receive the same DAG in different orders. They must build the same commits,
/// with the same leaders, while the leader schedule changes every few commits.
///
/// These DAGs are hostile to several leaders per round. Half of the rounds link every block
/// to one authority of the previous round, the leader of the single leader schedule, and
/// nobody else gets a quorum of certificates. A real proposer waits for every leader. So
/// the test is about agreement. Progress is only required from the smaller committees, and
/// with 10 authorities the commits can stop after a few rounds.
#[tokio::test]
async fn test_randomized_dag_multi_leader_decision_sequence() {
    let seed = random_test_seed();
    let mut rng = StdRng::seed_from_u64(seed);
    let num_rounds = 300;

    // (authorities, leaders, equivocations, nodes, progress required)
    for (num_authorities, multi_leader, equivocations_per_authority, num_runs, progress_required) in [
        (4, all_lead(50), 0, 20, true),
        (7, all_lead(40), 0, 10, true),
        (7, all_lead(100), 1, 10, true),
        (10, all_lead(40), 1, 6, false),
        // The allowed leaders lead in groups: 3 of 7 for one round, then 3 of 7 for two
        // rounds drawn from 5 allowed leaders, then 3 of 10 drawn from 7.
        (7, groups_lead(100, 40, 1), 0, 8, true),
        (7, groups_lead(70, 40, 2), 1, 6, false),
        (10, groups_lead(70, 30, 1), 1, 4, false),
    ] {
        let leader_stake_share_pct = multi_leader.leader_stake_share_pct;
        let description = format!("{multi_leader:?}");
        let context = CommitTestFixture::multi_leader_context_with_options(
            num_authorities,
            0,
            Some(6),
            multi_leader,
            4,
        );
        let dag_builder = create_random_dag(
            rng.r#gen(),
            50,
            num_rounds,
            context.clone(),
            RandomDagEquivocationConfig {
                equivocation_rate: 50,
                max_equivocators: usize::MAX,
                equivocations_per_authority,
            },
        );
        let dag = RandomDag::from_blocks(
            context.clone(),
            dag_builder.blocks.values().cloned().collect(),
        );

        tracing::info!(
            "Running multi-leader test with {num_authorities} authorities, {description}, \
             seed {seed}..."
        );
        let commits = run_multi_leader_nodes(&context, &dag, &mut rng, num_runs).await;
        let stats = MultiLeaderStats::new(&context, &commits);
        tracing::info!("{num_authorities} authorities, {description}: {stats:?}");

        // With equal stakes, the lowest scoring authorities are excluded from the leaders
        // while they hold no more than the rest of the stake.
        let num_allowed_leaders =
            num_authorities - num_authorities * (100 - leader_stake_share_pct as usize) / 100;
        assert!(
            stats.max_leaders_per_commit <= num_allowed_leaders,
            "seed {seed}, {description}: {stats:?}"
        );
        if progress_required {
            assert!(
                stats.num_commits >= 20,
                "seed {seed}, {description}: {stats:?}"
            );
            assert!(
                stats.max_leaders_per_commit >= 2,
                "seed {seed}, {description}: {stats:?}"
            );
            assert!(
                stats.indirect_commits > 0,
                "seed {seed}, {description}: {stats:?}"
            );
            assert!(
                stats.indirect_skips > 0,
                "seed {seed}, {description}: {stats:?}"
            );
        }
    }
}

/// Every allowed leader leads every round.
fn all_lead(leader_stake_share_pct: u64) -> MultiLeaderConfig {
    MultiLeaderConfig::new(leader_stake_share_pct)
}

/// The allowed leaders lead in groups which hold `group_stake_share_pct` of stake.
fn groups_lead(
    leader_stake_share_pct: u64,
    group_stake_share_pct: u64,
    rounds_per_group: u32,
) -> MultiLeaderConfig {
    MultiLeaderConfig::new(leader_stake_share_pct).with_rotation(LeaderRotationConfig::new(
        group_stake_share_pct,
        rounds_per_group,
    ))
}

/// Multi-leader commits on the v2 fault model, with transactions, reject votes and
/// equivocating authorities.
///
/// Nodes receive the same DAG in different orders. They must build the same commits and
/// reject the same transactions, which checks that the v2 CommitFinalizer still gives one
/// answer when a commit is built from several leaders.
#[tokio::test]
async fn test_randomized_dag_multi_leader_with_reject_votes() {
    let seed = random_test_seed();
    let mut rng = StdRng::seed_from_u64(seed);

    // (authorities, rounds, leaders, equivocators, runs)
    let cases: Vec<(usize, u32, MultiLeaderConfig, Vec<(u32, u16)>, u32)> = vec![
        (4, 1000, all_lead(50), vec![], 12),
        (4, 1000, all_lead(100), vec![(0, 1)], 12),
        (7, 700, all_lead(40), vec![(0, 2), (1, 1)], 8),
        (10, 400, all_lead(40), vec![(0, 3), (1, 2), (2, 1)], 6),
        // The allowed leaders lead in groups.
        (4, 600, groups_lead(100, 50, 1), vec![(0, 1)], 8),
        (7, 400, groups_lead(100, 40, 2), vec![(0, 2), (1, 1)], 6),
        (
            10,
            300,
            groups_lead(70, 30, 1),
            vec![(0, 3), (1, 2), (2, 1)],
            4,
        ),
    ];
    for (num_authorities, num_rounds, multi_leader, equivocators, num_runs) in cases {
        let description = format!("{multi_leader:?}");
        let context = CommitTestFixture::multi_leader_context_with_options(
            num_authorities,
            0,
            Some(6),
            multi_leader,
            4,
        );
        let config = RandomDagConfig {
            num_authorities,
            num_rounds,
            num_transactions: 5,
            reject_percentage: 10,
            equivocators: equivocators
                .into_iter()
                .map(|(authority, count)| (AuthorityIndex::new_for_test(authority), count))
                .collect(),
        };
        let dag = RandomDag::new(context.clone(), &mut rng, config);

        tracing::info!(
            "Running multi-leader test with reject votes, {num_authorities} authorities, \
             {description}, seed {seed}..."
        );
        let commits = run_multi_leader_nodes(&context, &dag, &mut rng, num_runs).await;
        let stats = MultiLeaderStats::new(&context, &commits);
        tracing::info!("{num_authorities} authorities, {description}: {stats:?}");

        if num_authorities == 4 {
            // Smaller committees commit often enough to require progress.
            assert!(
                stats.num_commits > 20,
                "seed {seed}, {description}: {stats:?}"
            );
            assert!(
                stats.rejected_transactions > 0,
                "seed {seed}, {description}: {stats:?}"
            );
            assert!(
                stats.max_leaders_per_commit > 1,
                "seed {seed}, {description}: {stats:?}"
            );
        }
    }
}

/// Runs `num_runs` nodes with multi-leader commits over the same DAG. Each node receives
/// the blocks in a different order and tries to commit after every block. Returns the
/// finalized commits which all nodes agree on.
async fn run_multi_leader_nodes(
    context: &Arc<Context>,
    dag: &RandomDag,
    rng: &mut StdRng,
    num_runs: u32,
) -> Vec<CommittedSubDag> {
    assert!(context.protocol_config.multi_leader().is_some());
    let mut commit_sequences = vec![];
    for _ in 0..num_runs {
        let mut fixture = CommitTestFixture::new(context.clone());
        let mut finalized_commits = vec![];
        let last_decided = Slot::new_for_test(0, 0);
        for block in dag.random_iter(rng, MAX_STEP) {
            fixture.try_accept_blocks(vec![block]);
            let (finalized, _) = fixture.try_commit(last_decided).await;
            finalized_commits.extend(finalized);
        }
        assert!(fixture.has_no_suspended_blocks());
        commit_sequences.push(finalized_commits);
    }
    assert_commit_sequences_match(commit_sequences)
}

/// What a multi-leader test exercised, to check that it did not pass on an empty run.
#[derive(Debug)]
#[allow(dead_code)]
struct MultiLeaderStats {
    num_commits: usize,
    last_leader_round: u32,
    max_leaders_per_commit: usize,
    average_leaders_per_commit: f64,
    rejected_transactions: usize,
    // Leader slot decisions of all nodes together, from metrics.
    direct_commits: u64,
    direct_skips: u64,
    indirect_commits: u64,
    indirect_skips: u64,
}

impl MultiLeaderStats {
    fn new(context: &Context, commits: &[CommittedSubDag]) -> Self {
        // Blocks in the leader round of a commit are its committed leaders.
        let leaders_per_commit: Vec<usize> = commits
            .iter()
            .map(|c| {
                c.blocks
                    .iter()
                    .filter(|b| b.round() == c.leader.round)
                    .count()
            })
            .collect();
        let decisions = |commit_type: &str| -> u64 {
            context
                .committee
                .authorities()
                .map(|(_, authority)| {
                    context
                        .metrics
                        .node_metrics
                        .committed_leaders_total
                        .with_label_values(&[authority.hostname.as_str(), commit_type])
                        .get()
                })
                .sum()
        };
        Self {
            num_commits: commits.len(),
            last_leader_round: commits.last().map_or(0, |c| c.leader.round),
            max_leaders_per_commit: leaders_per_commit.iter().copied().max().unwrap_or(0),
            average_leaders_per_commit: leaders_per_commit.iter().sum::<usize>() as f64
                / commits.len().max(1) as f64,
            rejected_transactions: commits
                .iter()
                .map(|c| {
                    c.rejected_transactions_by_block
                        .values()
                        .map(|transactions| transactions.len())
                        .sum::<usize>()
                })
                .sum(),
            direct_commits: decisions("direct-commit"),
            direct_skips: decisions("direct-skip"),
            indirect_commits: decisions("indirect-commit"),
            indirect_skips: decisions("indirect-skip"),
        }
    }
}

fn random_test_seed() -> u64 {
    telemetry_subscribers::init_for_testing();
    let mut seed: u64 = rand::thread_rng().r#gen();
    if let Ok(seed_str) = env::var("DAG_TEST_SEED")
        && let Ok(s) = seed_str.parse::<u64>()
    {
        seed = s;
        tracing::info!("Using DAG_TEST_SEED to override random seed: {seed}");
    }
    seed
}
