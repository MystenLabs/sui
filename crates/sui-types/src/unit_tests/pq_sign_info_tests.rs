// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::crypto::bcs_signable_test::{Bar, Foo};
use crate::crypto::{AuthorityStrongQuorumSignInfo, DefaultHash, KeypairTraits, SignatureScheme};
use crate::gas::GasCostSummary;
use crate::message_envelope::Message;
use crate::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointContents, CheckpointSummary,
    PqCertifiedCheckpointSummary, PqSignedCheckpointSummary,
};
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::Blake2b256;
use fastcrypto::hash::HashFunction;
use fastcrypto::merkle::{MerkleTree, Node};
use fastcrypto_pq::mldsa44::MLDSA44KeyPair;
use rand::SeedableRng;
use rand::rngs::StdRng;

fn data() -> Foo {
    Foo("data".to_string())
}

fn other() -> Foo {
    Foo("other".to_string())
}

/// Returns a committee of 4 equal members, and a signature from each member. The signatures are in
/// order of committee index.
fn setup() -> (PqCommittee, Vec<PqSignInfo>) {
    setup_with(0, &data(), vec![2500; 4])
}

fn setup_with<T: BcsSignable>(
    epoch: EpochId,
    data: &T,
    stakes: Vec<StakeUnit>,
) -> (PqCommittee, Vec<PqSignInfo>) {
    let (mut committee, mut bls_keys) =
        Committee::new_simple_test_committee_with_normalized_voting_power(stakes.clone());
    assert!(committee.stakes().eq(stakes));
    committee.epoch = epoch;
    bls_keys.sort_by_key(|key| AuthorityName::from(key.public()));

    let mut rng = StdRng::from_seed([0; 32]);
    let mut public_keys = BTreeMap::new();
    let mut signatures = vec![];
    for bls_key in &bls_keys {
        let key = MLDSA44KeyPair::generate(&mut rng);
        let name = AuthorityName::from(bls_key.public());
        public_keys.insert(name, key.public().clone());
        let index = signatures.len();
        let proof = merkle_proof(default_hash(data), index);
        signatures.push(PqSignInfo::new_mldsa44(epoch, data, proof, index as u32, &key).unwrap());
    }
    (
        PqCommittee::new(Arc::new(committee), public_keys),
        signatures,
    )
}

fn signer_name(committee: &PqCommittee, info: &PqSignInfo) -> String {
    committee
        .committee()
        .authority_by_index(info.authority_index)
        .unwrap()
        .concise()
        .to_string()
}

fn proof_path(proof: &fastcrypto::merkle::MerkleProof<Blake2b256>) -> Vec<[u8; 32]> {
    // The fastcrypto proof has no accessor for its path, so this decodes its BCS form.
    bcs::from_bytes::<Vec<Node>>(&bcs::to_bytes(proof).unwrap())
        .unwrap()
        .iter()
        .map(Node::bytes)
        .collect()
}

fn merkle_tree(leaf: [u8; 32], member: usize) -> MerkleTree<Blake2b256> {
    let mut leaves: Vec<_> = (0..member).map(|i| [100 + i as u8; 32]).collect();
    leaves.push(leaf);
    MerkleTree::build_from_serialized(&leaves)
}

/// Returns the proof for `leaf` as the last of `member + 1` leaves. So each member has a different
/// proof, and member 0 has a tree with one leaf.
fn merkle_proof(leaf: [u8; 32], member: usize) -> MerkleProof {
    MerkleProof {
        leaf_index: member as u64,
        path: proof_path(&merkle_tree(leaf, member).get_proof(member).unwrap()),
    }
}

fn certify(committee: &PqCommittee, signatures: &[PqSignInfo]) -> PqQuorumSignInfo {
    PqQuorumSignInfo::new_from_sign_infos(signatures.to_vec(), committee).unwrap()
}

#[test]
fn sign_and_verify() {
    let (committee, signatures) = setup();

    for signature in &signatures {
        let bytes = bcs::to_bytes(signature).unwrap();
        let signature: PqSignInfo = bcs::from_bytes(&bytes).unwrap();
        signature.verify_secure(&data(), &committee).unwrap();
        signature.verify_secure(&other(), &committee).unwrap_err();
    }

    let mut relabeled = signatures[0].clone();
    relabeled.authority_index = signatures[1].authority_index;
    relabeled.verify_secure(&data(), &committee).unwrap_err();

    // The signer set has a gap, and the signatures are not in committee order.
    let signers = [&signatures[3], &signatures[0], &signatures[2]].map(Clone::clone);
    let bytes = bcs::to_bytes(&certify(&committee, &signers)).unwrap();
    let cert: PqQuorumSignInfo = bcs::from_bytes(&bytes).unwrap();
    cert.verify_secure(&data(), &committee).unwrap();
    cert.verify_secure(&other(), &committee).unwrap_err();
}

#[test]
fn leaf_is_type_prefixed_digest() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    // `Bar` has the same BCS bytes as `Foo` but a different type name.
    let bar = Bar("data".to_string());
    assert_eq!(
        bcs::to_bytes(&bar).unwrap(),
        bcs::to_bytes(&data()).unwrap()
    );
    signatures[0].verify_secure(&bar, &committee).unwrap_err();
    cert.verify_secure(&bar, &committee).unwrap_err();
}

#[test]
fn quorum_is_required() {
    let (committee, signatures) = setup();
    let repeated = [&signatures[0], &signatures[1], &signatures[1]].map(Clone::clone);
    for signers in [&signatures[..2], &repeated] {
        let error =
            PqQuorumSignInfo::new_from_sign_infos(signers.to_vec(), &committee).unwrap_err();
        assert!(matches!(
            error.as_inner(),
            SuiErrorKind::CertificateRequiresQuorum
        ));
    }
}

#[test]
fn last_duplicate_signature_is_kept() {
    let (committee, signatures) = setup();
    // This is a well-formed signature by member 2 over other data.
    let (_, other) = setup_with(0, &other(), vec![2500; 4]);
    assert_eq!(other[2].authority_index, signatures[2].authority_index);
    let signers = vec![
        signatures[0].clone(),
        signatures[1].clone(),
        other[2].clone(),
        signatures[2].clone(),
    ];
    let cert = certify(&committee, &signers);
    assert_eq!(cert.merkle_proofs.len(), 3);
    cert.verify_secure(&data(), &committee).unwrap();
}

#[test]
fn sign_infos_can_be_in_any_order() {
    let (committee, signatures) = setup();
    let reversed: Vec<_> = signatures.iter().rev().cloned().collect();
    let cert = certify(&committee, &reversed);
    cert.verify_secure(&data(), &committee).unwrap();
    assert_eq!(
        bcs::to_bytes(&cert).unwrap(),
        bcs::to_bytes(&certify(&committee, &signatures)).unwrap()
    );
}

#[test]
fn stake_is_counted_by_signer() {
    let (committee, signatures) = setup_with(0, &data(), vec![0, 1000, 2000, 7000]);
    let new = |signers: &[PqSignInfo]| {
        PqQuorumSignInfo::new_from_sign_infos(signers.to_vec(), &committee)
    };

    new(&signatures[3..])
        .unwrap()
        .verify_secure(&data(), &committee)
        .unwrap();
    new(&signatures[1..3]).unwrap_err();

    // A member without stake cannot sign.
    signatures[0]
        .verify_secure(&data(), &committee)
        .unwrap_err();
    new(&[signatures[0].clone(), signatures[3].clone()]).unwrap_err();
    let mut cert = new(&signatures[3..]).unwrap();
    cert.signers_map.insert(0);
    cert.merkle_proofs
        .insert(0, signatures[0].merkle_proof.clone());
    cert.signatures.insert(0, signatures[0].signature.clone());
    let error = cert.verify_secure(&data(), &committee).unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::UnknownSigner { .. }),
        "{error:?}"
    );

    for index in [4, u32::MAX] {
        let mut unknown = signatures[3].clone();
        unknown.authority_index = index;
        for error in [
            unknown.verify_secure(&data(), &committee).unwrap_err(),
            new(&[signatures[3].clone(), unknown]).unwrap_err(),
        ] {
            assert!(matches!(
                error.as_inner(),
                SuiErrorKind::UnknownSigner { .. }
            ));
        }
    }
}

#[test]
fn quorum_threshold_is_inclusive() {
    let (committee, signatures) = setup_with(0, &data(), vec![1, 1666, 1667, 6666]);
    let new = |signers: &[&PqSignInfo]| {
        let signers = signers.iter().map(|info| (*info).clone()).collect();
        PqQuorumSignInfo::new_from_sign_infos(signers, &committee)
    };
    new(&[&signatures[3]]).unwrap_err();
    new(&[&signatures[0], &signatures[3]])
        .unwrap()
        .verify_secure(&data(), &committee)
        .unwrap();
}

#[test]
fn epoch_must_match_committee() {
    // The two committees have the same members and keys.
    let (committee, old_signatures) = setup();
    let old_cert = certify(&committee, &old_signatures);
    let (next_committee, signatures) = setup_with(1, &data(), vec![2500; 4]);
    let cert = certify(&next_committee, &signatures);
    cert.verify_secure(&data(), &next_committee).unwrap();

    signatures[0]
        .verify_secure(&data(), &next_committee)
        .unwrap();

    // The signature covers the epoch.
    let mut relabeled = cert.clone();
    relabeled.epoch = 0;
    relabeled.verify_secure(&data(), &committee).unwrap_err();
    let mut relabeled = old_signatures[0].clone();
    relabeled.epoch = 1;
    relabeled
        .verify_secure(&data(), &next_committee)
        .unwrap_err();

    for result in [
        signatures[0].verify_secure(&data(), &committee),
        cert.verify_secure(&data(), &committee),
        old_signatures[0].verify_secure(&data(), &next_committee),
        old_cert.verify_secure(&data(), &next_committee),
    ] {
        assert!(matches!(
            result.unwrap_err().as_inner(),
            SuiErrorKind::WrongEpoch { .. }
        ));
    }
}

#[test]
fn scheme_must_be_mldsa44() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    for scheme in [
        SignatureScheme::BLS12381.flag(),
        SignatureScheme::MLDSA65.flag(),
        u8::MAX,
    ] {
        let mut signature = signatures[0].clone();
        signature.scheme = scheme;
        assert_scheme_error(signature.verify_secure(&data(), &committee));
        let mut cert = cert.clone();
        cert.scheme = scheme;
        assert_scheme_error(cert.verify_secure(&data(), &committee));
    }
}

// An ML-DSA-65 signature is 3309 bytes.
#[test]
fn mldsa65_length_signature_is_rejected() {
    let (committee, signatures) = setup();
    let mut info = signatures[0].clone();
    info.signature = vec![0; 3309];
    let error = info
        .verify_secure(&data(), &committee)
        .unwrap_err()
        .to_string();
    assert!(error.contains("expected 2420 signature bytes"), "{error}");
    let error = PqQuorumSignInfo::new_from_sign_infos(
        vec![info, signatures[1].clone(), signatures[2].clone()],
        &committee,
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("expected 2420 signature bytes"), "{error}");
}

fn assert_scheme_error(result: SuiResult) {
    let error = result.unwrap_err().to_string();
    assert!(error.contains("expected signature scheme"), "{error}");
}

#[test]
fn malformed_certificates_are_rejected() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    let check = |modify: &dyn Fn(&mut PqQuorumSignInfo)| {
        let mut cert = cert.clone();
        modify(&mut cert);
        cert.verify_secure(&data(), &committee).unwrap_err();
    };

    check(&|cert| cert.epoch += 1);
    check(&|cert| cert.scheme = u8::MAX);
    check(&|cert| cert.signatures[1].push(0));
    check(&|cert| {
        cert.signatures[1].pop();
    });
    check(&|cert| cert.signatures[1].clear());
    check(&|cert| {
        cert.signatures.pop();
    });
    check(&|cert| cert.signatures.push(vec![0; MLDSA44Signature::LENGTH]));
    // Only the lengths stay consistent with the signer set, so this fails in the signature
    // check. Signer 0's signature is kept on purpose, and signer 1's is removed.
    check(&|cert| {
        cert.signers_map.remove(0);
        cert.merkle_proofs.remove(0);
        cert.signatures.remove(1);
    });
    let mut extra = cert.clone();
    extra.signers_map.insert(4);
    extra.merkle_proofs.push(MerkleProof::default());
    extra.signatures.push(vec![0; MLDSA44Signature::LENGTH]);
    let error = extra.verify_secure(&data(), &committee).unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::UnknownSigner { .. }),
        "{error:?}"
    );
}

#[test]
fn malformed_signatures_cannot_be_certified() {
    let (committee, signatures) = setup();
    let check = |modify: &dyn Fn(&mut PqSignInfo)| {
        let mut signatures = signatures.clone();
        modify(&mut signatures[0]);
        PqQuorumSignInfo::new_from_sign_infos(signatures, &committee).unwrap_err();
    };

    check(&|info| info.epoch += 1);
    check(&|info| info.scheme = u8::MAX);
    check(&|info| info.signature.push(0));
}

#[test]
fn unknown_scheme_can_be_decoded() {
    let (committee, signatures) = setup();
    let mut cert = certify(&committee, &signatures);
    cert.scheme = u8::MAX;
    cert.signatures[0] = vec![1; 1000];

    let bytes = bcs::to_bytes(&cert).unwrap();
    let cert: PqQuorumSignInfo = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(cert.signatures[0], vec![1; 1000]);
    assert_scheme_error(cert.verify_secure(&data(), &committee));

    let mut info = signatures[0].clone();
    info.scheme = u8::MAX;
    info.merkle_proof = merkle_proof([0; 32], 2);
    info.signature = vec![1; 1000];
    let info: PqSignInfo = bcs::from_bytes(&bcs::to_bytes(&info).unwrap()).unwrap();
    assert_eq!(
        (info.merkle_proof.path.len(), info.signature.len()),
        (2, 1000)
    );
    assert_scheme_error(info.verify_secure(&data(), &committee));
}

#[test]
fn mldsa44_signs_merkle_root() {
    let mut rng = StdRng::from_seed([0; 32]);
    let key = MLDSA44KeyPair::generate(&mut rng);
    let digest = default_hash(&data());
    let prefixed = [b"Foo::".as_slice(), &bcs::to_bytes(&data()).unwrap()].concat();
    assert_eq!(digest, DefaultHash::digest(prefixed).digest);
    for member in [0, 3] {
        let proof = merkle_proof(digest, member);
        let info = PqSignInfo::new_mldsa44(7, &data(), proof, 0, &key).unwrap();
        let root = merkle_tree(digest, member).root().bytes();
        let signature = MLDSA44Signature::from_bytes(&info.signature).unwrap();
        let message = |intent: Intent, epoch: EpochId| {
            let mut bytes = bcs::to_bytes(&IntentMessage::new(intent, root)).unwrap();
            bytes.extend(bcs::to_bytes(&epoch).unwrap());
            bytes
        };
        let verify = |message: Vec<u8>| key.public().verify(&message, &signature);
        let sui = Intent::sui_app;
        verify(message(sui(IntentScope::BlockMerkleRoot), 7)).unwrap();
        verify(message(sui(IntentScope::BlockMerkleRoot), 8)).unwrap_err();
        verify(message(sui(IntentScope::CheckpointSummary), 7)).unwrap_err();
        verify(message(
            Intent::consensus_app(IntentScope::BlockMerkleRoot),
            7,
        ))
        .unwrap_err();
        verify(root.to_vec()).unwrap_err();
        // The scope, version and app ID (0 is Sui) bytes, the root, and the epoch in little-endian
        // order.
        assert_eq!(
            Hex::encode(root_message(&root, 7)),
            format!("0a0000{}0700000000000000", Hex::encode(root))
        );
    }
}

/// These bytes are fixed so that a change to the Merkle tree rules in fastcrypto fails this test.
#[test]
fn merkle_root_is_stable() {
    let digest = default_hash(&data());
    let one_leaf = MerkleProof::default().root(&digest).unwrap();
    let four_leaves = merkle_proof(digest, 3).root(&digest).unwrap();
    // This is the third of three leaves, so the first sibling is an empty subtree.
    let three_leaves = MerkleProof {
        leaf_index: 2,
        path: [
            "0000000000000000000000000000000000000000000000000000000000000000",
            "5a38c7dbd8bb68914c18ed9ee92058e2d2698dc891233abdf3dcb84d2cd362bc",
        ]
        .map(|hash| Hex::decode(hash).unwrap().try_into().unwrap())
        .to_vec(),
    };
    assert_eq!(three_leaves, merkle_proof(digest, 2));
    assert_eq!(
        Hex::encode(three_leaves.root(&digest).unwrap()),
        "2379a7bff53b8efef62f3d27883f41051f29bb49124b020ac1527e05f277c9b4"
    );
    assert_eq!(
        Hex::encode(digest),
        "b61a1fdf78cbb17f28016668fc744b142dca73adc8bfbbfd5cadc191c43cac4b"
    );
    assert_eq!(
        Hex::encode(one_leaf),
        "e1b51f728821042fe4da3ca80524619f60001881a1b6e26d565e10183e19a4f6"
    );
    assert_eq!(
        Hex::encode(four_leaves),
        "711cb9804dd1b507e1f52c289b2189c580647d826741aecc932b3e5a7067e8f1"
    );
}

#[test]
fn signer_rejects_invalid_merkle_proof() {
    let key = MLDSA44KeyPair::generate(&mut StdRng::from_seed([0; 32]));
    for (proof, text) in [
        (
            MerkleProof {
                leaf_index: 0,
                path: vec![[0; 32]; MAX_MERKLE_PROOF_LENGTH + 1],
            },
            "more than 31",
        ),
        (
            MerkleProof {
                leaf_index: 1 << 2,
                path: vec![[0; 32]; 2],
            },
            "does not fit",
        ),
    ] {
        let error = PqSignInfo::new_mldsa44(0, &data(), proof, 0, &key)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains(text), "{error}");
    }
}

#[test]
fn every_merkle_proof_is_verified() {
    let (committee, signatures) = setup();
    for signature in &signatures {
        signature.verify_secure(&data(), &committee).unwrap();
    }
    let cert = certify(&committee, &signatures);
    cert.verify_secure(&data(), &committee).unwrap();

    // Member 0 has a tree with one leaf and an empty proof, so some changes start at member 1.
    let check_from = |first: usize, modify: &dyn Fn(&mut MerkleProof)| {
        for (index, info) in signatures.iter().enumerate().skip(first) {
            let mut info = info.clone();
            modify(&mut info.merkle_proof);
            info.verify_secure(&data(), &committee).unwrap_err();

            let mut cert = cert.clone();
            modify(&mut cert.merkle_proofs[index]);
            cert.verify_secure(&data(), &committee).unwrap_err();
        }
    };
    check_from(0, &|proof| proof.leaf_index += 1);
    check_from(0, &|proof| proof.leaf_index ^= 1);
    check_from(0, &|proof| proof.path.push([0; 32]));
    check_from(0, &|proof| proof.path.insert(0, [0; 32]));
    check_from(1, &|proof| proof.path[0][0] ^= 1);
    check_from(1, &|proof| {
        proof.path.pop();
    });
    check_from(1, &|proof| proof.path.clear());

    let mut swapped = cert.clone();
    swapped.merkle_proofs.swap(1, 2);
    swapped.verify_secure(&data(), &committee).unwrap_err();
}

#[test]
fn merkle_proof_count_must_match_signers() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    let mut missing = cert.clone();
    missing.merkle_proofs.pop();
    let mut extra = cert.clone();
    extra.merkle_proofs.push(MerkleProof::default());
    for cert in [missing, extra] {
        let error = cert.verify_secure(&data(), &committee).unwrap_err();
        assert!(error.to_string().contains("Merkle proofs"), "{error}");
    }
}

#[test]
fn merkle_proof_length_is_limited() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    for length in [MAX_MERKLE_PROOF_LENGTH, MAX_MERKLE_PROOF_LENGTH + 1] {
        let proof = MerkleProof {
            leaf_index: 0,
            path: vec![[0; 32]; length],
        };
        let mut info = signatures[0].clone();
        info.merkle_proof = proof.clone();
        let mut cert = cert.clone();
        cert.merkle_proofs[0] = proof;
        for error in [
            info.verify_secure(&data(), &committee).unwrap_err(),
            cert.verify_secure(&data(), &committee).unwrap_err(),
        ] {
            // A proof of the maximum length produces a root, so only the signature check fails.
            let error = error.to_string();
            if length == MAX_MERKLE_PROOF_LENGTH {
                assert!(
                    !error.contains("Merkle proof") && !error.contains("does not fit"),
                    "{error}"
                );
            } else {
                assert!(error.contains("more than 31"), "{error}");
            }
        }
    }
}

#[test]
fn one_signature_covers_every_leaf() {
    let (committee, _) = setup();
    // `setup` generates the members' keys in this order from this seed.
    let mut rng = StdRng::from_seed([0; 32]);
    let keys: Vec<_> = (0..4).map(|_| MLDSA44KeyPair::generate(&mut rng)).collect();
    let values = [data(), other(), Foo("third".to_string())];
    let tree = MerkleTree::<Blake2b256>::build_from_serialized(
        values.iter().map(default_hash).collect::<Vec<_>>(),
    );
    let proof = |index: usize| MerkleProof {
        leaf_index: index as u64,
        path: proof_path(&tree.get_proof(index).unwrap()),
    };
    // Each member signs the root once.
    let signed: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(member, key)| {
            PqSignInfo::new_mldsa44(0, &values[0], proof(0), member as u32, key).unwrap()
        })
        .collect();
    for (index, value) in values.iter().enumerate() {
        let with_proof = |leaf: usize| {
            signed
                .iter()
                .map(|info| PqSignInfo {
                    merkle_proof: proof(leaf),
                    ..info.clone()
                })
                .collect::<Vec<_>>()
        };
        let infos = with_proof(index);
        infos[0].verify_secure(value, &committee).unwrap();
        certify(&committee, &infos)
            .verify_secure(value, &committee)
            .unwrap();
        // The proof of another leaf does not verify this value.
        let infos = with_proof((index + 1) % values.len());
        infos[0].verify_secure(value, &committee).unwrap_err();
        certify(&committee, &infos)
            .verify_secure(value, &committee)
            .unwrap_err();
    }
}

#[test]
fn deep_merkle_proof_verifies() {
    let (committee, signatures) = setup();
    // `setup` generates member 0's key first from this seed.
    let key = MLDSA44KeyPair::generate(&mut StdRng::from_seed([0; 32]));
    for leaf_index in [(1 << 30) + 5, (1 << MAX_MERKLE_PROOF_LENGTH) - 1] {
        let proof = MerkleProof {
            leaf_index,
            path: vec![[7; 32]; MAX_MERKLE_PROOF_LENGTH],
        };
        let info = PqSignInfo::new_mldsa44(0, &data(), proof, 0, &key).unwrap();
        info.verify_secure(&data(), &committee).unwrap();
        let mut signers = signatures[1..].to_vec();
        signers.push(info.clone());
        certify(&committee, &signers)
            .verify_secure(&data(), &committee)
            .unwrap();

        let mut moved = info;
        moved.merkle_proof.leaf_index ^= 1 << 29;
        moved.verify_secure(&data(), &committee).unwrap_err();
    }
}

#[test]
fn errors_name_the_signer() {
    let (committee, signatures) = setup();
    let author = format!("author: {}", signer_name(&committee, &signatures[1]));
    let cert = certify(&committee, &signatures);

    let mut info = signatures[1].clone();
    info.merkle_proof.leaf_index = 100;
    let mut bad_proof = cert.clone();
    bad_proof.merkle_proofs[1].leaf_index = 100;
    let mut long_signature = signatures[1].clone();
    long_signature.signature.push(0);
    for (result, text) in [
        (info.verify_secure(&data(), &committee), "does not fit"),
        (bad_proof.verify_secure(&data(), &committee), "does not fit"),
        (
            long_signature.verify_secure(&data(), &committee),
            "expected 2420 signature bytes",
        ),
        (
            PqQuorumSignInfo::new_from_sign_infos(
                vec![
                    signatures[0].clone(),
                    long_signature.clone(),
                    signatures[2].clone(),
                ],
                &committee,
            )
            .map(|_| ()),
            "expected 2420 signature bytes",
        ),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains(text) && error.contains(&author), "{error}");
        assert_eq!(
            error.matches("Signature is not valid").count(),
            1,
            "{error}"
        );
    }

    let (committee, signatures) = setup_with(0, &data(), vec![0, 1000, 2000, 7000]);
    let error = signatures[0]
        .verify_secure(&data(), &committee)
        .unwrap_err();
    let SuiErrorKind::UnknownSigner { signer, .. } = error.as_inner() else {
        panic!("{error:?}");
    };
    assert_eq!(
        signer.as_deref(),
        Some(signer_name(&committee, &signatures[0]).as_str())
    );
}

#[test]
fn mldsa44_signatures_must_be_in_committee_order() {
    let (committee, signatures) = setup();
    let mut cert = certify(&committee, &signatures);
    cert.signatures.rotate_left(1);
    cert.verify_secure(&data(), &committee).unwrap_err();
}

#[test]
fn every_mldsa44_signature_is_verified() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    for index in 0..signatures.len() {
        let mut cert = cert.clone();
        cert.signatures[index][100] ^= 1;
        cert.verify_secure(&data(), &committee).unwrap_err();
    }
}

#[test]
fn mldsa44_signer_must_be_in_committee() {
    let (committee, signatures) = setup();
    let mut cert = certify(&committee, &signatures);
    cert.signers_map.insert(4);
    cert.merkle_proofs.push(MerkleProof::default());
    cert.signatures.push(vec![0; MLDSA44Signature::LENGTH]);
    let error = cert.verify_secure(&data(), &committee).unwrap_err();
    assert!(matches!(
        error.as_inner(),
        SuiErrorKind::UnknownSigner { .. }
    ));
}

#[test]
fn json_signature_is_base64() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    let json = serde_json::to_value(&signatures[0]).unwrap();
    assert!(json["signature"] == Base64::from_bytes(&signatures[0].signature).encoded());
    let json = serde_json::to_value(&cert).unwrap();
    assert!(json["signatures"][1] == Base64::from_bytes(&cert.signatures[1]).encoded());

    let proof = &signatures[1].merkle_proof;
    let json = serde_json::to_value(&signatures[1]).unwrap();
    assert!(json["merkle_proof"]["path"][0] == Base64::from_bytes(&proof.path[0]).encoded());
    let info: PqSignInfo = serde_json::from_value(json).unwrap();
    assert_eq!(&info.merkle_proof, proof);
    info.verify_secure(&data(), &committee).unwrap();
}

#[test]
fn json_certificate_round_trip() {
    let (committee, signatures) = setup();
    let json = serde_json::to_string(&certify(&committee, &signatures)).unwrap();
    let cert: PqQuorumSignInfo = serde_json::from_str(&json).unwrap();
    cert.verify_secure(&data(), &committee).unwrap();
}

#[test]
fn certificate_encoding() {
    let (committee, signatures) = setup();
    let signers = [3, 0, 2].map(|index| signatures[index].clone());
    let cert = certify(&committee, &signers);
    let expected = [0, 2, 3].map(|index| signatures[index].signature.clone());
    assert_eq!(cert.scheme, 0x0a);
    assert!(cert.signatures == expected);
}

#[test]
fn mldsa44_keys_are_matched_by_name() {
    let (committee, signatures) = setup();
    let keys = &committee.keys;
    let members: BTreeMap<_, _> = committee
        .committee()
        .names()
        .copied()
        .zip_debug_eq(keys.iter().map(|key| key.clone().unwrap()))
        .collect();

    let (larger_committee, _) = Committee::new_simple_test_committee_of_size(20);
    let mut extra: BTreeMap<_, _> = larger_committee
        .names()
        .map(|name| (*name, keys[0].clone().unwrap()))
        .collect();
    extra.extend(members);
    assert!(committee.committee().names().next() != extra.keys().next());
    let with_extra = PqCommittee::new(committee.committee.clone(), extra);
    certify(&committee, &signatures)
        .verify_secure(&data(), &with_extra)
        .unwrap();
}

/// Returns the committee of `setup` without the ML-DSA-44 keys of the first `missing` members.
fn without_keys(committee: &PqCommittee, missing: usize) -> PqCommittee {
    let keys = &committee.keys;
    let keys = committee
        .committee()
        .names()
        .copied()
        .zip_debug_eq(keys.iter().cloned())
        .skip(missing)
        .map(|(name, key)| (name, key.unwrap()))
        .collect();
    PqCommittee::new(committee.committee.clone(), keys)
}

#[test]
fn member_without_mldsa44_key_cannot_sign() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    let partial = without_keys(&committee, 1);
    let authority = signer_name(&committee, &signatures[0]);

    let error = signatures[0]
        .verify_secure(&data(), &partial)
        .unwrap_err()
        .to_string();
    assert!(error.contains("has no ML-DSA-44 key"), "{error}");
    assert!(error.contains(&authority), "{error}");
    signatures[1].verify_secure(&data(), &partial).unwrap();

    let error = cert
        .verify_secure(&data(), &partial)
        .unwrap_err()
        .to_string();
    assert!(error.contains("has no ML-DSA-44 key"), "{error}");
    assert!(error.contains(&authority), "{error}");

    let error = PqQuorumSignInfo::new_from_sign_infos(signatures.clone(), &partial)
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("has no ML-DSA-44 key"), "{error}");

    // The other three members hold 7500 of 10000 stake, which is a quorum.
    certify(&partial, &signatures[1..])
        .verify_secure(&data(), &partial)
        .unwrap();
}

#[test]
fn missing_mldsa44_keys_keep_stake_threshold() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);

    // The two members with keys hold 5000 of 10000 stake, which is not a quorum.
    let partial = without_keys(&committee, 2);
    assert!(matches!(
        PqQuorumSignInfo::new_from_sign_infos(signatures[2..].to_vec(), &partial)
            .err()
            .unwrap()
            .as_inner(),
        SuiErrorKind::CertificateRequiresQuorum
    ));
    let mut cert_of_two = cert.clone();
    cert_of_two.signers_map = [2, 3].into_iter().collect();
    cert_of_two.merkle_proofs = cert.merkle_proofs[2..].to_vec();
    cert_of_two.signatures = cert.signatures[2..].to_vec();
    assert!(matches!(
        cert_of_two
            .verify_secure(&data(), &partial)
            .unwrap_err()
            .as_inner(),
        SuiErrorKind::CertificateRequiresQuorum
    ));

    // A committee with no keys can be built, but it can never certify.
    let empty = without_keys(&committee, 4);
    assert!(cert.verify_secure(&data(), &empty).is_err());
}

#[test]
fn legacy_reader_rejects_pq_certificate() {
    let (committee, signatures) = setup();
    let bytes = bcs::to_bytes(&certify(&committee, &signatures)).unwrap();
    assert!(bcs::from_bytes::<AuthorityStrongQuorumSignInfo>(&bytes).is_err());
}

#[test]
fn checkpoint_envelope() {
    let summary = |epoch| CheckpointSummary {
        epoch,
        sequence_number: 1,
        network_total_transactions: 0,
        content_digest: *CheckpointContents::new_with_digests_only_for_tests([]).digest(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: GasCostSummary::default(),
        timestamp_ms: 0,
        checkpoint_commitments: vec![],
        end_of_epoch_data: None,
        version_specific_data: vec![],
    };

    // The signatures are for epoch 0 and are valid in both cases.
    for epoch in [0, 1] {
        let summary = summary(epoch);
        let (committee, signatures) = setup_with(0, &summary, vec![2500; 4]);
        let check = |result: SuiResult| match epoch {
            0 => result.unwrap(),
            _ => assert!(matches!(
                result.unwrap_err().as_inner(),
                SuiErrorKind::WrongEpoch { .. }
            )),
        };

        let signed = PqSignedCheckpointSummary::new_from_data_and_sig(
            summary.clone(),
            signatures[0].clone(),
        );
        check(signed.verify_authority_signatures(&committee));

        let pq = PqCertifiedCheckpointSummary::new_from_data_and_sig(
            summary.clone(),
            certify(&committee, &signatures),
        );
        let bytes = bcs::to_bytes(&pq).unwrap();
        assert!(bcs::from_bytes::<CertifiedCheckpointSummary>(&bytes).is_err());
        let pq: PqCertifiedCheckpointSummary = bcs::from_bytes(&bytes).unwrap();
        check(pq.verify_authority_signatures(&committee));

        assert_eq!(default_hash(&summary), summary.digest().into_inner());

        // In the other epoch, the epoch check fails before the signature is checked.
        if epoch == 0 {
            let mut other_summary = summary;
            other_summary.timestamp_ms += 1;
            PqSignedCheckpointSummary::new_from_data_and_sig(
                other_summary.clone(),
                signatures[0].clone(),
            )
            .verify_authority_signatures(&committee)
            .unwrap_err();
            PqCertifiedCheckpointSummary::new_from_data_and_sig(other_summary, pq.into_sig())
                .verify_authority_signatures(&committee)
                .unwrap_err();
        }
    }
}
