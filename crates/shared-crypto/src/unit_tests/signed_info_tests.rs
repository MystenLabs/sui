// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::ed25519::{Ed25519KeyPair, Ed25519Signature};
use fastcrypto::traits::KeyPair;
use rand::{SeedableRng, rngs::StdRng};

use super::*;
use crate::merkle_accumulator::{MerkleAccumulator, MerkleFrontier};

fn hash(byte: u8) -> SignedHash {
    SignedHash([byte; 32])
}

fn keypair(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::generate(&mut StdRng::from_seed([seed; 32]))
}

#[test]
fn entries_are_read_by_class() {
    let tree = SignedTree::new(hash(2), 5);
    let infos = SignedInfos::new(7)
        .with(SignedClass::ConsensusBlock, hash(1))
        .with(SignedClass::Checkpoint, tree.clone());

    assert_eq!(infos.epoch(), 7);
    assert_eq!(
        infos.get(SignedClass::ConsensusBlock),
        &SignedInfo::Singular(hash(1))
    );
    assert_eq!(infos.singular(SignedClass::ConsensusBlock), Some(&hash(1)));
    assert_eq!(infos.tree(SignedClass::ConsensusBlock), None);
    assert_eq!(infos.singular(SignedClass::Checkpoint), None);
    assert_eq!(infos.tree(SignedClass::Checkpoint), Some(&tree));
    assert_eq!(infos.get(SignedClass::ConsensusBlock).num_hashes(), 1);
    assert_eq!(infos.get(SignedClass::Checkpoint).num_hashes(), 5);
    assert_eq!(
        infos.classes().map(|(class, _)| class).collect::<Vec<_>>(),
        SignedClass::ALL
    );
    // A position past the end of the vector is a class that the signature does not cover.
    assert!(infos.at_position(2).is_absent());
    for class in SignedClass::ALL {
        assert_eq!(SignedClass::from_position(class.position()), Some(class));
    }
    assert_eq!(SignedClass::from_position(SignedClass::ALL.len()), None);
}

#[test]
fn a_class_can_be_absent() {
    let only_checkpoint = SignedInfos::new(7).with(SignedClass::Checkpoint, hash(2));
    assert!(!only_checkpoint.covers(SignedClass::ConsensusBlock));
    assert!(only_checkpoint.covers(SignedClass::Checkpoint));
    assert_eq!(
        only_checkpoint.classes().collect::<Vec<_>>(),
        vec![(SignedClass::Checkpoint, &SignedInfo::Singular(hash(2)))]
    );
    assert_eq!(
        only_checkpoint.verify_inclusion(
            SignedClass::ConsensusBlock,
            &hash(2),
            &InclusionProof::Singular
        ),
        Err(SignedInfoError::Absent)
    );

    // The same entries always make the same message, in whatever order they were set.
    let mut infos = SignedInfos::new(7).with(SignedClass::ConsensusBlock, hash(1));
    infos.set(SignedClass::Checkpoint, hash(2));
    infos.set(SignedClass::Checkpoint, SignedInfo::Absent);
    assert_eq!(
        infos,
        SignedInfos::new(7).with(SignedClass::ConsensusBlock, hash(1))
    );
    infos.set(SignedClass::ConsensusBlock, SignedInfo::Absent);
    assert_eq!(infos, SignedInfos::new(7));
    assert_eq!(infos.positions().count(), 0);
}

/// The signed bytes are the intent, the epoch, and the entries in order of position.
#[test]
fn signing_bytes_are_stable() {
    let infos = SignedInfos::new(7)
        .with(SignedClass::ConsensusBlock, hash(0x11))
        .with(SignedClass::Checkpoint, SignedTree::new(hash(0x22), 5));
    let mut expected = vec![IntentScope::SignedInfos as u8, 0, 0];
    expected.extend_from_slice(&7u64.to_le_bytes());
    expected.push(2);
    expected.push(1);
    expected.extend_from_slice(&[0x11; 32]);
    expected.push(2);
    expected.extend_from_slice(&[0x22; 32]);
    expected.extend_from_slice(&5u64.to_le_bytes());
    assert_eq!(infos.signing_bytes(), expected);
    assert_eq!(expected.len(), 86);

    let absent_first = SignedInfos::new(7).with(SignedClass::Checkpoint, hash(0x22));
    let mut expected = vec![IntentScope::SignedInfos as u8, 0, 0];
    expected.extend_from_slice(&7u64.to_le_bytes());
    expected.extend_from_slice(&[2, 0, 1]);
    expected.extend_from_slice(&[0x22; 32]);
    assert_eq!(absent_first.signing_bytes(), expected);
}

#[test]
fn signature_covers_the_epoch_and_every_entry() {
    let keypair = keypair(1);
    let infos = SignedInfos::new(7)
        .with(SignedClass::ConsensusBlock, hash(1))
        .with(SignedClass::Checkpoint, SignedTree::new(hash(2), 5));
    let signature: Ed25519Signature = infos.sign(&keypair);
    infos
        .verify_signature(keypair.public(), &signature)
        .unwrap();

    let changed = [
        SignedInfos::new(8)
            .with(SignedClass::ConsensusBlock, hash(1))
            .with(SignedClass::Checkpoint, SignedTree::new(hash(2), 5)),
        infos.clone().with(SignedClass::ConsensusBlock, hash(3)),
        infos
            .clone()
            .with(SignedClass::Checkpoint, SignedTree::new(hash(2), 6)),
        infos
            .clone()
            .with(SignedClass::Checkpoint, SignedTree::new(hash(3), 5)),
        // The same hash as a single hash and as the root of a tree are different messages.
        infos.clone().with(SignedClass::Checkpoint, hash(2)),
        // The same entries at other positions are a different message.
        SignedInfos::new(7)
            .with(SignedClass::Checkpoint, hash(1))
            .with(SignedClass::ConsensusBlock, SignedTree::new(hash(2), 5)),
    ];
    for other in changed {
        assert!(matches!(
            other.verify_signature(keypair.public(), &signature),
            Err(SignedInfoError::InvalidSignature(_))
        ));
    }
    assert!(
        infos
            .verify_signature(self::keypair(2).public(), &signature)
            .is_err()
    );
}

#[test]
fn inclusion_of_a_single_hash() {
    let infos = SignedInfos::new(7).with(SignedClass::ConsensusBlock, hash(1));
    let class = SignedClass::ConsensusBlock;
    infos
        .verify_inclusion(class, &hash(1), &InclusionProof::Singular)
        .unwrap();
    assert_eq!(
        infos.verify_inclusion(class, &hash(2), &InclusionProof::Singular),
        Err(SignedInfoError::HashMismatch)
    );
    assert_eq!(
        infos.verify_inclusion(class, &hash(1), &MerkleTreeProof::default().into()),
        Err(SignedInfoError::ProofKindMismatch)
    );
    // The hash is signed for consensus blocks only.
    assert_eq!(
        infos.verify_inclusion(SignedClass::Checkpoint, &hash(1), &InclusionProof::Singular),
        Err(SignedInfoError::Absent)
    );
}

#[test]
fn inclusion_in_a_tree() {
    let leaves: Vec<_> = (0..6).map(hash).collect();
    let accumulator = MerkleAccumulator::from_leaves(&leaves);
    let infos = SignedInfos::new(7)
        .with(SignedClass::ConsensusBlock, hash(9))
        .with(SignedClass::Checkpoint, accumulator.signed_info());
    let class = SignedClass::Checkpoint;
    for (index, leaf) in leaves.iter().enumerate() {
        let proof = accumulator.proof(index as u64).unwrap().into();
        infos.verify_inclusion(class, leaf, &proof).unwrap();
        assert_eq!(
            infos.verify_inclusion(class, &hash(9), &proof),
            Err(SignedInfoError::InvalidMerkleProof)
        );
        // A leaf of the checkpoint tree is not signed as a consensus block.
        assert_eq!(
            infos.verify_inclusion(SignedClass::ConsensusBlock, leaf, &proof),
            Err(SignedInfoError::ProofKindMismatch)
        );
    }
    // The root is not a leaf, so it is not signed as a hash of the class.
    let root = *infos.tree(class).unwrap().root();
    assert_eq!(
        infos.verify_inclusion(class, &root, &InclusionProof::Singular),
        Err(SignedInfoError::ProofKindMismatch)
    );
}

/// A validator signs each of its blocks. Each signature covers the tree of all blocks so far and
/// the tree of all checkpoints so far. A verifier that kept only the newest signature proves any
/// earlier block or checkpoint with it.
#[test]
fn newest_signature_covers_earlier_blocks_and_checkpoints() {
    let keypair = keypair(1);
    let mut blocks = MerkleAccumulator::new();
    let mut checkpoints = MerkleAccumulator::new();
    // The verifier follows the signer's block tree with 32 bytes per level.
    let mut followed_blocks = MerkleFrontier::new();
    let mut newest: Option<(SignedInfos, Ed25519Signature)> = None;

    let block = |round: u8| hash(100 + round);
    let checkpoint = |sequence: u8| hash(200 + sequence);
    for round in 0..20u8 {
        blocks.append(&block(round));
        // A block attests a checkpoint every third round.
        if round % 3 == 0 {
            checkpoints.append(&checkpoint(round / 3));
        }
        let infos = SignedInfos::new(7)
            .with(SignedClass::ConsensusBlock, blocks.signed_info())
            .with(SignedClass::Checkpoint, checkpoints.signed_info());
        let signature: Ed25519Signature = infos.sign(&keypair);

        // The verifier checks the signature and that the signed tree is the one it follows.
        infos
            .verify_signature(keypair.public(), &signature)
            .unwrap();
        followed_blocks.append(&block(round));
        assert_eq!(
            infos.tree(SignedClass::ConsensusBlock),
            followed_blocks.signed_tree().as_ref()
        );
        newest = Some((infos, signature));
    }

    let (infos, signature) = newest.unwrap();
    infos
        .verify_signature(keypair.public(), &signature)
        .unwrap();
    assert_eq!(infos.get(SignedClass::ConsensusBlock).num_hashes(), 20);
    assert_eq!(infos.get(SignedClass::Checkpoint).num_hashes(), 7);
    for round in 0..20u8 {
        let proof = blocks.proof(round as u64).unwrap().into();
        infos
            .verify_inclusion(SignedClass::ConsensusBlock, &block(round), &proof)
            .unwrap();
    }
    for sequence in 0..7u8 {
        let proof = checkpoints.proof(sequence as u64).unwrap().into();
        infos
            .verify_inclusion(SignedClass::Checkpoint, &checkpoint(sequence), &proof)
            .unwrap();
        // A checkpoint is not signed as a block.
        assert!(
            infos
                .verify_inclusion(SignedClass::ConsensusBlock, &checkpoint(sequence), &proof)
                .is_err()
        );
    }

    // The signer's tree keeps growing. A leaf is still provable against the older signature.
    for round in 20..30u8 {
        blocks.append(&block(round));
    }
    let signed_leaves = infos.get(SignedClass::ConsensusBlock).num_hashes();
    let proof = blocks.proof_at(4, signed_leaves).unwrap().into();
    infos
        .verify_inclusion(SignedClass::ConsensusBlock, &block(4), &proof)
        .unwrap();
    let proof_against_current_tree = blocks.proof(4).unwrap().into();
    assert_eq!(
        infos.verify_inclusion(
            SignedClass::ConsensusBlock,
            &block(4),
            &proof_against_current_tree
        ),
        Err(SignedInfoError::InvalidMerkleProof)
    );
}

/// A decoded message cannot end in an absent entry, so one set of entries has one encoding.
#[test]
fn decoding_rejects_a_trailing_absent_entry() {
    let padded = SignedInfos {
        epoch: 7,
        infos: vec![SignedInfo::Singular(hash(1)), SignedInfo::Absent],
    };
    let bytes = bcs::to_bytes(&padded).unwrap();
    let error = bcs::from_bytes::<SignedInfos>(&bytes).unwrap_err();
    assert!(error.to_string().contains("absent"), "{error}");

    let only_absent = SignedInfos {
        epoch: 7,
        infos: vec![SignedInfo::Absent],
    };
    assert!(bcs::from_bytes::<SignedInfos>(&bcs::to_bytes(&only_absent).unwrap()).is_err());

    // An absent entry before the last entry is the way to skip a class.
    let skipped = SignedInfos::new(7).with(SignedClass::Checkpoint, hash(2));
    let bytes = bcs::to_bytes(&skipped).unwrap();
    assert_eq!(bcs::from_bytes::<SignedInfos>(&bytes).unwrap(), skipped);
    let empty = SignedInfos::new(7);
    let bytes = bcs::to_bytes(&empty).unwrap();
    assert_eq!(bcs::from_bytes::<SignedInfos>(&bytes).unwrap(), empty);
}

#[test]
fn serialized_form_round_trips() {
    let accumulator = MerkleAccumulator::from_leaves(&[hash(1), hash(2), hash(3)]);
    let infos = SignedInfos::new(7)
        .with(SignedClass::ConsensusBlock, hash(9))
        .with(SignedClass::Checkpoint, accumulator.signed_info());
    let bytes = bcs::to_bytes(&infos).unwrap();
    assert_eq!(bcs::from_bytes::<SignedInfos>(&bytes).unwrap(), infos);

    let proof: InclusionProof = accumulator.proof(2).unwrap().into();
    let bytes = bcs::to_bytes(&proof).unwrap();
    // The tag, the leaf index, the length of the path and two hashes.
    assert_eq!(bytes.len(), 1 + 8 + 1 + 2 * 32);
    assert_eq!(bcs::from_bytes::<InclusionProof>(&bytes).unwrap(), proof);
    assert_eq!(bcs::to_bytes(&InclusionProof::Singular).unwrap(), vec![0]);
}
