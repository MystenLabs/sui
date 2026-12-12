// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! A Merkle tree that takes one leaf at a time.
//!
//! A [`fastcrypto::merkle::MerkleTree`] is built from all of its leaves at once. A
//! [`MerkleAccumulator`] produces the same root and the same proofs for the same leaves. It keeps
//! every leaf and every complete inner node, so it proves any leaf against the current tree or
//! against the tree at an earlier number of leaves.
//!
//! Appending a leaf hashes about two nodes on average. A root or a proof at `n` leaves also
//! hashes the nodes on the right edge of the tree that are not complete, which are about lg(n)
//! nodes. A caller that needs the root of one size many times should keep it.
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

/// An append-only Merkle tree that keeps its leaves and its inner nodes, at about 64 bytes per leaf.
#[derive(Clone, Debug, Default)]
pub struct MerkleAccumulator {
    /// The leaves, in order. The hashes of level 0 are computed from them when they are needed.
    leaves: Vec<SignedHash>,
    /// `inner[l]` holds the complete nodes of level `l + 1`, in order. A complete node never
    /// changes when the tree grows.
    inner: Vec<Vec<Hash>>,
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
        self.leaves.push(*leaf);
        if self.leaves.len() % 2 == 1 {
            return index;
        }
        let left = leaf_hash(&self.leaves[self.leaves.len() - 2]);
        let mut node = inner_hash(&left, &leaf_hash(leaf));
        let mut level = 0;
        loop {
            if self.inner.len() == level {
                self.inner.push(Vec::new());
            }
            let nodes = &mut self.inner[level];
            nodes.push(node);
            if nodes.len() % 2 == 1 {
                return index;
            }
            node = inner_hash(&nodes[nodes.len() - 2], &nodes[nodes.len() - 1]);
            level += 1;
        }
    }

    pub fn num_leaves(&self) -> u64 {
        self.leaves.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.leaves.is_empty()
    }

    /// The leaf at `index`, if the tree has it.
    pub fn leaf(&self, index: u64) -> Option<&SignedHash> {
        self.leaves.get(usize::try_from(index).ok()?)
    }

    /// The tree of all leaves so far, or `None` if there are no leaves.
    pub fn signed_tree(&self) -> Option<SignedTree> {
        self.signed_tree_at(self.num_leaves())
    }

    /// The tree of the first `num_leaves` leaves. Returns `None` if `num_leaves` is zero or more
    /// than the number of leaves so far. It hashes about lg(`num_leaves`) nodes.
    pub fn signed_tree_at(&self, num_leaves: u64) -> Option<SignedTree> {
        if num_leaves == 0 || num_leaves > self.num_leaves() {
            return None;
        }
        let root = fold_levels(
            num_leaves,
            |level, index| self.node(level, index),
            |_, _, _| {},
        );
        let last_leaf = self.leaves[(num_leaves - 1) as usize];
        Some(SignedTree::new(SignedHash(root), num_leaves, last_leaf))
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

    fn node(&self, level: usize, index: u64) -> Hash {
        if level == 0 {
            leaf_hash(&self.leaves[index as usize])
        } else {
            self.inner[level - 1][index as usize]
        }
    }
}
