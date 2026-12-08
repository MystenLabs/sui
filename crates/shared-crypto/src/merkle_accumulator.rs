// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Merkle trees that take one leaf at a time.
//!
//! A [`fastcrypto::merkle::MerkleTree`] is built from all of its leaves at once. The types here
//! produce the same root and the same proofs for the same leaves, and hash about two nodes for
//! each leaf that they append.
//!
//! - [`MerkleAccumulator`] keeps every node. It proves any leaf, against the current tree or
//!   against the tree at an earlier number of leaves.
//! - [`MerkleFrontier`] keeps one node per level. It gives the root and no proofs. A verifier
//!   that follows the tree of another party uses it to check each root that the party signs.
//!
//! The layout of the tree: level 0 holds the leaf hashes, and a node of level `l + 1` is the hash
//! of two nodes of level `l`. A level with an odd number of nodes pairs its last node with an
//! empty node of all zeros.

use fastcrypto::hash::{Blake2b256, HashFunction};
use fastcrypto::merkle::{EMPTY_NODE, INNER_PREFIX, LEAF_PREFIX};

use crate::signed_info::{MerkleTreeProof, SignedHash, SignedInfo, SignedTree};

#[cfg(test)]
#[path = "unit_tests/merkle_accumulator_tests.rs"]
mod merkle_accumulator_tests;

type Hash = [u8; 32];

fn leaf_hash(leaf: &SignedHash) -> Hash {
    let mut hasher = Blake2b256::default();
    hasher.update(LEAF_PREFIX);
    hasher.update(leaf);
    hasher.finalize().digest
}

fn inner_hash(left: &Hash, right: &Hash) -> Hash {
    let mut hasher = Blake2b256::default();
    hasher.update(INNER_PREFIX);
    hasher.update(left);
    hasher.update(right);
    hasher.finalize().digest
}

/// Computes the root of the tree with `num_leaves` leaves, from level 0 up.
///
/// A node is complete when all of its leaves are present. `complete_node(level, index)` returns
/// one. At most one node of a level is not complete: the last one. `visit(level, complete,
/// partial)` runs once for each level below the root, with the number of complete nodes of the
/// level and its last node if that node is not complete.
///
/// `complete_node` is asked only for the last complete node of a level, and only when the level
/// has an odd number of complete nodes. `visit` can ask for others.
fn fold_levels(
    num_leaves: u64,
    complete_node: impl Fn(usize, u64) -> Hash,
    mut visit: impl FnMut(usize, u64, Option<&Hash>),
) -> Hash {
    if num_leaves == 0 {
        return EMPTY_NODE;
    }
    let mut partial: Option<Hash> = None;
    let mut level = 0;
    loop {
        let complete = num_leaves.checked_shr(level as u32).unwrap_or(0);
        if complete + u64::from(partial.is_some()) == 1 {
            // The level has one node, which is the root.
            return partial.unwrap_or_else(|| complete_node(level, 0));
        }
        visit(level, complete, partial.as_ref());
        partial = if complete % 2 == 1 {
            // The last complete node has no complete sibling.
            let left = complete_node(level, complete - 1);
            Some(inner_hash(&left, &partial.unwrap_or(EMPTY_NODE)))
        } else {
            partial.map(|partial| inner_hash(&partial, &EMPTY_NODE))
        };
        level += 1;
    }
}

/// An append-only Merkle tree that keeps all of its nodes, at 64 bytes per leaf.
#[derive(Clone, Debug, Default)]
pub struct MerkleAccumulator {
    /// `levels[l]` holds the complete nodes of level `l`, in order. A complete node never
    /// changes when the tree grows.
    levels: Vec<Vec<Hash>>,
}

impl MerkleAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_leaves<'a>(leaves: impl IntoIterator<Item = &'a SignedHash>) -> Self {
        let mut accumulator = Self::new();
        for leaf in leaves {
            accumulator.append(leaf);
        }
        accumulator
    }

    /// Adds a leaf and returns its index.
    pub fn append(&mut self, leaf: &SignedHash) -> u64 {
        let index = self.num_leaves();
        let mut node = leaf_hash(leaf);
        let mut level = 0;
        loop {
            if self.levels.len() == level {
                self.levels.push(Vec::new());
            }
            let nodes = &mut self.levels[level];
            nodes.push(node);
            if nodes.len() % 2 == 1 {
                return index;
            }
            node = inner_hash(&nodes[nodes.len() - 2], &nodes[nodes.len() - 1]);
            level += 1;
        }
    }

    pub fn num_leaves(&self) -> u64 {
        self.levels.first().map_or(0, |leaves| leaves.len() as u64)
    }

    pub fn is_empty(&self) -> bool {
        self.num_leaves() == 0
    }

    /// The tree of all leaves so far, or `None` if there are no leaves.
    pub fn signed_tree(&self) -> Option<SignedTree> {
        self.signed_tree_at(self.num_leaves())
    }

    /// The tree of the first `num_leaves` leaves. Returns `None` if `num_leaves` is zero or more
    /// than the number of leaves so far.
    pub fn signed_tree_at(&self, num_leaves: u64) -> Option<SignedTree> {
        if num_leaves == 0 || num_leaves > self.num_leaves() {
            return None;
        }
        let root = fold_levels(
            num_leaves,
            |level, index| self.node(level, index),
            |_, _, _| {},
        );
        Some(SignedTree::new(SignedHash(root), num_leaves))
    }

    /// What to sign for a class whose hashes are the leaves so far.
    pub fn signed_info(&self) -> SignedInfo {
        self.signed_tree()
            .map_or(SignedInfo::Absent, SignedInfo::MerkleTree)
    }

    /// The proof for the leaf at `leaf_index` in the tree of all leaves so far.
    pub fn proof(&self, leaf_index: u64) -> Option<MerkleTreeProof> {
        self.proof_at(leaf_index, self.num_leaves())
    }

    /// The proof for the leaf at `leaf_index` in the tree of the first `num_leaves` leaves. Use
    /// it to prove a leaf against a signature that covers fewer leaves than the tree has now.
    pub fn proof_at(&self, leaf_index: u64, num_leaves: u64) -> Option<MerkleTreeProof> {
        if leaf_index >= num_leaves || num_leaves > self.num_leaves() {
            return None;
        }
        let mut path = Vec::new();
        fold_levels(
            num_leaves,
            |level, index| self.node(level, index),
            |level, complete, partial| {
                let sibling = (leaf_index >> level) ^ 1;
                path.push(SignedHash(if sibling < complete {
                    self.node(level, sibling)
                } else if sibling == complete {
                    partial.copied().unwrap_or(EMPTY_NODE)
                } else {
                    EMPTY_NODE
                }));
            },
        );
        Some(MerkleTreeProof::new(leaf_index, path))
    }

    /// The roots only, for a party that does not need proofs.
    pub fn frontier(&self) -> MerkleFrontier {
        let num_leaves = self.num_leaves();
        let peaks = (0..self.levels.len())
            .map(|level| self.levels[level].last().copied().unwrap_or(EMPTY_NODE))
            .collect();
        MerkleFrontier { num_leaves, peaks }
    }

    fn node(&self, level: usize, index: u64) -> Hash {
        self.levels[level][index as usize]
    }
}

/// An append-only Merkle tree that keeps one node per level: 32 bytes for each bit of the number
/// of leaves. It gives the same roots as a [`MerkleAccumulator`] and no proofs.
#[derive(Clone, Debug, Default)]
pub struct MerkleFrontier {
    num_leaves: u64,
    /// `peaks[l]` is the last complete node of level `l`. It is in use when bit `l` of
    /// `num_leaves` is set, which means that the node has no complete sibling yet.
    peaks: Vec<Hash>,
}

impl MerkleFrontier {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a leaf and returns its index.
    pub fn append(&mut self, leaf: &SignedHash) -> u64 {
        let index = self.num_leaves;
        // Below `u64::MAX` leaves, at least one of the 64 bits of the count is clear, so the loop
        // ends before it shifts by 64.
        let num_leaves = index
            .checked_add(1)
            .expect("A Merkle tree holds fewer than 2^64 leaves");
        let mut node = leaf_hash(leaf);
        let mut level = 0;
        while (self.num_leaves >> level) & 1 == 1 {
            node = inner_hash(&self.peaks[level], &node);
            level += 1;
        }
        if self.peaks.len() == level {
            self.peaks.push(node);
        } else {
            self.peaks[level] = node;
        }
        self.num_leaves = num_leaves;
        index
    }

    pub fn num_leaves(&self) -> u64 {
        self.num_leaves
    }

    pub fn is_empty(&self) -> bool {
        self.num_leaves == 0
    }

    /// The tree of all leaves so far, or `None` if there are no leaves.
    pub fn signed_tree(&self) -> Option<SignedTree> {
        if self.num_leaves == 0 {
            return None;
        }
        let root = fold_levels(self.num_leaves, |level, _| self.peaks[level], |_, _, _| {});
        Some(SignedTree::new(SignedHash(root), self.num_leaves))
    }

    /// What to sign for a class whose hashes are the leaves so far.
    pub fn signed_info(&self) -> SignedInfo {
        self.signed_tree()
            .map_or(SignedInfo::Absent, SignedInfo::MerkleTree)
    }
}
