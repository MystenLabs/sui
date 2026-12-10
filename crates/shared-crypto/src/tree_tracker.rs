// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checks the trees that a committee signs against a local tree of the same leaves.
//!
//! Each signer signs a tree of one [`SignedClass`] many times, and the tree grows between
//! signatures. Honest signers have the same leaves in the same order, so a signed tree is correct
//! when its root equals the root of the local tree at the same number of leaves.
//!
//! [`TreeTracker`] keeps two entries per signer:
//!
//! - The verified entry with the most leaves, and the witness that carried it. Sizes can go down,
//!   for example when a signer lost its database and signs a smaller tree until it catches up, so
//!   a smaller verified entry never replaces a larger one.
//! - One pending entry, when the signer's tree is larger than the local tree. The tracker keeps
//!   the smallest such entry and does not replace it with a larger one. A tracker that is always
//!   behind the signer would otherwise never verify an entry of that signer.
//!
//! The verified entries of signers with a quorum of stake certify every leaf below the smallest
//! of their sizes.

use crate::merkle_accumulator::MerkleAccumulator;
use crate::signed_info::{SignedClass, SignedInfos, SignedTree};

#[cfg(test)]
#[path = "unit_tests/tree_tracker_tests.rs"]
mod tree_tracker_tests;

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
    /// The entry is larger than the local tree. It is kept if it is the signer's smallest such
    /// entry.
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

struct Entry<W> {
    tree: SignedTree,
    witness: W,
}

struct SignerState<W> {
    verified: Option<Entry<W>>,
    pending: Option<Entry<W>>,
}

impl<W> Default for SignerState<W> {
    fn default() -> Self {
        Self {
            verified: None,
            pending: None,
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
        }
    }

    pub fn class(&self) -> SignedClass {
        self.class
    }

    /// Checks the entry of the tracked class in `infos`, which `signer` signed, against `local`.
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
            let state = &mut self.signers[signer];
            let replace = state
                .pending
                .as_ref()
                .is_none_or(|pending| entry.tree.num_leaves() < pending.tree.num_leaves());
            if replace {
                state.pending = Some(entry);
            }
            return Observation::Pending;
        }
        self.check(signer, entry, local)
    }

    /// Checks the pending entries that the local tree has reached. Call it after the local tree
    /// grows. Returns the signer and the result of each entry that it checked.
    pub fn on_local_growth(&mut self, local: &MerkleAccumulator) -> Vec<(usize, Observation)> {
        let mut results = Vec::new();
        for signer in 0..self.signers.len() {
            let reached = self.signers[signer]
                .pending
                .as_ref()
                .is_some_and(|pending| pending.tree.num_leaves() <= local.num_leaves());
            if !reached {
                continue;
            }
            let entry = self.signers[signer].pending.take().expect("checked above");
            let observation = self.check(signer, entry, local);
            results.push((signer, observation));
        }
        results
    }

    fn check(&mut self, signer: usize, entry: Entry<W>, local: &MerkleAccumulator) -> Observation {
        let local_tree = local
            .signed_tree_at(entry.tree.num_leaves())
            .expect("observe() skips trees without leaves, and the local tree has this many");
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

    /// The number of leaves of the verified entry of `signer`, or 0.
    pub fn verified_size(&self, signer: usize) -> u64 {
        self.signers[signer]
            .verified
            .as_ref()
            .map_or(0, |verified| verified.tree.num_leaves())
    }

    /// The pending entry of `signer`, if it has one.
    pub fn pending_size(&self, signer: usize) -> Option<u64> {
        self.signers[signer]
            .pending
            .as_ref()
            .map(|pending| pending.tree.num_leaves())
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
