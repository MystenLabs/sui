// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Multi-leader commits on the v2 fault model, through Core: block proposal, the commit
//! rule, the leader schedule, commit sync and restart.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use consensus_config::{AuthorityIndex, LeaderRotationConfig, MultiLeaderConfig, Parameters};
use consensus_types::block::Round;
use tokio::time::{sleep, timeout};

use super::*;
use crate::{
    CommitIndex, commit::CommitAPI, leader_schedule_v3::NextCommitLeaderSchedule,
    test_dag_builder::DagBuilder,
};

fn multi_leader_context(
    num_authorities: usize,
    leader_stake_share_pct: u64,
    leader_schedule_update_interval: u32,
) -> Context {
    telemetry_subscribers::init_for_testing();
    let (mut context, _) = Context::new_for_test(num_authorities);
    context
        .protocol_config
        .set_multi_leader_for_testing(Some(MultiLeaderConfig::new(leader_stake_share_pct)));
    context
        .protocol_config
        .set_leader_schedule_update_interval_for_testing(leader_schedule_update_interval);
    assert!(!context.protocol_config.enable_v3());
    context
}

/// Like `multi_leader_context`, with the allowed leaders leading in groups which hold
/// `group_stake_share_pct` of stake, one round per group.
fn leader_groups_context(
    num_authorities: usize,
    leader_stake_share_pct: u64,
    group_stake_share_pct: u64,
    leader_schedule_update_interval: u32,
) -> Context {
    let mut context = multi_leader_context(
        num_authorities,
        leader_stake_share_pct,
        leader_schedule_update_interval,
    );
    context.protocol_config.set_multi_leader_for_testing(Some(
        MultiLeaderConfig::new(leader_stake_share_pct)
            .with_rotation(LeaderRotationConfig::new(group_stake_share_pct, 1)),
    ));
    context
}

fn next_commit_leader_schedule(core: &Core) -> NextCommitLeaderSchedule {
    core.leader_schedule_v3
        .as_ref()
        .expect("LeaderScheduleV3 must be initialized with multi-leader commits")
        .next_commit_leader_schedule()
}

fn allowed_leaders(core: &Core) -> BTreeSet<AuthorityIndex> {
    next_commit_leader_schedule(core)
        .allowed_leaders
        .into_iter()
        .collect()
}

/// Leaders of `round` with the current schedule of the core.
fn leaders_at(core: &Core, round: Round) -> BTreeSet<AuthorityIndex> {
    next_commit_leader_schedule(core)
        .leaders_at(round)
        .iter()
        .copied()
        .collect()
}

fn stored_commits(fixture: &CoreTestFixture) -> Vec<TrustedCommit> {
    fixture.dag_state.write().flush();
    fixture
        .store
        .scan_commits((0..=CommitIndex::MAX).into())
        .unwrap()
}

/// Accepts blocks into the DAG of a core without running Core. As in production, the blocks
/// are first registered for transaction voting, which the commit finalizer reads.
fn accept_blocks(fixture: &CoreTestFixture, blocks: Vec<VerifiedBlock>) {
    fixture
        .transaction_vote_tracker
        .add_voted_blocks(blocks.iter().map(|b| (b.clone(), vec![])).collect());
    fixture.dag_state.write().accept_blocks(blocks);
}

/// Reads what the commit finalizer sent to the commit consumer, and checks that it is
/// `commits` in order with no rejected transaction. The last 3 commits may be missing:
/// a commit which was not decided from local blocks waits for a commit 3 rounds above.
async fn assert_finalized_output(fixture: &mut CoreTestFixture, commits: &[TrustedCommit]) {
    let mut num_finalized = 0;
    for commit in commits {
        let Ok(subdag) = timeout(
            Duration::from_secs(1),
            fixture._commit_output_receiver.recv(),
        )
        .await
        else {
            break;
        };
        let subdag = subdag.expect("The commit finalizer stopped");
        assert_eq!(subdag.commit_ref, commit.reference());
        assert!(subdag.rejected_transactions_by_block.is_empty());
        num_finalized += 1;
    }
    assert!(
        num_finalized + 3 >= commits.len(),
        "Only {num_finalized} of {} commits were finalized",
        commits.len()
    );
}

/// Authors of the blocks in the leader round of a commit, which are its committed leaders.
fn committed_leaders(commit: &TrustedCommit) -> BTreeSet<AuthorityIndex> {
    commit
        .blocks()
        .iter()
        .filter(|block_ref| block_ref.round == commit.leader().round)
        .map(|block_ref| block_ref.author)
        .collect()
}

fn leader_decisions(context: &Context, authority: AuthorityIndex, commit_type: &str) -> u64 {
    context
        .metrics
        .node_metrics
        .committed_leaders_total
        .with_label_values(&[
            context.committee.authority(authority).hostname.as_str(),
            commit_type,
        ])
        .get()
}

/// Runs one round on every core which is not in `crashed`: the core receives the blocks of
/// the previous round, then proposes a block for `round`.
///
/// A core proposes on its own when it holds a block from every leader of the previous
/// round. Otherwise the proposal is forced, which is what the leader timeout does.
/// Returns the proposed blocks and the number of forced proposals.
async fn run_round(
    cores: &mut [CoreTestFixture],
    crashed: &BTreeSet<AuthorityIndex>,
    round: Round,
    last_round_blocks: &[VerifiedBlock],
) -> (Vec<VerifiedBlock>, usize) {
    // Let the minimum round delay pass. The tests run with paused time.
    sleep(Parameters::default().min_round_delay).await;

    let num_authorities = cores.len();
    let mut blocks = Vec::new();
    let mut num_forced = 0;
    for fixture in cores.iter_mut() {
        let own_index = fixture.core.context.own_index;
        if crashed.contains(&own_index) {
            continue;
        }
        fixture.add_blocks(last_round_blocks.to_vec()).unwrap();

        // Every authority reports to have received the previous round from the live ones.
        let rounds: Vec<Round> = (0..num_authorities)
            .map(|i| {
                if crashed.contains(&AuthorityIndex::new_for_test(i as u32)) {
                    0
                } else {
                    round.saturating_sub(1)
                }
            })
            .collect();
        fixture
            .core
            .round_tracker_for_tests()
            .write()
            .update_from_probe(
                vec![rounds.clone(); num_authorities],
                vec![rounds; num_authorities],
            );

        if fixture.core.last_proposed_round() != Some(round) {
            fixture
                .core
                .new_block(round, true)
                .unwrap()
                .unwrap_or_else(|| panic!("{own_index} must propose for round {round}"));
            num_forced += 1;
        }
        let block = fixture.core.last_proposed_block();
        assert_eq!(block.round(), round);
        blocks.push(block);
    }
    (blocks, num_forced)
}

/// Checks that all cores outside of `crashed` stored the same commits, and returns them.
fn assert_same_commits(
    cores: &[CoreTestFixture],
    crashed: &BTreeSet<AuthorityIndex>,
) -> Vec<TrustedCommit> {
    let mut all_commits = cores
        .iter()
        .filter(|fixture| !crashed.contains(&fixture.core.context.own_index))
        .map(stored_commits);
    let commits = all_commits.next().unwrap();
    for other_commits in all_commits {
        assert_eq!(other_commits, commits);
    }
    commits
}

/// Validators propose v2 blocks, wait for every leader of the previous round, and commit
/// each round once with all its leaders, while the set of leaders changes every 5 commits.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn cores_commit_every_round_with_all_its_leaders() {
    const NUM_AUTHORITIES: usize = 7;
    const NUM_ROUNDS: Round = 40;

    // Leaders must hold 40% of stake, so 3 of 7 authorities lead a round.
    let context = multi_leader_context(NUM_AUTHORITIES, 40, 5);
    let mut cores = create_cores(context, vec![1; NUM_AUTHORITIES]).await;
    let no_crash = BTreeSet::new();
    let first_leaders = allowed_leaders(&cores[0].core);
    assert_eq!(first_leaders.len(), 3);

    let mut last_round_blocks = Vec::new();
    for round in 1..=NUM_ROUNDS {
        let (blocks, num_forced) =
            run_round(&mut cores, &no_crash, round, &last_round_blocks).await;
        assert_eq!(num_forced, 0, "no leader is missing in round {round}");
        // Every block links to the whole previous round, leaders included.
        for block in &blocks {
            assert_eq!(block.ancestors().len(), NUM_AUTHORITIES);
            assert!(matches!(&**block, crate::block::Block::V2(_)));
        }
        last_round_blocks = blocks;
    }

    // A round is committed when the core holds a quorum of blocks two rounds above it.
    // The cores hold their own block of the last round only.
    let commits = assert_same_commits(&cores, &no_crash);
    assert_eq!(commits.len(), NUM_ROUNDS as usize - 3);
    let mut all_leaders = BTreeSet::new();
    for (i, commit) in commits.iter().enumerate() {
        assert_eq!(commit.index(), i as CommitIndex + 1);
        assert_eq!(commit.leader().round, i as Round + 1);
        let leaders = committed_leaders(commit);
        assert_eq!(
            leaders.len(),
            3,
            "commit {} has leaders {leaders:?}",
            commit.index()
        );
        all_leaders.extend(leaders);
    }
    // The first 5 commits use the leaders chosen at the start of the epoch.
    for commit in &commits[..5] {
        assert_eq!(committed_leaders(commit), first_leaders);
    }
    // All authorities perform the same, so later schedules bring other leaders in.
    assert!(
        all_leaders.len() > 3,
        "leaders never changed: {all_leaders:?}"
    );

    // Every commit goes through the v2 finalizer to the commit consumer, in order.
    for fixture in cores.iter_mut() {
        for commit in &commits {
            let subdag = timeout(
                Duration::from_secs(5),
                fixture._commit_output_receiver.recv(),
            )
            .await
            .expect("Timed out waiting for a finalized commit")
            .unwrap();
            assert_eq!(subdag.commit_ref, commit.reference());
            assert!(subdag.rejected_transactions_by_block.is_empty());
        }
    }
}

/// A leader which stops proposing is skipped by a quorum of blames, without holding its
/// rounds back. The others wait for it up to the leader timeout, until its score drops and
/// the schedule replaces it.
///
/// The schedule is updated every 5 commits, and here commit N is for round N. The leader
/// crashes after round 13, when core 0 has applied the update at commit 10. So it stays a
/// leader for rounds 14 and 15 at least, without a block in either.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn crashed_leader_is_skipped_then_replaced() {
    const NUM_AUTHORITIES: usize = 7;
    const CRASH_AFTER_ROUND: Round = 13;
    const NUM_ROUNDS: Round = 60;

    let context = multi_leader_context(NUM_AUTHORITIES, 40, 5);
    let mut cores = create_cores(context, vec![1; NUM_AUTHORITIES]).await;
    let mut crashed = BTreeSet::new();
    let mut crashed_leader = None;

    let mut last_round_blocks = Vec::new();
    let mut num_forced_by_round = Vec::new();
    for round in 1..=NUM_ROUNDS {
        if round == CRASH_AFTER_ROUND + 1 {
            assert_eq!(cores[0].dag_state.read().last_commit_index(), 10);
            // Crash an authority which leads at this point, but never core 0.
            let leader = allowed_leaders(&cores[0].core)
                .into_iter()
                .find(|leader| leader.value() != 0)
                .unwrap();
            crashed.insert(leader);
            crashed_leader = Some(leader);
        }
        let (blocks, num_forced) = run_round(&mut cores, &crashed, round, &last_round_blocks).await;
        num_forced_by_round.push(num_forced);
        last_round_blocks = blocks;
    }
    let crashed_leader = crashed_leader.unwrap();
    let context = cores[0].core.context.clone();

    // Rounds keep being committed, by the leaders which are left.
    let commits = assert_same_commits(&cores, &crashed);
    assert_eq!(commits.len(), NUM_ROUNDS as usize - 3);
    for (i, commit) in commits.iter().enumerate() {
        assert_eq!(commit.leader().round, i as Round + 1);
        let leaders = committed_leaders(commit);
        assert!(!leaders.is_empty());
        if commit.leader().round > CRASH_AFTER_ROUND {
            assert!(!leaders.contains(&crashed_leader));
        }
    }

    // The slots of the crashed leader are skipped with the direct rule, so no round waited
    // for an anchor block. The metrics are shared by the cores, and each of the 6 live
    // cores skipped the leader in rounds 14 and 15 at least.
    assert!(leader_decisions(&context, crashed_leader, "direct-skip") >= 2 * 6);
    for (authority, _) in context.committee.authorities() {
        assert_eq!(leader_decisions(&context, authority, "indirect-skip"), 0);
        assert_eq!(leader_decisions(&context, authority, "indirect-commit"), 0);
    }

    // Nobody waited for a leader up to the round after the crash, which builds on the last
    // block of the crashed leader. The round after that had to be forced on every core.
    let num_live = NUM_AUTHORITIES - 1;
    assert_eq!(
        num_forced_by_round[..=CRASH_AFTER_ROUND as usize]
            .iter()
            .sum::<usize>(),
        0
    );
    assert_eq!(
        num_forced_by_round[CRASH_AFTER_ROUND as usize + 1],
        num_live
    );
    // Then the schedule dropped it, and nobody waits for it any more.
    for fixture in &cores {
        if fixture.core.context.own_index != crashed_leader {
            assert!(!allowed_leaders(&fixture.core).contains(&crashed_leader));
        }
    }
    assert_eq!(
        num_forced_by_round[NUM_ROUNDS as usize - 10..]
            .iter()
            .sum::<usize>(),
        0
    );
}

/// The reason the leaders must hold more stake than can be faulty.
///
/// With 10 authorities up to 3 can be faulty. Here the leaders hold 30% of stake, so there
/// are 3 of them, and all 3 crash. The 7 authorities left are a quorum and rounds advance.
/// But every round has all its leaders skipped, so no round is committed. The schedule
/// only changes on commits, so the crashed leaders are never replaced.
///
/// The rounds in which the leaders still proposed are committed after the crash. The crash
/// is placed so that these commits do not reach the next schedule update, at commit 15.
/// In this test all scores are equal, so an update would pick 3 leaders at random. On a
/// real network the crashed leaders would keep their scores and stay leaders.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn commits_stop_when_all_leaders_crash() {
    const NUM_AUTHORITIES: usize = 10;
    const CRASH_AFTER_ROUND: Round = 14;
    const NUM_ROUNDS: Round = 50;

    let context = multi_leader_context(NUM_AUTHORITIES, 30, 5);
    let mut cores = create_cores(context, vec![1; NUM_AUTHORITIES]).await;
    let mut crashed = BTreeSet::new();

    let mut last_round_blocks = Vec::new();
    for round in 1..=NUM_ROUNDS {
        if round == CRASH_AFTER_ROUND + 1 {
            crashed = allowed_leaders(&cores[0].core);
            assert_eq!(crashed.len(), 3);
        }
        let (blocks, _) = run_round(&mut cores, &crashed, round, &last_round_blocks).await;
        assert_eq!(blocks.len(), NUM_AUTHORITIES - crashed.len());
        last_round_blocks = blocks;
    }

    // Rounds advanced to the end, but the last commit is for the last round in which the
    // leaders proposed.
    let commits = assert_same_commits(&cores, &crashed);
    assert_eq!(commits.len(), CRASH_AFTER_ROUND as usize);
    assert_eq!(commits.last().unwrap().leader().round, CRASH_AFTER_ROUND);
    for fixture in &cores {
        if !crashed.contains(&fixture.core.context.own_index) {
            assert_eq!(fixture.core.last_proposed_round(), Some(NUM_ROUNDS));
            // The crashed authorities are still the only leaders.
            assert_eq!(allowed_leaders(&fixture.core), crashed);
        }
    }
}

/// The counterpart of `commits_stop_when_all_leaders_crash`, with leader groups.
///
/// With 10 authorities up to 3 can be faulty. 7 authorities are allowed to lead, in groups
/// of 3, and all 3 leaders of one group crash. Their round is not committed. But the next
/// round belongs to another group, whose leaders are committed. So commits go on, the
/// scores of the crashed authorities fall behind, and the schedule drops them.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn commits_continue_when_a_leader_group_crashes() {
    const NUM_AUTHORITIES: usize = 10;
    const CRASH_AFTER_ROUND: Round = 14;
    const NUM_ROUNDS: Round = 50;

    let context = leader_groups_context(NUM_AUTHORITIES, 70, 30, 5);
    let mut cores = create_cores(context, vec![1; NUM_AUTHORITIES]).await;
    let mut crashed = BTreeSet::new();

    let mut last_round_blocks = Vec::new();
    for round in 1..=NUM_ROUNDS {
        if round == CRASH_AFTER_ROUND + 1 {
            // Commit N is for round N so far, and the cores are at commit 11. The schedule
            // they hold applies up to commit 15, so it tells who leads this round.
            assert_eq!(cores[0].dag_state.read().last_commit_index(), 11);
            crashed = leaders_at(&cores[0].core, round);
            assert_eq!(crashed.len(), 3);
        }
        let (blocks, _) = run_round(&mut cores, &crashed, round, &last_round_blocks).await;
        assert_eq!(blocks.len(), NUM_AUTHORITIES - crashed.len());
        last_round_blocks = blocks;
    }

    let commits = assert_same_commits(&cores, &crashed);
    let leader_rounds: Vec<Round> = commits.iter().map(|c| c.leader().round).collect();
    // The round of the crashed group has no commit, and the round after it has one.
    assert!(!leader_rounds.contains(&(CRASH_AFTER_ROUND + 1)));
    assert!(leader_rounds.contains(&(CRASH_AFTER_ROUND + 2)));
    // Commits reach the end of the run. A round is committed 3 rounds later at most here.
    assert!(
        *leader_rounds.last().unwrap() >= NUM_ROUNDS - 4,
        "commits stopped at round {:?}",
        leader_rounds.last()
    );
    // Few rounds are lost: only the ones whose leaders had all crashed, before the
    // schedule dropped them.
    let num_rounds_without_commit = *leader_rounds.last().unwrap() as usize - commits.len();
    assert!(
        (1..=6).contains(&num_rounds_without_commit),
        "{num_rounds_without_commit} rounds have no commit: {leader_rounds:?}"
    );
    for commit in &commits {
        let leaders = committed_leaders(commit);
        assert!(!leaders.is_empty());
        if commit.leader().round > CRASH_AFTER_ROUND {
            assert!(leaders.is_disjoint(&crashed));
        }
    }
    for fixture in &cores {
        if !crashed.contains(&fixture.core.context.own_index) {
            assert_eq!(fixture.core.last_proposed_round(), Some(NUM_ROUNDS));
            // The schedule dropped the crashed authorities.
            assert!(allowed_leaders(&fixture.core).is_disjoint(&crashed));
        }
    }
}

/// With leader groups, a core waits for the leaders of the previous round only, and every
/// round is committed with the group whose turn it is.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn cores_commit_every_round_with_its_leader_group() {
    const NUM_AUTHORITIES: usize = 7;
    const NUM_ROUNDS: Round = 40;

    // All 7 authorities are allowed to lead, in groups of 3 (at least 40% of stake).
    let context = leader_groups_context(NUM_AUTHORITIES, 100, 40, 5);
    let mut cores = create_cores(context, vec![1; NUM_AUTHORITIES]).await;
    let no_crash = BTreeSet::new();
    let first_schedule = next_commit_leader_schedule(&cores[0].core);
    assert_eq!(first_schedule.num_leaders(), NUM_AUTHORITIES);
    assert_eq!(first_schedule.leader_groups.len(), 3);

    let mut last_round_blocks = Vec::new();
    for round in 1..=NUM_ROUNDS {
        let (blocks, num_forced) =
            run_round(&mut cores, &no_crash, round, &last_round_blocks).await;
        assert_eq!(num_forced, 0, "no leader is missing in round {round}");
        last_round_blocks = blocks;
    }

    let commits = assert_same_commits(&cores, &no_crash);
    assert_eq!(commits.len(), NUM_ROUNDS as usize - 3);
    let mut all_leaders = BTreeSet::new();
    for (i, commit) in commits.iter().enumerate() {
        assert_eq!(commit.index(), i as CommitIndex + 1);
        assert_eq!(commit.leader().round, i as Round + 1);
        let leaders = committed_leaders(commit);
        assert_eq!(
            leaders.len(),
            3,
            "commit {} has leaders {leaders:?}",
            commit.index()
        );
        // The schedule is updated every 5 commits. All authorities stay allowed, so the
        // groups stay the ones of the start of the epoch.
        let expected: BTreeSet<_> = first_schedule
            .leaders_at(commit.leader().round)
            .iter()
            .copied()
            .collect();
        assert_eq!(leaders, expected);
        if i < 3 {
            all_leaders.extend(leaders);
        }
    }
    // One turn of the three groups is every allowed leader.
    assert_eq!(all_leaders.len(), NUM_AUTHORITIES);

    // Every commit goes through the v2 finalizer to the commit consumer, in order.
    for fixture in cores.iter_mut() {
        assert_finalized_output(fixture, &commits).await;
    }
}

/// A core which restarts recovers the leader schedule from its store, and then builds the
/// same commits as a core which did not restart.
#[tokio::test]
async fn restarted_core_builds_the_same_commits() {
    check_restarted_core_builds_the_same_commits(multi_leader_context(7, 40, 5)).await;
}

#[tokio::test]
async fn restarted_core_builds_the_same_commits_with_leader_groups() {
    check_restarted_core_builds_the_same_commits(leader_groups_context(7, 100, 40, 5)).await;
}

async fn check_restarted_core_builds_the_same_commits(context: Context) {
    const NUM_AUTHORITIES: usize = 7;
    const ROUNDS_BEFORE_RESTART: Round = 20;
    const NUM_ROUNDS: Round = 34;

    let context = context.with_parameters(Parameters {
        sync_last_known_own_block_timeout: Duration::from_millis(2_000),
        ..Default::default()
    });
    let stakes = vec![1; NUM_AUTHORITIES];
    let own_index = AuthorityIndex::new_for_test(0);

    let mut reference =
        CoreTestFixture::new(context.clone(), stakes.clone(), own_index, true).await;
    let mut dag_builder = DagBuilder::new(reference.core.context.clone());
    dag_builder.layers(1..=NUM_ROUNDS).build();

    // The reference core receives the first part of the DAG, then the rest.
    accept_blocks(&reference, dag_builder.blocks(1..=ROUNDS_BEFORE_RESTART));
    let reference_first = reference.core.try_commit_v3().unwrap();
    assert_eq!(reference_first.len(), ROUNDS_BEFORE_RESTART as usize - 2);
    let schedule_before_restart = reference
        .core
        .leader_schedule_v3
        .as_ref()
        .unwrap()
        .next_commit_leader_schedule();
    accept_blocks(
        &reference,
        dag_builder.blocks(ROUNDS_BEFORE_RESTART + 1..=NUM_ROUNDS),
    );
    let reference_second = reference.core.try_commit_v3().unwrap();
    assert_eq!(
        reference_second.len(),
        (NUM_ROUNDS - ROUNDS_BEFORE_RESTART) as usize
    );

    // The other core commits the first part, is dropped, and recovers from its store.
    let store = Arc::new(MemStore::new());
    {
        let mut fixture = CoreTestFixture::new_with_store(
            context.clone(),
            stakes.clone(),
            own_index,
            true,
            store.clone(),
        )
        .await;
        accept_blocks(&fixture, dag_builder.blocks(1..=ROUNDS_BEFORE_RESTART));
        assert_eq!(fixture.core.try_commit_v3().unwrap(), reference_first);
        // The finalizer flushes the commits it has sent out. Wait for it, so that the
        // restart finds a store with commits which are finalized and commits which are not.
        let first_commits = stored_commits(&fixture);
        assert_finalized_output(&mut fixture, &first_commits).await;
        fixture.core.stop().await;
    }
    let mut restarted =
        CoreTestFixture::new_with_store(context, stakes, own_index, true, store).await;
    assert_eq!(
        restarted.dag_state.read().last_commit_index(),
        reference_first.len() as CommitIndex
    );
    // No CommitInfo is written with multi-leader commits, and recovery must not need it.
    assert_eq!(restarted.dag_state.read().scoring_subdags_count(), 0);
    let recovered_schedule = restarted
        .core
        .leader_schedule_v3
        .as_ref()
        .unwrap()
        .next_commit_leader_schedule();
    assert_eq!(
        recovered_schedule.next_commit_index,
        schedule_before_restart.next_commit_index
    );
    assert_eq!(
        recovered_schedule.min_next_leader_round,
        schedule_before_restart.min_next_leader_round
    );
    assert_eq!(
        recovered_schedule.allowed_leaders,
        schedule_before_restart.allowed_leaders
    );
    assert!(recovered_schedule.has_same_leaders(&schedule_before_restart));

    accept_blocks(
        &restarted,
        dag_builder.blocks(ROUNDS_BEFORE_RESTART + 1..=NUM_ROUNDS),
    );
    let restarted_second = restarted.core.try_commit_v3().unwrap();
    assert_eq!(restarted_second, reference_second);
    let all_commits = stored_commits(&reference);
    assert_eq!(stored_commits(&restarted), all_commits);

    // After the restart the commit consumer is sent every commit again, from the first.
    assert_finalized_output(&mut restarted, &all_commits).await;
    assert_finalized_output(&mut reference, &all_commits).await;
}

/// A core which is behind receives multi-leader commits through commit sync, rebuilds the
/// same sub-dags and leader schedule from them, and continues with the local commit rule.
#[tokio::test]
async fn synced_core_continues_from_certified_commits() {
    check_synced_core_continues_from_certified_commits(multi_leader_context(7, 40, 5)).await;
}

#[tokio::test]
async fn synced_core_continues_from_certified_commits_with_leader_groups() {
    check_synced_core_continues_from_certified_commits(leader_groups_context(7, 100, 40, 5)).await;
}

async fn check_synced_core_continues_from_certified_commits(context: Context) {
    const NUM_AUTHORITIES: usize = 7;
    const SYNCED_ROUNDS: Round = 14;
    const NUM_ROUNDS: Round = 24;

    let context = context.with_parameters(Parameters {
        sync_last_known_own_block_timeout: Duration::from_millis(2_000),
        ..Default::default()
    });
    let stakes = vec![1; NUM_AUTHORITIES];
    let own_index = AuthorityIndex::new_for_test(0);

    let mut source = CoreTestFixture::new(context.clone(), stakes.clone(), own_index, true).await;
    let mut receiver = CoreTestFixture::new(context, stakes, own_index, true).await;

    let mut dag_builder = DagBuilder::new(source.core.context.clone());
    dag_builder.layers(1..=NUM_ROUNDS).build();
    accept_blocks(&source, dag_builder.blocks(1..=SYNCED_ROUNDS));
    let source_subdags = source.core.try_commit_v3().unwrap();
    assert_eq!(source_subdags.len(), SYNCED_ROUNDS as usize - 2);
    let source_commits = stored_commits(&source);
    assert!(
        source_commits
            .iter()
            .all(|c| committed_leaders(c).len() == 3)
    );

    // The receiver has no block yet. The certified commits bring their own blocks.
    let certified_commits = source_commits
        .iter()
        .zip_eq(source_subdags.iter())
        .map(|(commit, subdag)| {
            CertifiedCommit::new_certified(commit.clone(), subdag.blocks.clone())
        })
        .collect::<Vec<_>>();
    // CommitSyncer registers the blocks of certified commits for transaction voting.
    receiver.transaction_vote_tracker.add_voted_blocks(
        dag_builder
            .blocks(1..=SYNCED_ROUNDS)
            .into_iter()
            .map(|b| (b, vec![]))
            .collect(),
    );
    let receiver_subdags = receiver
        .core
        .process_certified_commits(certified_commits)
        .unwrap();
    assert_eq!(receiver_subdags.len(), source_subdags.len());
    for (receiver_subdag, source_subdag) in receiver_subdags.iter().zip_eq(source_subdags.iter()) {
        assert!(!receiver_subdag.decided_with_local_blocks);
        assert_eq!(receiver_subdag.commit_ref, source_subdag.commit_ref);
        assert_eq!(receiver_subdag.blocks, source_subdag.blocks);
    }
    assert_eq!(
        allowed_leaders(&receiver.core),
        allowed_leaders(&source.core)
    );
    assert!(
        next_commit_leader_schedule(&receiver.core)
            .has_same_leaders(&next_commit_leader_schedule(&source.core))
    );
    assert_eq!(stored_commits(&receiver), source_commits);

    // Both receive the rest of the DAG and must build the same commits from it.
    accept_blocks(&source, dag_builder.blocks(SYNCED_ROUNDS + 1..=NUM_ROUNDS));
    accept_blocks(&receiver, dag_builder.blocks(1..=NUM_ROUNDS));
    let source_continuation = source.core.try_commit_v3().unwrap();
    let receiver_continuation = receiver.core.try_commit_v3().unwrap();
    assert_eq!(
        source_continuation.len(),
        (NUM_ROUNDS - SYNCED_ROUNDS) as usize
    );
    assert_eq!(receiver_continuation, source_continuation);
    let all_commits = stored_commits(&source);
    assert_eq!(stored_commits(&receiver), all_commits);

    // Both finalizers output the commits. The source decided all of them from its own
    // blocks, the receiver got the first ones through commit sync.
    assert_finalized_output(&mut source, &all_commits).await;
    assert_finalized_output(&mut receiver, &all_commits).await;
}
