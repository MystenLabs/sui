// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::hash::Blake2b256;
use fastcrypto::merkle::{MerkleProof, MerkleTree, Node};

use super::*;

fn leaves(count: u64) -> Vec<SignedHash> {
    (0..count)
        .map(|index| {
            let mut bytes = [0xA5; 32];
            bytes[..8].copy_from_slice(&index.to_le_bytes());
            SignedHash(bytes)
        })
        .collect()
}

fn fastcrypto_proof(proof: &MerkleTreeProof) -> MerkleProof<Blake2b256> {
    let path: Vec<Node> = proof
        .path()
        .iter()
        .map(|hash| {
            if hash.0 == EMPTY_NODE {
                Node::Empty
            } else {
                Node::Digest(hash.0)
            }
        })
        .collect();
    MerkleProof::new(&path)
}

#[test]
fn roots_and_proofs_match_fastcrypto_merkle_tree() {
    let leaves = leaves(70);
    let accumulator = MerkleAccumulator::from_leaves(&leaves);
    for num_leaves in 1..=leaves.len() {
        let tree = MerkleTree::<Blake2b256>::build_from_serialized(&leaves[..num_leaves]);
        let signed = accumulator.signed_tree_at(num_leaves as u64).unwrap();
        assert_eq!(signed.root().0, tree.root().bytes());
        assert_eq!(signed.num_leaves(), num_leaves as u64);
        for (index, leaf) in leaves[..num_leaves].iter().enumerate() {
            let proof = accumulator
                .proof_at(index as u64, num_leaves as u64)
                .unwrap();
            assert_eq!(proof.leaf_index(), index as u64);
            assert_eq!(fastcrypto_proof(&proof), tree.get_proof(index).unwrap());
            signed.verify_inclusion(leaf, &proof).unwrap();
        }
    }
}

#[test]
fn appending_gives_the_trees_of_the_prefixes() {
    let leaves = leaves(70);
    let mut accumulator = MerkleAccumulator::new();
    assert!(accumulator.is_empty());
    for (index, leaf) in leaves.iter().enumerate() {
        assert_eq!(accumulator.append(leaf), index as u64);
        let expected = MerkleAccumulator::from_leaves(&leaves[..=index]).signed_tree();
        assert_eq!(accumulator.signed_tree(), expected);
        assert_eq!(accumulator.leaf(index as u64), Some(leaf));
        let tree = accumulator.signed_tree().unwrap();
        assert_eq!(tree.num_leaves(), index as u64 + 1);
        assert_eq!(tree.last_leaf(), leaf);
    }
    assert_eq!(accumulator.leaf(70), None);
    for num_leaves in 1..=70u64 {
        let tree = accumulator.signed_tree_at(num_leaves).unwrap();
        assert_eq!(tree.last_leaf(), &leaves[num_leaves as usize - 1]);
    }
}

#[test]
fn empty_trees_sign_nothing() {
    let accumulator = MerkleAccumulator::new();
    assert_eq!(accumulator.signed_tree(), None);
    assert_eq!(accumulator.signed_info(), SignedInfo::Absent);
    assert_eq!(accumulator.proof(0), None);
}

#[test]
fn requests_outside_the_tree_return_none() {
    let accumulator = MerkleAccumulator::from_leaves(&leaves(5));
    assert!(accumulator.signed_tree_at(0).is_none());
    assert!(accumulator.signed_tree_at(6).is_none());
    assert!(accumulator.proof(5).is_none());
    assert!(accumulator.proof_at(3, 3).is_none());
    assert!(accumulator.proof_at(0, 6).is_none());
    assert!(accumulator.proof_at(2, 3).is_some());
}

#[test]
fn proofs_do_not_verify_for_other_leaves_indexes_or_trees() {
    let leaves = leaves(11);
    let accumulator = MerkleAccumulator::from_leaves(&leaves);
    let tree = accumulator.signed_tree().unwrap();
    let proof = accumulator.proof(6).unwrap();
    tree.verify_inclusion(&leaves[6], &proof).unwrap();

    let invalid = Err(crate::signed_info::SignedInfoError::InvalidMerkleProof);
    assert_eq!(tree.verify_inclusion(&leaves[7], &proof), invalid);

    let other_index = MerkleTreeProof::new(7, proof.path().to_vec());
    assert_eq!(tree.verify_inclusion(&leaves[6], &other_index), invalid);

    let outside = MerkleTreeProof::new(11, proof.path().to_vec());
    assert_eq!(tree.verify_inclusion(&leaves[6], &outside), invalid);

    let mut longer = proof.path().to_vec();
    longer.push(SignedHash::default());
    let longer = MerkleTreeProof::new(6, longer);
    assert_eq!(tree.verify_inclusion(&leaves[6], &longer), invalid);

    let far_too_long = MerkleTreeProof::new(6, vec![SignedHash::default(); 65]);
    assert_eq!(tree.verify_inclusion(&leaves[6], &far_too_long), invalid);

    let shorter = MerkleTreeProof::new(6, proof.path()[..3].to_vec());
    assert_eq!(tree.verify_inclusion(&leaves[6], &shorter), invalid);

    // The tree of the first 8 leaves has a different root, and its proofs have 3 hashes, not 4.
    let earlier = accumulator.signed_tree_at(8).unwrap();
    assert_eq!(earlier.verify_inclusion(&leaves[6], &proof), invalid);
    earlier
        .verify_inclusion(&leaves[6], &accumulator.proof_at(6, 8).unwrap())
        .unwrap();

    // The signed number of leaves fixes the length of a proof and bounds the leaf index.
    for wrong_size in [6, 8, 17] {
        let wrong_size = SignedTree::new(*tree.root(), wrong_size, *tree.last_leaf());
        assert_eq!(wrong_size.verify_inclusion(&leaves[6], &proof), invalid);
    }
}
