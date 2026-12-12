// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checks the trees that a committee signs against a local tree of the same leaves.
//!
//! Each signer signs a tree of one [`SignedClass`] many times, and the tree grows between
//! signatures. Honest signers have the same leaves in the same order, so a signed tree is correct
//! when its root equals the root of the local tree at the same number of leaves.
//!
//! [`TreeTracker`] keeps up to three entries per signer:
//!
//! - The verified entry with the most leaves, and the witness that carried it. Sizes can go down,
//!   for example when a signer lost its database and signs a smaller tree until it catches up, so
//!   a smaller verified entry never replaces a larger one.
//! - The smallest and the largest pending entry, when the signer's tree is larger than the local
//!   tree. A tracker that is always behind the signer would never verify an entry of that signer
//!   if newer entries replaced the smallest one. The largest one is the newest tree of the
//!   signer. A signer stops signing at the end of an epoch, so its largest entry may be the only
//!   one that covers the last leaves of the epoch.
//!
//! The verified entries of signers with a quorum of stake certify every leaf below the smallest
//! of their sizes.
//!
//! Each check needs the root of the local tree at the signed size, and computing it hashes about
//! lg(size) nodes. Honest signers sign the same few recent sizes, so the tracker keeps the local
//! trees of the sizes it checked last and computes each root once, not once per signer.

use std::collections::BTreeMap;

use crate::merkle_accumulator::MerkleAccumulator;
use crate::signed_info::{SignedClass, SignedInfos, SignedTree};

#[cfg(test)]
#[path = "unit_tests/tree_tracker_tests.rs"]
mod tree_tracker_tests;

/// The number of local trees that a tracker keeps. Signers that lag behind sign older sizes. At
/// about 17 commits per second, 1,024 sizes cover a lag of about one minute.
const CACHED_LOCAL_TREES: usize = 1024;

/// What the tracker did with one signed entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Observation {
    /// The witness does not sign a tree of the tracked class.
    Absent,
    /// The entry equals the local tree at its size, and it is now the signer's verified entry.
    Verified,
    /// The entry equals the local tree, but the signer already has a verified entry at least as
    /// large.
    Stale,
    /// The entry is larger than the local tree. It is kept if it is the signer's smallest or
    /// largest such entry.
    Pending,
    /// The entry differs from the local tree at its size.
    Mismatch {
        signed: SignedTree,
        local: SignedTree,
    },
}

impl Observation {
    /// A short name of the result, for metric labels.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Verified => "verified",
            Self::Stale => "stale",
            Self::Pending => "pending",
            Self::Mismatch { .. } => "mismatch",
        }
    }
}

#[derive(Clone)]
struct Entry<W> {
    tree: SignedTree,
    witness: W,
}

struct SignerState<W> {
    verified: Option<Entry<W>>,
    /// The pending entry with the fewest leaves.
    pending: Option<Entry<W>>,
    /// The pending entry with the most leaves. It can be a copy of `pending`.
    latest: Option<Entry<W>>,
}

impl<W> Default for SignerState<W> {
    fn default() -> Self {
        Self {
            verified: None,
            pending: None,
            latest: None,
        }
    }
}

/// Follows the trees of one class that the members of a committee sign. `W` is the witness that
/// carries a signed tree: a signed message, or a reference to one.
pub struct TreeTracker<W> {
    class: SignedClass,
    stakes: Vec<u64>,
    quorum: u64,
    signers: Vec<SignerState<W>>,
    /// The local trees at the sizes checked last, by number of leaves. The local tree only grows,
    /// so the tree at a size never changes.
    local_trees: BTreeMap<u64, SignedTree>,
}

impl<W: Clone> TreeTracker<W> {
    /// `stakes[i]` is the stake of signer `i`. A size is certified when verified entries of
    /// signers with at least `quorum` stake cover it.
    pub fn new(class: SignedClass, stakes: Vec<u64>, quorum: u64) -> Self {
        let signers = stakes.iter().map(|_| SignerState::default()).collect();
        Self {
            class,
            stakes,
            quorum,
            signers,
            local_trees: BTreeMap::new(),
        }
    }

    pub fn class(&self) -> SignedClass {
        self.class
    }

    /// Checks the entry of the tracked class in `infos`, which `signer` signed, against `local`.
    /// `local` must hold the same leaves in every call, and may only gain leaves between calls.
    /// The caller must have verified the signature. A tree without leaves covers no data, so it
    /// counts as [`Observation::Absent`]. Decoding [`SignedInfos`] rejects such trees.
    ///
    /// # Panics
    ///
    /// If `signer` is not a member of the committee.
    pub fn observe(
        &mut self,
        signer: usize,
        infos: &SignedInfos,
        witness: W,
        local: &MerkleAccumulator,
    ) -> Observation {
        let Some(tree) = infos.tree(self.class).filter(|tree| tree.num_leaves() > 0) else {
            return Observation::Absent;
        };
        let entry = Entry {
            tree: tree.clone(),
            witness,
        };
        if entry.tree.num_leaves() > local.num_leaves() {
            let size = entry.tree.num_leaves();
            let state = &mut self.signers[signer];
            if state
                .latest
                .as_ref()
                .is_none_or(|latest| size > latest.tree.num_leaves())
            {
                state.latest = Some(entry.clone());
            }
            if state
                .pending
                .as_ref()
                .is_none_or(|pending| size < pending.tree.num_leaves())
            {
                state.pending = Some(entry);
            }
            return Observation::Pending;
        }
        self.check(signer, entry, local)
    }

    /// Checks the pending entries that the local tree has reached. Call it after the local tree
    /// grows. Returns the signer and the result of each entry that it checked. When the local tree
    /// reached both pending entries of a signer, only the largest one is checked.
    pub fn on_local_growth(&mut self, local: &MerkleAccumulator) -> Vec<(usize, Observation)> {
        let reached = |entry: &Option<Entry<W>>| {
            entry
                .as_ref()
                .is_some_and(|entry| entry.tree.num_leaves() <= local.num_leaves())
        };
        let mut results = Vec::new();
        for signer in 0..self.signers.len() {
            let state = &mut self.signers[signer];
            let entry = if reached(&state.latest) {
                state.pending = None;
                state.latest.take()
            } else if reached(&state.pending) {
                state.pending.take()
            } else {
                None
            };
            if let Some(entry) = entry {
                let observation = self.check(signer, entry, local);
                results.push((signer, observation));
            }
        }
        results
    }

    fn check(&mut self, signer: usize, entry: Entry<W>, local: &MerkleAccumulator) -> Observation {
        let local_tree = self.local_tree_at(entry.tree.num_leaves(), local);
        if local_tree != entry.tree {
            return Observation::Mismatch {
                signed: entry.tree,
                local: local_tree,
            };
        }
        let state = &mut self.signers[signer];
        let newer = state
            .verified
            .as_ref()
            .is_none_or(|verified| verified.tree.num_leaves() < entry.tree.num_leaves());
        if !newer {
            return Observation::Stale;
        }
        state.verified = Some(entry);
        Observation::Verified
    }

    /// The local tree at `num_leaves`, from the kept trees or computed. When the tracker keeps more
    /// than [`CACHED_LOCAL_TREES`] trees, it drops the smallest.
    fn local_tree_at(&mut self, num_leaves: u64, local: &MerkleAccumulator) -> SignedTree {
        if let Some(tree) = self.local_trees.get(&num_leaves) {
            return tree.clone();
        }
        let tree = local
            .signed_tree_at(num_leaves)
            .expect("observe() skips trees without leaves, and the local tree has this many");
        self.local_trees.insert(num_leaves, tree.clone());
        if self.local_trees.len() > CACHED_LOCAL_TREES {
            self.local_trees.pop_first();
        }
        tree
    }

    /// The number of leaves of the verified entry of `signer`, or 0.
    pub fn verified_size(&self, signer: usize) -> u64 {
        self.signers[signer]
            .verified
            .as_ref()
            .map_or(0, |verified| verified.tree.num_leaves())
    }

    /// The number of leaves of the smallest pending entry of `signer`, if it has one.
    pub fn pending_size(&self, signer: usize) -> Option<u64> {
        self.signers[signer]
            .pending
            .as_ref()
            .map(|pending| pending.tree.num_leaves())
    }

    /// The number of leaves of the largest pending entry of `signer`, if it has one.
    pub fn latest_pending_size(&self, signer: usize) -> Option<u64> {
        self.signers[signer]
            .latest
            .as_ref()
            .map(|latest| latest.tree.num_leaves())
    }

    /// The largest number of leaves that verified entries of a quorum of stake cover, or 0.
    pub fn certified_size(&self) -> u64 {
        let mut sizes: Vec<(u64, u64)> = (0..self.signers.len())
            .map(|signer| (self.verified_size(signer), self.stakes[signer]))
            .filter(|(size, _)| *size > 0)
            .collect();
        sizes.sort_unstable_by_key(|(size, _)| std::cmp::Reverse(*size));
        let mut stake = 0;
        for (size, signer_stake) in sizes {
            stake += signer_stake;
            if stake >= self.quorum {
                return size;
            }
        }
        0
    }

    /// The verified entries that cover at least `num_leaves` leaves: the signer, its signed tree
    /// and its witness. When their stake reaches the quorum, they certify every leaf below
    /// `num_leaves`.
    pub fn witnesses_covering(&self, num_leaves: u64) -> Vec<(usize, SignedTree, W)> {
        self.signers
            .iter()
            .enumerate()
            .filter_map(|(signer, state)| {
                let verified = state.verified.as_ref()?;
                (verified.tree.num_leaves() >= num_leaves)
                    .then(|| (signer, verified.tree.clone(), verified.witness.clone()))
            })
            .collect()
    }
}
