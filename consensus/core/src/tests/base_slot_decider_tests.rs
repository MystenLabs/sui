// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use parking_lot::RwLock;

use crate::{
    base_slot_decider::BaseSlotDecider,
    block::{BlockAPI, Slot},
    commit::{DecidedLeader, LeaderStatus},
    commit_test_fixture::CommitTestFixture,
    context::Context,
    dag_state::DagState,
    leader_schedule::{LeaderSchedule, LeaderSwapTable},
    storage::mem_store::MemStore,
    test_dag::{RandomDagEquivocationConfig, create_random_dag},
    universal_committer::universal_committer_builder::UniversalCommitterBuilder,
};

/// Every round must be handled by the pipeline stage whose waves start at that round, so
/// that votes are read one round above the leader and certificates two rounds above.
#[tokio::test]
async fn committer_waves_start_at_the_leader_round() {
    let context = Arc::new(Context::new_for_test(4).0);
    let dag_state = Arc::new(RwLock::new(DagState::new(
        context.clone(),
        Arc::new(MemStore::new()),
    )));
    let decider = BaseSlotDecider::new(context, dag_state);

    for leader_round in 1..=30 {
        let committer = decider.committer(leader_round);
        let wave = committer.wave_number(leader_round);
        assert_eq!(committer.leader_round(wave), leader_round);
        assert_eq!(committer.decision_round(wave), leader_round + 2);
    }
}

/// With one leader per round, deciding slot by slot with BaseSlotDecider must give the
/// decisions of UniversalCommitter, which is what commits on mainnet: the same blocks,
/// the same skips, and through the same rule (direct or indirect).
#[tokio::test]
async fn decisions_match_universal_committer() {
    telemetry_subscribers::init_for_testing();
    const NUM_AUTHORITIES: usize = 7;
    const NUM_ROUNDS: u32 = 300;

    let mut num_direct_commits = 0;
    let mut num_direct_skips = 0;
    let mut num_indirect_commits = 0;
    let mut num_indirect_skips = 0;

    for seed in 0..40u64 {
        // Half of the DAGs also have up to 2 authorities which equivocate.
        let equivocation_config = if seed % 2 == 0 {
            RandomDagEquivocationConfig::default()
        } else {
            RandomDagEquivocationConfig {
                equivocation_rate: 50,
                max_equivocators: usize::MAX,
                equivocations_per_authority: 1,
            }
        };
        let include_leader_percentage = [30, 50, 70, 90][(seed / 2 % 4) as usize];

        let context = CommitTestFixture::context_with_options(NUM_AUTHORITIES, 0, Some(60));
        let dag_builder = create_random_dag(
            seed,
            include_leader_percentage,
            NUM_ROUNDS,
            context.clone(),
            equivocation_config,
        );
        let dag_state = Arc::new(RwLock::new(DagState::new(
            context.clone(),
            Arc::new(MemStore::new()),
        )));
        dag_state
            .write()
            .accept_blocks(dag_builder.blocks.values().cloned().collect());

        let leader_schedule = Arc::new(LeaderSchedule::new(
            context.clone(),
            LeaderSwapTable::default(),
        ));
        let universal_committer =
            UniversalCommitterBuilder::new(context.clone(), leader_schedule, dag_state.clone())
                .with_pipeline(true)
                .build();
        let expected = universal_committer.try_decide(Slot::new_for_test(0, 0));
        assert!(
            expected.len() > NUM_ROUNDS as usize / 2,
            "seed {seed}: only {} leaders decided",
            expected.len()
        );

        let decider = BaseSlotDecider::new(context.clone(), dag_state.clone());
        let mut num_without_anchor = 0;
        for (i, expected_leader) in expected.iter().enumerate() {
            let slot = expected_leader.slot();
            let mut status = decider
                .try_direct_decide_round(slot.round, &[slot])
                .pop()
                .unwrap();
            let direct = status.is_decided();
            if !direct {
                // The anchor is the first committed leader at least 3 rounds above.
                let anchor = expected[i + 1..].iter().find_map(|leader| match leader {
                    DecidedLeader::Commit(block, _)
                        if block.round() >= slot.round + BaseSlotDecider::INDIRECT_COMMIT_DEPTH =>
                    {
                        Some(block.clone())
                    }
                    _ => None,
                });
                let Some(anchor) = anchor else {
                    // UniversalCommitter only returns the decided prefix. The anchor of one
                    // of its last leaders can be after an undecided leader, so outside of it.
                    num_without_anchor += 1;
                    continue;
                };
                status = decider.try_indirect_decide(&anchor, &[slot]).pop().unwrap();
            }

            match (&status, expected_leader) {
                (
                    LeaderStatus::Commit(block),
                    DecidedLeader::Commit(expected_block, expected_direct),
                ) => {
                    assert_eq!(
                        block.reference(),
                        expected_block.reference(),
                        "seed {seed}: different block committed at {slot}"
                    );
                    assert_eq!(
                        direct, *expected_direct,
                        "seed {seed}: {slot} committed through a different rule"
                    );
                    if direct {
                        num_direct_commits += 1;
                    } else {
                        num_indirect_commits += 1;
                    }
                }
                (LeaderStatus::Skip(skipped_slot), DecidedLeader::Skip(expected_slot)) => {
                    assert_eq!(skipped_slot, expected_slot);
                    if direct {
                        num_direct_skips += 1;
                    } else {
                        num_indirect_skips += 1;
                    }
                }
                _ => panic!(
                    "seed {seed}: decision mismatch at {slot}: {status} vs {expected_leader:?}"
                ),
            }
        }
        // Only the last 3 rounds of the prefix can have their anchor outside of it.
        assert!(
            num_without_anchor <= 3,
            "seed {seed}: {num_without_anchor} leaders could not be compared"
        );
    }

    tracing::info!(
        "Compared {num_direct_commits} direct commits, {num_direct_skips} direct skips, \
         {num_indirect_commits} indirect commits, {num_indirect_skips} indirect skips"
    );
    // The DAGs must exercise every kind of decision for the comparison to mean something.
    assert!(num_direct_commits > 0);
    assert!(num_direct_skips > 0);
    assert!(num_indirect_commits > 0);
    assert!(num_indirect_skips > 0);
}

/// The rule which decides all slots of a round in one pass must give the answers of
/// BaseCommitter, for the direct rule and for the indirect rule.
///
/// Every authority is treated as a leader of every round, and every block as a possible
/// anchor. The DAGs grow one block at a time and the rules are compared after each block,
/// so they are also compared on rounds which are not complete yet.
#[tokio::test]
async fn one_pass_rule_matches_base_committer() {
    use rand::{SeedableRng as _, rngs::StdRng, seq::SliceRandom as _};

    use crate::commit_test_fixture::{RandomDag, RandomDagConfig};

    telemetry_subscribers::init_for_testing();
    const NUM_ROUNDS: u32 = 60;

    let mut num_commits = 0;
    let mut num_skips = 0;
    let mut num_undecided = 0;
    let mut num_indirect_commits = 0;
    let mut num_indirect_skips = 0;

    for seed in 0..24u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        let num_authorities = [4, 7, 10][(seed % 3) as usize];
        let context = CommitTestFixture::context_with_options(num_authorities, 0, Some(60));

        // Two generators with different shapes. The first links every block to a minimal
        // quorum of parents, and half of the seeds add equivocating authorities. The second
        // adds weak links to older blocks and lets rounds have a quorum of blocks only.
        let mut blocks: Vec<_> = if seed % 2 == 0 {
            let equivocation_config = if seed % 4 == 0 {
                RandomDagEquivocationConfig::default()
            } else {
                RandomDagEquivocationConfig {
                    equivocation_rate: 50,
                    max_equivocators: usize::MAX,
                    equivocations_per_authority: 2,
                }
            };
            create_random_dag(seed, 70, NUM_ROUNDS, context.clone(), equivocation_config)
                .blocks
                .values()
                .cloned()
                .collect()
        } else {
            let config = RandomDagConfig {
                num_authorities,
                num_rounds: NUM_ROUNDS,
                num_transactions: 0,
                reject_percentage: 0,
                equivocators: vec![(crate::block::Slot::new_for_test(0, 0).authority, 1)],
            };
            RandomDag::new(context.clone(), &mut rng, config).blocks
        };
        // Blocks arrive round by round, in a random order within the round.
        blocks.shuffle(&mut rng);
        blocks.sort_by_key(|b| b.round());
        blocks.retain(|b| b.round() > 0);

        let dag_state = Arc::new(RwLock::new(DagState::new(
            context.clone(),
            Arc::new(MemStore::new()),
        )));
        // The comparison with `BaseCommitter` happens in the decider. It is off by default in
        // builds without debug assertions, and this test must compare in those builds too.
        let mut decider = BaseSlotDecider::new(context.clone(), dag_state.clone());
        decider.set_cross_check(true);
        let slots_at = |round: u32| -> Vec<Slot> {
            context
                .committee
                .authorities()
                .map(|(authority, _)| Slot::new(round, authority))
                .collect()
        };

        for block in blocks {
            let round = block.round();
            dag_state.write().accept_block(block.clone());

            // The block can be a vote or a certificate for the two rounds below it.
            for leader_round in [round.saturating_sub(1), round.saturating_sub(2)] {
                if leader_round == 0 {
                    continue;
                }
                for status in decider.try_direct_decide_round(leader_round, &slots_at(leader_round))
                {
                    match status {
                        LeaderStatus::Commit(_) => num_commits += 1,
                        LeaderStatus::Skip(_) => num_skips += 1,
                        LeaderStatus::Undecided(_) => num_undecided += 1,
                    }
                }
            }
            // And it can be the anchor of the rounds at least 3 below it.
            for depth in [3, 4, 6] {
                let Some(leader_round) = round.checked_sub(depth).filter(|r| *r > 0) else {
                    continue;
                };
                for status in decider.try_indirect_decide(&block, &slots_at(leader_round)) {
                    match status {
                        LeaderStatus::Commit(_) => num_indirect_commits += 1,
                        LeaderStatus::Skip(_) => num_indirect_skips += 1,
                        LeaderStatus::Undecided(_) => panic!("The indirect rule always decides"),
                    }
                }
            }
        }
    }

    tracing::info!(
        "Compared direct decisions: {num_commits} commits, {num_skips} skips, {num_undecided} \
         undecided. Indirect decisions: {num_indirect_commits} commits, {num_indirect_skips} skips"
    );
    assert!(num_commits > 0);
    assert!(num_skips > 0);
    assert!(num_undecided > 0);
    assert!(num_indirect_commits > 0);
    assert!(num_indirect_skips > 0);
}
