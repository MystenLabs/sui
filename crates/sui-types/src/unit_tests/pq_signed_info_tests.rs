// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::traits::KeyPair;
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use rand::{SeedableRng, rngs::StdRng};
use shared_crypto::merkle_accumulator::MerkleAccumulator;
use shared_crypto::signed_info::{MerkleTreeProof, SignedInfo, SignedTree};
use sui_protocol_config::ProtocolConfig;

use super::*;
use crate::base_types::ExecutionDigests;
use crate::gas::GasCostSummary;
use crate::messages_checkpoint::CheckpointContents;

const CHECKPOINT: SignedClass = SignedClass::Checkpoint;
const BLOCK: SignedClass = SignedClass::ConsensusBlock;

/// A committee of four members with equal stake, so three members are a quorum. The first three
/// members have post-quantum keys.
struct Fixture {
    committee: Committee,
    /// In order of committee index.
    names: Vec<AuthorityName>,
    keypairs: Vec<MLDSA65KeyPair>,
    keys: PqCommitteeKeys,
}

fn fixture() -> Fixture {
    let (committee, _) = Committee::new_simple_test_committee();
    let names: Vec<_> = committee.names().copied().collect();
    let keypairs: Vec<_> = (0..4u8)
        .map(|index| MLDSA65KeyPair::generate(&mut StdRng::from_seed([index; 32])))
        .collect();
    let keys = names
        .iter()
        .zip_debug_eq(&keypairs)
        .take(3)
        .map(|(name, keypair)| (*name, public_key(keypair)))
        .collect();
    Fixture {
        committee,
        names,
        keypairs,
        keys,
    }
}

fn public_key(keypair: &MLDSA65KeyPair) -> ValidatorPqPublicKey {
    ValidatorPqPublicKey::MLDSA65(keypair.public().clone())
}

fn summary(epoch: EpochId, sequence_number: u64) -> CheckpointSummary {
    CheckpointSummary::new(
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        epoch,
        sequence_number,
        0,
        &CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::random()]),
        None,
        GasCostSummary::default(),
        None,
        0,
        Vec::new(),
        Vec::new(),
    )
}

fn block(byte: u8) -> SignedHash {
    SignedHash::new([byte; 32])
}

fn is_invalid_signature(result: SuiResult, text: &str) -> bool {
    match result {
        Err(error) => match error.as_inner() {
            SuiErrorKind::InvalidSignature { error } => error.contains(text),
            _ => false,
        },
        Ok(()) => false,
    }
}

#[test]
fn signature_is_the_scheme_flag_and_the_signature_bytes() {
    let fixture = fixture();
    let infos = SignedInfos::new(0).with(BLOCK, block(1));
    let signed = PqSignedInfos::new_mldsa65(infos.clone(), &fixture.keypairs[0]);
    let signature = signed.signature();
    assert_eq!(signature.as_bytes().len(), 1 + 3309);
    assert_eq!(
        signature.scheme_flag(),
        Some(SignatureScheme::MLDSA65.flag())
    );
    assert_eq!(
        format!("{signature:?}"),
        "ValidatorPqSignature { scheme: Some(7), len: 3310 }"
    );

    let key = public_key(&fixture.keypairs[0]);
    signed.verify(&key).unwrap();
    assert!(signed.verify(&public_key(&fixture.keypairs[1])).is_err());

    let other_infos = SignedInfos::new(0).with(BLOCK, block(2));
    let moved = PqSignedInfos::from_parts(other_infos, signature.clone());
    assert!(moved.verify(&key).is_err());

    let mut other_scheme = signature.as_bytes().to_vec();
    other_scheme[0] = SignatureScheme::ED25519.flag();
    let mut truncated = signature.as_bytes().to_vec();
    truncated.pop();
    for bytes in [other_scheme, truncated, vec![], vec![7]] {
        let signed =
            PqSignedInfos::from_parts(infos.clone(), ValidatorPqSignature::from_bytes(bytes));
        assert!(signed.verify(&key).is_err());
    }
}

#[test]
fn signed_proof_shows_one_hash_of_one_class() {
    let fixture = fixture();
    let key = public_key(&fixture.keypairs[0]);
    let checkpoints: Vec<SignedHash> = (0..5).map(|seq| summary(0, seq).digest().into()).collect();
    let tree = MerkleAccumulator::from_leaves(&checkpoints);
    let infos = SignedInfos::new(0)
        .with(BLOCK, block(1))
        .with(CHECKPOINT, tree.signed_info());
    let signed = PqSignedInfos::new_mldsa65(infos, &fixture.keypairs[0]);

    let block_proof = signed.clone().with_proof(InclusionProof::Singular);
    block_proof.verify(&key, BLOCK, &block(1)).unwrap();
    assert!(is_invalid_signature(
        block_proof.verify(&key, BLOCK, &block(2)),
        "not the given hash"
    ));
    assert!(block_proof.verify(&key, CHECKPOINT, &block(1)).is_err());

    let checkpoint_proof = signed.with_proof(tree.proof(3).unwrap());
    checkpoint_proof
        .verify(&key, CHECKPOINT, &checkpoints[3])
        .unwrap();
    assert!(is_invalid_signature(
        checkpoint_proof.verify(&key, CHECKPOINT, &checkpoints[2]),
        "Merkle proof"
    ));
    assert!(
        checkpoint_proof
            .verify(&key, BLOCK, &checkpoints[3])
            .is_err()
    );
    // A valid inclusion proof does not help under another key.
    assert!(
        checkpoint_proof
            .verify(
                &public_key(&fixture.keypairs[1]),
                CHECKPOINT,
                &checkpoints[3]
            )
            .is_err()
    );
}

/// Three validators certify checkpoint 3. Each one signed something else:
/// - Member 0 signed the tree of its 12 blocks and the tree of 10 checkpoints.
/// - Member 1 signed one block and the tree of 7 checkpoints.
/// - Member 2 signed one block and checkpoint 3 alone.
#[test]
fn signers_with_different_trees_certify_a_checkpoint() {
    let fixture = fixture();
    let summaries: Vec<_> = (0..10).map(|seq| summary(0, seq)).collect();
    let checkpoints: Vec<SignedHash> = summaries.iter().map(|s| s.digest().into()).collect();
    let tree = MerkleAccumulator::from_leaves(&checkpoints);
    let blocks = MerkleAccumulator::from_leaves(&(0..12).map(block).collect::<Vec<_>>());

    let sign = |member: usize, infos: SignedInfos| {
        PqSignedInfos::new_mldsa65(infos, &fixture.keypairs[member])
    };
    let proofs = vec![
        (
            fixture.names[0],
            sign(
                0,
                SignedInfos::new(0)
                    .with(BLOCK, blocks.signed_info())
                    .with(CHECKPOINT, tree.signed_info()),
            )
            .with_proof(tree.proof(3).unwrap()),
        ),
        (
            fixture.names[1],
            sign(
                1,
                SignedInfos::new(0)
                    .with(BLOCK, block(50))
                    .with(CHECKPOINT, tree.signed_tree_at(7).unwrap()),
            )
            .with_proof(tree.proof_at(3, 7).unwrap()),
        ),
        (
            fixture.names[2],
            sign(
                2,
                SignedInfos::new(0)
                    .with(BLOCK, block(60))
                    .with(CHECKPOINT, checkpoints[3]),
            )
            .with_proof(InclusionProof::Singular),
        ),
    ];
    for ((name, proof), keypair) in proofs.iter().zip_debug_eq(&fixture.keypairs[..3]) {
        assert!(fixture.keys.contains_key(name));
        proof
            .verify(&public_key(keypair), CHECKPOINT, &checkpoints[3])
            .unwrap();
    }

    let certificate = PqQuorumProof::new(&fixture.committee, proofs).unwrap();
    assert_eq!(certificate.epoch(), 0);
    assert_eq!(
        certificate
            .signers(&fixture.committee)
            .map(|(name, _)| *name)
            .collect::<Vec<_>>(),
        fixture.names[..3]
    );
    certificate
        .verify_checkpoint(&summaries[3], &fixture.committee, &fixture.keys)
        .unwrap();
    // Member 1 signed the first seven checkpoints, so the proofs do not certify checkpoint 8.
    assert!(
        certificate
            .verify_checkpoint(&summaries[8], &fixture.committee, &fixture.keys)
            .is_err()
    );
    // The signers signed the hash as a checkpoint and not as a consensus block.
    assert!(
        certificate
            .verify(&fixture.committee, &fixture.keys, BLOCK, &checkpoints[3])
            .is_err()
    );

    let bytes = bcs::to_bytes(&certificate).unwrap();
    let decoded: PqQuorumProof = bcs::from_bytes(&bytes).unwrap();
    decoded
        .verify_checkpoint(&summaries[3], &fixture.committee, &fixture.keys)
        .unwrap();
}

fn singular_proof(
    fixture: &Fixture,
    member: usize,
    epoch: EpochId,
    hash: SignedHash,
) -> PqSignedProof {
    PqSignedInfos::new_mldsa65(
        SignedInfos::new(epoch).with(CHECKPOINT, hash),
        &fixture.keypairs[member],
    )
    .with_proof(InclusionProof::Singular)
}

#[test]
fn quorum_proof_needs_a_quorum_of_members_of_the_epoch() {
    let fixture = fixture();
    let hash = block(1);
    let proof = |member: usize| {
        (
            fixture.names[member],
            singular_proof(&fixture, member, 0, hash),
        )
    };

    let two = PqQuorumProof::new(&fixture.committee, [proof(0), proof(1)]);
    assert!(matches!(
        two.unwrap_err().as_inner(),
        SuiErrorKind::CertificateRequiresQuorum
    ));

    // A second proof of the same member replaces the first, and adds no stake.
    let repeated = PqQuorumProof::new(&fixture.committee, [proof(0), proof(1), proof(1)]);
    assert!(matches!(
        repeated.unwrap_err().as_inner(),
        SuiErrorKind::CertificateRequiresQuorum
    ));

    let (other_committee, _) = Committee::new_simple_test_committee_of_size(7);
    let stranger = other_committee
        .names()
        .find(|name| !fixture.names.contains(name))
        .unwrap();
    let unknown = PqQuorumProof::new(
        &fixture.committee,
        [proof(0), proof(1), (*stranger, proof(2).1)],
    );
    assert!(matches!(
        unknown.unwrap_err().as_inner(),
        SuiErrorKind::UnknownSigner { .. }
    ));

    let other_epoch = (fixture.names[2], singular_proof(&fixture, 2, 1, hash));
    let wrong_epoch = PqQuorumProof::new(&fixture.committee, [proof(0), proof(1), other_epoch]);
    assert!(matches!(
        wrong_epoch.unwrap_err().as_inner(),
        SuiErrorKind::WrongEpoch { .. }
    ));

    let certificate =
        PqQuorumProof::new(&fixture.committee, [proof(2), proof(0), proof(1)]).unwrap();
    certificate
        .verify(&fixture.committee, &fixture.keys, CHECKPOINT, &hash)
        .unwrap();
    let later_committee =
        Committee::new(1, fixture.committee.voting_rights.iter().cloned().collect());
    assert!(matches!(
        certificate
            .verify(&later_committee, &fixture.keys, CHECKPOINT, &hash)
            .unwrap_err()
            .as_inner(),
        SuiErrorKind::WrongEpoch { .. }
    ));
}

#[test]
fn quorum_proof_verification_rejects_a_bad_member() {
    let fixture = fixture();
    let hash = block(1);
    let proof = |member: usize| {
        (
            fixture.names[member],
            singular_proof(&fixture, member, 0, hash),
        )
    };
    let verify = |certificate: &PqQuorumProof| {
        certificate.verify(&fixture.committee, &fixture.keys, CHECKPOINT, &hash)
    };

    // Member 3 has no registered key.
    let without_key =
        PqQuorumProof::new(&fixture.committee, [proof(0), proof(1), proof(3)]).unwrap();
    assert!(is_invalid_signature(
        verify(&without_key),
        "no post-quantum key"
    ));

    // Member 2 presents a signature that member 0 made.
    let borrowed = (fixture.names[2], proof(0).1);
    let wrong_key = PqQuorumProof::new(&fixture.committee, [proof(0), proof(1), borrowed]).unwrap();
    assert!(is_invalid_signature(verify(&wrong_key), "author"));

    // Member 2 signed another hash.
    let other_hash = (fixture.names[2], singular_proof(&fixture, 2, 0, block(2)));
    let wrong_hash =
        PqQuorumProof::new(&fixture.committee, [proof(0), proof(1), other_hash]).unwrap();
    assert!(is_invalid_signature(
        verify(&wrong_hash),
        "not the given hash"
    ));

    let valid = PqQuorumProof::new(&fixture.committee, [proof(0), proof(1), proof(2)]).unwrap();
    verify(&valid).unwrap();

    // A decoded certificate can name signers without proofs, or signers outside the committee.
    let mut missing_proof = valid.clone();
    missing_proof.proofs.pop();
    assert!(is_invalid_signature(
        verify(&missing_proof),
        "expected 3 proofs"
    ));
    let mut outside = valid.clone();
    outside.signers_map.insert(9);
    outside.proofs.push(proof(2).1);
    assert!(matches!(
        verify(&outside).unwrap_err().as_inner(),
        SuiErrorKind::UnknownSigner { .. }
    ));
    let mut one_signer = valid.clone();
    one_signer.signers_map = [0].into_iter().collect();
    one_signer.proofs.truncate(1);
    assert!(matches!(
        verify(&one_signer).unwrap_err().as_inner(),
        SuiErrorKind::CertificateRequiresQuorum
    ));

    let other_epoch_summary = summary(1, 0);
    assert!(matches!(
        valid
            .verify_checkpoint(&other_epoch_summary, &fixture.committee, &fixture.keys)
            .unwrap_err()
            .as_inner(),
        SuiErrorKind::WrongEpoch { .. }
    ));
}

/// One signer of a certificate costs the signature, 83 bytes of signed infos, and 32 bytes for
/// each level of its checkpoint tree.
#[test]
fn proof_size_per_signer() {
    let fixture = fixture();
    let leaves: Vec<SignedHash> = (0..1u64 << 16)
        .map(|index| {
            let mut bytes = [0; 32];
            bytes[..8].copy_from_slice(&index.to_le_bytes());
            SignedHash::new(bytes)
        })
        .collect();
    let tree = MerkleAccumulator::from_leaves(&leaves);
    let infos = SignedInfos::new(0)
        .with(BLOCK, block(1))
        .with(CHECKPOINT, tree.signed_info());
    assert_eq!(bcs::serialized_size(&infos).unwrap(), 83);
    let proof = PqSignedInfos::new_mldsa65(infos, &fixture.keypairs[0])
        .with_proof(tree.proof(12_345).unwrap());
    proof
        .verify(
            &public_key(&fixture.keypairs[0]),
            CHECKPOINT,
            &leaves[12_345],
        )
        .unwrap();

    let signature = 2 + 1 + 3309;
    let merkle_proof = 1 + 8 + 1 + 16 * 32;
    assert_eq!(
        bcs::serialized_size(&proof).unwrap(),
        83 + signature + merkle_proof
    );
    assert_eq!(83 + signature + merkle_proof, 3917);

    // The other kinds of entries are smaller.
    let singular = SignedInfos::new(0).with(CHECKPOINT, leaves[0]);
    assert_eq!(bcs::serialized_size(&singular).unwrap(), 8 + 1 + 1 + 33);
    assert_eq!(
        bcs::serialized_size(&SignedInfo::MerkleTree(SignedTree::new(leaves[0], 1))).unwrap(),
        41
    );
    assert_eq!(
        bcs::serialized_size(&MerkleTreeProof::default()).unwrap(),
        9
    );
}
