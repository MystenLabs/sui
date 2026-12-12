// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::signed_info::{SignedHash, SignedInfo};

const CLASS: SignedClass = SignedClass::ConsensusCommit;

fn leaf(index: u64) -> SignedHash {
    let mut bytes = [0x5A; 32];
    bytes[..8].copy_from_slice(&index.to_le_bytes());
    SignedHash(bytes)
}

fn tree_of(num_leaves: u64) -> MerkleAccumulator {
    MerkleAccumulator::from_leaves(&(0..num_leaves).map(leaf).collect::<Vec<_>>())
}

/// The message that a signer with `num_leaves` leaves signs. The witness in these tests is the
/// number of leaves, so the tests can tell which witness the tracker kept.
fn signed(num_leaves: u64) -> SignedInfos {
    SignedInfos::new(1).with(CLASS, tree_of(num_leaves).signed_info())
}

/// Four signers with stake 1 each, and a quorum of 3.
fn tracker() -> TreeTracker<u64> {
    TreeTracker::new(CLASS, vec![1; 4], 3)
}

#[test]
fn entries_at_or_below_the_local_size_are_verified_at_once() {
    let local = tree_of(10);
    let mut tracker = tracker();
    assert_eq!(
        tracker.observe(0, &signed(10), 10, &local),
        Observation::Verified
    );
    assert_eq!(
        tracker.observe(1, &signed(4), 4, &local),
        Observation::Verified
    );
    assert_eq!(tracker.verified_size(0), 10);
    assert_eq!(tracker.verified_size(1), 4);
    // Two signers are below the quorum.
    assert_eq!(tracker.certified_size(), 0);
    assert_eq!(
        tracker.observe(2, &signed(7), 7, &local),
        Observation::Verified
    );
    // The third largest verified size is the certified size.
    assert_eq!(tracker.certified_size(), 4);
    assert_eq!(
        tracker.observe(3, &signed(9), 9, &local),
        Observation::Verified
    );
    assert_eq!(tracker.certified_size(), 7);
    let covering = tracker.witnesses_covering(7);
    assert_eq!(
        covering
            .iter()
            .map(|(signer, tree, witness)| (*signer, tree.num_leaves(), *witness))
            .collect::<Vec<_>>(),
        vec![(0, 10, 10), (2, 7, 7), (3, 9, 9)]
    );
}

#[test]
fn a_smaller_entry_does_not_replace_a_larger_one() {
    let local = tree_of(10);
    let mut tracker = tracker();
    tracker.observe(0, &signed(8), 8, &local);
    assert_eq!(
        tracker.observe(0, &signed(5), 5, &local),
        Observation::Stale
    );
    assert_eq!(
        tracker.observe(0, &signed(8), 8, &local),
        Observation::Stale
    );
    assert_eq!(tracker.verified_size(0), 8);
    assert_eq!(
        tracker.observe(0, &signed(9), 9, &local),
        Observation::Verified
    );
    assert_eq!(tracker.verified_size(0), 9);
}

#[test]
fn entries_above_the_local_size_wait_until_the_local_tree_reaches_them() {
    let mut local = tree_of(5);
    let mut tracker = tracker();
    assert_eq!(
        tracker.observe(0, &signed(7), 7, &local),
        Observation::Pending
    );
    // The smallest and the largest pending entries stay. An entry between them is dropped.
    assert_eq!(
        tracker.observe(0, &signed(9), 9, &local),
        Observation::Pending
    );
    assert_eq!(
        tracker.observe(0, &signed(8), 8, &local),
        Observation::Pending
    );
    assert_eq!(tracker.pending_size(0), Some(7));
    assert_eq!(tracker.latest_pending_size(0), Some(9));
    assert_eq!(
        tracker.observe(0, &signed(6), 6, &local),
        Observation::Pending
    );
    assert_eq!(tracker.pending_size(0), Some(6));
    assert_eq!(tracker.verified_size(0), 0);

    local.append(&leaf(5));
    assert_eq!(
        tracker.on_local_growth(&local),
        vec![(0, Observation::Verified)]
    );
    assert_eq!(tracker.verified_size(0), 6);
    assert_eq!(tracker.pending_size(0), None);
    // The largest entry waits until the local tree reaches it.
    local.append(&leaf(6));
    local.append(&leaf(7));
    assert_eq!(tracker.on_local_growth(&local), vec![]);
    local.append(&leaf(8));
    assert_eq!(
        tracker.on_local_growth(&local),
        vec![(0, Observation::Verified)]
    );
    assert_eq!(tracker.verified_size(0), 9);
    assert_eq!(tracker.latest_pending_size(0), None);
}

/// A signer stops signing at the end of an epoch. Its newest tree is then the only one that covers
/// the last leaves, even when the local tree is behind and holds an older pending entry.
#[test]
fn the_newest_pending_entry_is_verified_after_an_older_one() {
    let mut local = tree_of(2);
    let mut tracker = tracker();
    tracker.observe(0, &signed(4), 4, &local);
    tracker.observe(0, &signed(6), 6, &local);
    tracker.observe(0, &signed(10), 10, &local);
    for index in 2..4 {
        local.append(&leaf(index));
    }
    assert_eq!(
        tracker.on_local_growth(&local),
        vec![(0, Observation::Verified)]
    );
    assert_eq!(tracker.verified_size(0), 4);
    for index in 4..10 {
        local.append(&leaf(index));
    }
    assert_eq!(
        tracker.on_local_growth(&local),
        vec![(0, Observation::Verified)]
    );
    assert_eq!(tracker.verified_size(0), 10);

    // When the local tree reaches both pending entries at once, only the larger one is checked.
    let mut local = tree_of(2);
    tracker.observe(1, &signed(4), 4, &local);
    tracker.observe(1, &signed(8), 8, &local);
    for index in 2..9 {
        local.append(&leaf(index));
    }
    assert_eq!(
        tracker.on_local_growth(&local),
        vec![(1, Observation::Verified)]
    );
    assert_eq!(tracker.verified_size(1), 8);
    assert_eq!(tracker.pending_size(1), None);
}

#[test]
fn a_different_root_is_a_mismatch_and_is_not_used() {
    let local = tree_of(10);
    let mut tracker = tracker();
    let mut other = tree_of(5);
    other.append(&SignedHash([0xFF; 32]));
    let wrong = SignedInfos::new(1).with(CLASS, other.signed_info());
    let observation = tracker.observe(0, &wrong, 6, &local);
    assert_eq!(
        observation,
        Observation::Mismatch {
            signed: other.signed_tree().unwrap(),
            local: local.signed_tree_at(6).unwrap(),
        }
    );
    assert_eq!(tracker.verified_size(0), 0);

    // A wrong pending entry is found when the local tree reaches it.
    let mut local = tree_of(4);
    assert_eq!(tracker.observe(1, &wrong, 6, &local), Observation::Pending);
    local.append(&leaf(4));
    local.append(&leaf(5));
    let results = tracker.on_local_growth(&local);
    assert!(matches!(
        results.as_slice(),
        [(1, Observation::Mismatch { .. })]
    ));
    assert_eq!(tracker.verified_size(1), 0);
}

#[test]
fn other_classes_and_single_hashes_are_absent() {
    let local = tree_of(10);
    let mut tracker = tracker();
    let other_class = SignedInfos::new(1).with(SignedClass::Checkpoint, local.signed_info());
    assert_eq!(
        tracker.observe(0, &other_class, 0, &local),
        Observation::Absent
    );
    let single = SignedInfos::new(1).with(CLASS, SignedInfo::Singular(leaf(0)));
    assert_eq!(tracker.observe(0, &single, 0, &local), Observation::Absent);
    // A tree without leaves covers nothing. Decoding rejects it, and the tracker does not check
    // it if it is built in memory.
    let empty = SignedInfos::new(1).with(
        CLASS,
        SignedInfo::MerkleTree(SignedTree::new(leaf(0), 0, leaf(0))),
    );
    assert_eq!(tracker.observe(0, &empty, 0, &local), Observation::Absent);
    assert_eq!(tracker.verified_size(0), 0);
}

#[test]
fn stake_decides_the_certified_size() {
    let local = tree_of(10);
    // One signer holds the quorum alone.
    let mut tracker = TreeTracker::new(CLASS, vec![5, 1, 1, 1], 6);
    tracker.observe(0, &signed(9), 9, &local);
    assert_eq!(tracker.certified_size(), 0);
    tracker.observe(1, &signed(3), 3, &local);
    assert_eq!(tracker.certified_size(), 3);
    tracker.observe(2, &signed(6), 6, &local);
    assert_eq!(tracker.certified_size(), 6);
}

/// The message of a signer whose tree is the local tree at `num_leaves`.
fn signed_at(local: &MerkleAccumulator, num_leaves: u64) -> SignedInfos {
    let tree = local.signed_tree_at(num_leaves).unwrap();
    SignedInfos::new(1).with(CLASS, SignedInfo::MerkleTree(tree))
}

/// A tree with the first `num_leaves - 1` leaves of `tree_of` and a different last leaf.
fn forked(num_leaves: u64) -> SignedInfos {
    let mut other = tree_of(num_leaves - 1);
    other.append(&SignedHash([0xFF; 32]));
    SignedInfos::new(1).with(CLASS, other.signed_info())
}

#[test]
fn signers_of_one_size_share_one_local_tree() {
    let local = tree_of(10);
    let mut tracker = TreeTracker::new(CLASS, vec![1; 100], 67);
    for signer in 0..100 {
        assert_eq!(
            tracker.observe(signer, &signed(6), 6, &local),
            Observation::Verified
        );
    }
    assert_eq!(tracker.local_trees.len(), 1);
    assert_eq!(tracker.certified_size(), 6);
    // The kept local tree does not hide a different root of the same size.
    assert!(matches!(
        tracker.observe(0, &forked(6), 6, &local),
        Observation::Mismatch { .. }
    ));
}

#[test]
fn the_tracker_keeps_a_bounded_number_of_local_trees() {
    let num_leaves = CACHED_LOCAL_TREES as u64 + 10;
    let local = tree_of(num_leaves);
    let mut tracker = tracker();
    for size in 1..=num_leaves {
        assert_eq!(
            tracker.observe(0, &signed_at(&local, size), size, &local),
            Observation::Verified
        );
    }
    // The trees of the 10 smallest sizes were dropped.
    assert_eq!(tracker.local_trees.len(), CACHED_LOCAL_TREES);
    assert_eq!(tracker.local_trees.first_key_value().unwrap().0, &11);
    // A dropped size is computed again.
    assert_eq!(
        tracker.observe(1, &signed_at(&local, 1), 1, &local),
        Observation::Verified
    );
    assert!(matches!(
        tracker.observe(2, &forked(2), 2, &local),
        Observation::Mismatch { .. }
    ));
    assert_eq!(tracker.local_trees.len(), CACHED_LOCAL_TREES);
}
