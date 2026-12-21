// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::crypto::bcs_signable_test::{Bar, Foo};
use crate::crypto::{AuthorityStrongQuorumSignInfo, DefaultHash, KeypairTraits, SignatureScheme};
use crate::gas::GasCostSummary;
use crate::message_envelope::Message;
use crate::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointCommitment, CheckpointContents, CheckpointSummary,
    ECMHLiveObjectSetDigest, EndOfEpochData, PQCommittee, PqCertifiedCheckpointSummary,
    PqSignedCheckpointSummary,
};
use crate::sui_system_state::validator_pq_pubkey::ValidatorPqPublicKey;
use crate::supported_protocol_versions::ProtocolVersion;
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::Blake2b256;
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
        PqCommittee::new(Arc::new(committee), public_keys, SAMPLED, SALT).unwrap(),
        signatures,
    )
}

impl PqCommittee {
    /// Returns the same committee with another quorum rule.
    fn with_quorum(&self, sampled_quorum: SampledQuorum) -> Self {
        Self {
            committee: self.committee.clone(),
            keys: self.keys.clone(),
            sampled_quorum: Some(sampled_quorum),
            salt: self.salt,
        }
    }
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
    cert.schemes.insert(0, signatures[0].scheme);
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
        cert.schemes[1] = scheme;
        let error = cert.verify_secure(&data(), &committee).unwrap_err();
        let signer = signer_name(&committee, &signatures[1]);
        assert!(error.to_string().contains(&signer), "{error}");
        assert_scheme_error(Err(error));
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
    check(&|cert| cert.schemes[1] = u8::MAX);
    check(&|cert| {
        cert.schemes.pop();
    });
    check(&|cert| cert.schemes.push(VALIDATOR_MLDSA44_FLAG));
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
        cert.schemes.remove(0);
        cert.merkle_proofs.remove(0);
        cert.signatures.remove(1);
    });
    let mut extra = cert.clone();
    extra.signers_map.insert(4);
    extra.schemes.push(VALIDATOR_MLDSA44_FLAG);
    extra.merkle_proofs.push(MerkleProof::default());
    extra.signatures.push(vec![0; MLDSA44Signature::LENGTH]);
    let wide = committee.with_quorum(SampledQuorum {
        size: 64,
        threshold: 1,
    });
    let subcommittee = wide.subcommittee(0).unwrap();
    for error in [
        extra.verify_secure(&data(), &committee).unwrap_err(),
        extra
            .verify_secure_sampled(&data(), &wide, &subcommittee)
            .unwrap_err(),
    ] {
        assert!(
            matches!(error.as_inner(), SuiErrorKind::UnknownSigner { .. }),
            "{error:?}"
        );
    }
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
    cert.schemes[0] = u8::MAX;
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
    cert.schemes.push(VALIDATOR_MLDSA44_FLAG);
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
    assert_eq!(cert.schemes, [0x0a; 3]);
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
    let with_extra = PqCommittee::new(committee.committee.clone(), extra, SAMPLED, SALT).unwrap();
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
    PqCommittee::new(committee.committee.clone(), keys, SAMPLED, SALT).unwrap()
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
    cert_of_two.schemes = cert.schemes[2..].to_vec();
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

#[test]
fn subcommittee_depends_on_the_salt() {
    let (committee, signatures) = setup();
    let other = PqCommittee {
        salt: CheckpointDigest::new([0xa5; 32]),
        ..committee.with_quorum(SAMPLED)
    };
    let seats = |committee: &PqCommittee| {
        (0..8)
            .map(|seed| committee.subcommittee(seed).unwrap().seats().collect())
            .collect::<Vec<Vec<_>>>()
    };
    assert_ne!(seats(&committee), seats(&other));

    // A subcommittee drawn with another salt does not verify, even if it holds every member.
    let every_seat = SampledQuorum {
        size: 4,
        threshold: 1,
    };
    let seed = (0..)
        .find(|seed| {
            other
                .with_quorum(every_seat)
                .subcommittee(*seed)
                .unwrap()
                .seats()
                .count()
                == 4
        })
        .unwrap();
    let foreign = other.with_quorum(every_seat).subcommittee(seed).unwrap();
    let cert = certify(&committee, &signatures);
    let error = cert
        .verify_secure_sampled(&data(), &committee, &foreign)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(e) if e.contains("salt")),
        "{error:?}"
    );
}

#[test]
fn subcommittee_must_match_the_quorum() {
    let (committee, signatures) = setup();
    let cert = certify(&committee, &signatures);
    let sampled = committee.with_quorum(SAMPLED);
    let lenient = committee.with_quorum(SampledQuorum {
        size: 4,
        threshold: 1,
    });
    // Only the size differs, so this fails if the check compares only thresholds.
    let larger = committee.with_quorum(SampledQuorum {
        size: 4,
        threshold: SAMPLED.threshold,
    });
    let stake_only = PqCommittee {
        sampled_quorum: None,
        ..committee.with_quorum(SAMPLED)
    };
    cert.verify_secure_sampled(&data(), &sampled, &sampled.subcommittee(0).unwrap())
        .unwrap();
    cert.verify_secure_sampled(&data(), &stake_only, &stake_only.subcommittee(0).unwrap())
        .unwrap();
    for (verifier, drawer) in [
        (&stake_only, &lenient),
        (&sampled, &lenient),
        (&sampled, &larger),
        (&sampled, &stake_only),
    ] {
        let error = cert
            .verify_secure_sampled(&data(), verifier, &drawer.subcommittee(0).unwrap())
            .unwrap_err();
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(e) if e.contains("sampled quorum")),
            "{error:?}"
        );
    }
}

/// Every test committee draws with this salt, so that the pinned draws can be reproduced.
const SALT: CheckpointDigest = CheckpointDigest::new([0x5a; 32]);

const SAMPLED: SampledQuorum = SampledQuorum {
    size: 3,
    threshold: 2,
};

/// Returns the first seed at or after `start` whose subcommittee leaves out at least one member and
/// gives no member the threshold alone.
fn seed_with_outsider(committee: &PqCommittee, quorum: SampledQuorum, start: u64) -> u64 {
    (start..)
        .find(|seed| {
            let subcommittee = committee.with_quorum(quorum).subcommittee(*seed).unwrap();
            subcommittee.seats().count() < committee.committee().num_members()
                && subcommittee
                    .seats()
                    .all(|(_, seats)| seats < quorum.threshold)
        })
        .unwrap()
}

/// Splits the signatures into those of subcommittee members and those of other members.
fn split_by_seat(
    subcommittee: &Subcommittee,
    signatures: &[PqSignInfo],
) -> (Vec<PqSignInfo>, Vec<PqSignInfo>) {
    let members: BTreeMap<u32, u32> = subcommittee.seats().collect();
    let (inside, outside): (Vec<_>, Vec<_>) = signatures
        .iter()
        .enumerate()
        .partition(|(index, _)| members.contains_key(&(*index as u32)));
    let strip = |v: Vec<(usize, &PqSignInfo)>| v.into_iter().map(|(_, s)| s.clone()).collect();
    (strip(inside), strip(outside))
}

#[test]
fn subcommittee_is_deterministic() {
    let (committee, _) = setup();
    let quorum = SampledQuorum {
        size: 64,
        threshold: 43,
    };
    let subcommittee = committee.with_quorum(quorum).subcommittee(7).unwrap();
    assert_eq!(
        subcommittee,
        committee.with_quorum(quorum).subcommittee(7).unwrap()
    );
    assert_ne!(
        subcommittee.seats().collect::<Vec<_>>(),
        committee
            .with_quorum(quorum)
            .subcommittee(8)
            .unwrap()
            .seats()
            .collect::<Vec<_>>()
    );
    assert_eq!(subcommittee.threshold(), Some(43));
    assert_eq!(subcommittee.epoch(), 0);
    assert_eq!(
        subcommittee.seats().map(|(_, seats)| seats).sum::<u32>(),
        64
    );

    // The draw is part of the protocol, so it must not change.
    let small = committee.subcommittee(0).unwrap();
    assert_eq!(small.seats().collect::<Vec<_>>(), vec![(1, 1), (3, 2)]);
}

#[test]
fn subcommittee_follows_stake() {
    let (committee, _) = setup_with(0, &data(), vec![0, 1000, 2000, 7000]);
    let subcommittee = committee
        .with_quorum(SampledQuorum {
            size: 4096,
            threshold: 1,
        })
        .subcommittee(0)
        .unwrap();
    let seats: BTreeMap<u32, u32> = subcommittee.seats().collect();
    // A member with zero stake is never drawn.
    assert!(!seats.contains_key(&0));
    for (index, stake) in [(1, 1000), (2, 2000), (3, 7000)] {
        let expected = 4096.0 * stake as f64 / 10000.0;
        let actual = seats[&index] as f64;
        assert!((actual - expected).abs() < expected * 0.15, "{seats:?}");
    }
}

#[test]
fn sampled_quorum_must_be_valid() {
    let (committee, _) = setup();
    let new = |size, threshold| {
        PqCommittee::new(
            committee.committee.clone(),
            BTreeMap::new(),
            SampledQuorum { size, threshold },
            SALT,
        )
    };
    // The committee has 4 members.
    for (size, threshold) in [(0, 0), (3, 0), (3, 4), (5, 1)] {
        let error = new(size, threshold).err().unwrap();
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(_)),
            "{error:?}"
        );
    }
    let committee = new(4, 4).unwrap();
    assert_eq!(committee.sampled_quorum().unwrap().size, 4);
    committee.subcommittee(0).unwrap();
}

#[test]
fn sampled_quorum_counts_seats() {
    let (committee, signatures) = setup();
    let seed = seed_with_outsider(&committee, SAMPLED, 0);
    let subcommittee = committee.subcommittee(seed).unwrap();
    let (inside, outside) = split_by_seat(&subcommittee, &signatures);
    assert!(inside.len() >= 2 && !outside.is_empty());

    // Two members hold two seats and 5000 stake, which is not a quorum of stake.
    let cert = PqQuorumSignInfo::new_from_sign_infos_sampled(
        inside[..2].to_vec(),
        &committee,
        &subcommittee,
    )
    .unwrap();
    cert.verify_secure_sampled(&data(), &committee, &subcommittee)
        .unwrap();
    // A reader that uses the stake rule rejects the certificate.
    let error = cert.verify_secure(&data(), &committee).unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
        "{error:?}"
    );
    cert.verify_secure_sampled(&other(), &committee, &subcommittee)
        .unwrap_err();

    // One seat is below the threshold of two.
    for signers in [&inside[..1], &[inside[0].clone(), inside[0].clone()]] {
        let error = PqQuorumSignInfo::new_from_sign_infos_sampled(
            signers.to_vec(),
            &committee,
            &subcommittee,
        )
        .unwrap_err();
        assert!(
            matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
            "{error:?}"
        );
    }
    let mut cert_of_one = cert.clone();
    cert_of_one.signers_map = cert.signers_map.iter().take(1).collect();
    cert_of_one.schemes.truncate(1);
    cert_of_one.merkle_proofs.truncate(1);
    cert_of_one.signatures.truncate(1);
    let error = cert_of_one
        .verify_secure_sampled(&data(), &committee, &subcommittee)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
        "{error:?}"
    );
}

#[test]
fn sampled_quorum_rejects_outsiders() {
    let (committee, signatures) = setup();
    let seed = seed_with_outsider(&committee, SAMPLED, 0);
    let subcommittee = committee.subcommittee(seed).unwrap();
    let (inside, outside) = split_by_seat(&subcommittee, &signatures);
    let outsider = signer_name(&committee, &outside[0]);
    let check = |error: SuiError| {
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidSignature { .. }),
            "{error:?}"
        );
        let error = error.to_string();
        assert!(error.contains("not in the subcommittee"), "{error}");
        assert!(error.contains(&outsider), "{error}");
    };

    // The outsider's signature is valid, but it does not count.
    outside[0].verify_secure(&data(), &committee).unwrap();

    // The two signers hold 5000 stake, which is not a quorum of stake.
    let signers = vec![inside[0].clone(), outside[0].clone()];
    check(
        PqQuorumSignInfo::new_from_sign_infos_sampled(signers.clone(), &committee, &subcommittee)
            .unwrap_err(),
    );
    // This certificate is built without the seat check.
    let mut cert = certify(&committee, &signatures);
    let indexes: Vec<u32> = signers.iter().map(|s| s.authority_index).collect();
    let keep: Vec<bool> = cert
        .signers_map
        .iter()
        .map(|index| indexes.contains(&index))
        .collect();
    cert.signers_map = indexes.iter().copied().collect();
    cert.schemes.truncate(indexes.len());
    let mut kept = keep.iter();
    cert.merkle_proofs.retain(|_| *kept.next().unwrap());
    let mut kept = keep.iter();
    cert.signatures.retain(|_| *kept.next().unwrap());
    check(
        cert.verify_secure_sampled(&data(), &committee, &subcommittee)
            .unwrap_err(),
    );
}

#[test]
fn sampled_quorum_falls_back_to_stake() {
    let (committee, signatures) = setup();
    let seed = seed_with_outsider(&committee, SAMPLED, 0);
    let subcommittee = committee.subcommittee(seed).unwrap();
    let (inside, outside) = split_by_seat(&subcommittee, &signatures);

    // Three members hold 7500 stake, which is a quorum, and one of them holds no seat.
    let mut signers = inside[..2].to_vec();
    signers.push(outside[0].clone());
    for signers in [signers, signatures.clone()] {
        certify(&committee, &signers)
            .verify_secure_sampled(&data(), &committee, &subcommittee)
            .unwrap();
        PqQuorumSignInfo::new_from_sign_infos_sampled(signers, &committee, &subcommittee)
            .unwrap()
            .verify_secure_sampled(&data(), &committee, &subcommittee)
            .unwrap();
    }
}

#[test]
fn sampled_quorum_needs_matching_epoch() {
    let quorum = SampledQuorum {
        size: 64,
        threshold: 1,
    };
    let committee = setup().0.with_quorum(quorum);
    let (next_committee, signatures) = setup_with(1, &data(), vec![2500; 4]);
    let next_committee = next_committee.with_quorum(quorum);
    let subcommittee = committee
        .with_quorum(SampledQuorum {
            size: 64,
            threshold: 1,
        })
        .subcommittee(0)
        .unwrap();
    let next_subcommittee = next_committee
        .with_quorum(SampledQuorum {
            size: 64,
            threshold: 1,
        })
        .subcommittee(0)
        .unwrap();
    let cert = PqQuorumSignInfo::new_from_sign_infos_sampled(
        signatures.clone(),
        &next_committee,
        &next_subcommittee,
    )
    .unwrap();
    cert.verify_secure_sampled(&data(), &next_committee, &next_subcommittee)
        .unwrap();
    for error in [
        cert.verify_secure_sampled(&data(), &next_committee, &subcommittee)
            .unwrap_err(),
        PqQuorumSignInfo::new_from_sign_infos_sampled(signatures, &next_committee, &subcommittee)
            .unwrap_err(),
    ] {
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(_)),
            "{error:?}"
        );
    }
}

#[test]
fn checkpoint_subcommittee_uses_sequence_number() {
    let (committee, _) = setup();
    let sequence_number = seed_with_outsider(&committee, SAMPLED, 1);
    let summary = |sequence_number| CheckpointSummary {
        epoch: 0,
        sequence_number,
        network_total_transactions: 0,
        content_digest: *CheckpointContents::new_with_digests_only_for_tests([]).digest(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: GasCostSummary::default(),
        timestamp_ms: 0,
        checkpoint_commitments: vec![],
        end_of_epoch_data: None,
        version_specific_data: vec![],
    };
    let checkpoint = summary(sequence_number);
    let (committee, signatures) = setup_with(0, &checkpoint, vec![2500; 4]);
    let subcommittee = committee.subcommittee(sequence_number).unwrap();
    let (inside, _) = split_by_seat(&subcommittee, &signatures);
    // Two members hold 5000 stake, so the certificate does not meet the stake rule.
    let signers = inside[..2].to_vec();

    let cert = PqCertifiedCheckpointSummary::new_sampled(
        checkpoint.clone(),
        signers.clone(),
        &committee,
        &subcommittee,
    )
    .unwrap();
    cert.verify_authority_signatures_sampled(&committee, &subcommittee)
        .unwrap();
    let error = cert.verify_authority_signatures(&committee).unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
        "{error:?}"
    );

    // The certificate does not meet a rule that needs every seat of a larger subcommittee, which
    // draws all four members.
    let strict = committee.with_quorum(SampledQuorum {
        size: 64,
        threshold: 64,
    });
    let every_seat = strict.subcommittee(sequence_number).unwrap();
    assert_eq!(every_seat.seats().count(), 4);
    let error = cert
        .verify_authority_signatures_sampled(&strict, &every_seat)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
        "{error:?}"
    );

    // A subcommittee drawn for another sequence number is rejected.
    let other_sequence_number = other_subcommittee_seed(&committee, &cert, sequence_number);
    let other_subcommittee = committee.subcommittee(other_sequence_number).unwrap();
    let error = PqCertifiedCheckpointSummary::new_sampled(
        checkpoint.clone(),
        signers.clone(),
        &committee,
        &other_subcommittee,
    )
    .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(e) if e.contains("drawn with seed")),
        "{error:?}"
    );
    let error = cert
        .verify_authority_signatures_sampled(&committee, &other_subcommittee)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(e) if e.contains("drawn with seed")),
        "{error:?}"
    );

    // The draw for the other sequence number leaves out one of the signers, so the same signers
    // cannot certify that checkpoint.
    let other = summary(other_sequence_number);
    let (_, other_signatures) = setup_with(0, &other, vec![2500; 4]);
    let other_signers = other_signatures
        .into_iter()
        .filter(|signature| {
            signers
                .iter()
                .any(|s| s.authority_index == signature.authority_index)
        })
        .collect();
    let other_cert = PqCertifiedCheckpointSummary::new_from_data_and_sig(
        other,
        PqQuorumSignInfo::new_from_sign_infos_sampled(other_signers, &committee, &subcommittee)
            .unwrap(),
    );
    let error = other_cert
        .verify_authority_signatures_sampled(&committee, &other_subcommittee)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::InvalidSignature { error } if error.contains("not in the subcommittee")),
        "{error:?}"
    );
}

/// Returns the first sequence number after `start` whose draw leaves out a signer of `cert`.
fn other_subcommittee_seed(
    committee: &PqCommittee,
    cert: &PqCertifiedCheckpointSummary,
    start: u64,
) -> u64 {
    (start + 1..)
        .find(|seed| {
            let seats: BTreeMap<u32, u32> =
                committee.subcommittee(*seed).unwrap().seats().collect();
            cert.auth_sig()
                .signers_map
                .iter()
                .any(|index| !seats.contains_key(&index))
        })
        .unwrap()
}

#[test]
fn seat_owner_respects_stake_boundaries() {
    // The stakes are 0, 1000, 0, 2000 and 7000.
    let cumulative = [0, 1000, 1000, 3000, 10000];
    for (point, owner) in [(0, 1), (999, 1), (1000, 3), (2999, 3), (3000, 4), (9999, 4)] {
        assert_eq!(seat_owner(&cumulative, point), owner, "point {point}");
    }
}

#[test]
fn subcommittee_draw_is_stable() {
    // The draw is part of the protocol, so it must not change. Other verifiers can check their
    // implementation against these seats.
    let (committee, _) = setup_with(0, &data(), vec![0, 1000, 2000, 7000]);
    let subcommittee = committee
        .with_quorum(SampledQuorum {
            size: 32,
            threshold: 22,
        })
        .subcommittee(12345)
        .unwrap();
    assert_eq!(
        subcommittee.seats().collect::<Vec<_>>(),
        vec![(2, 10), (3, 22)]
    );
    // The draw uses all 64 bits of the seed.
    let draw = |seed| {
        committee
            .with_quorum(SampledQuorum {
                size: 32,
                threshold: 22,
            })
            .subcommittee(seed)
            .unwrap()
            .seats()
            .collect::<Vec<_>>()
    };
    assert_eq!(draw(0xF00D_0000_0000_0001), vec![(1, 2), (2, 3), (3, 27)]);
    assert_eq!(draw(1), vec![(1, 5), (2, 5), (3, 22)]);

    // The salt is hashed in byte order.
    let mut salt = [0; 32];
    for (i, byte) in salt.iter_mut().enumerate() {
        *byte = i as u8;
    }
    let salted = PqCommittee {
        salt: CheckpointDigest::new(salt),
        ..committee.with_quorum(SampledQuorum {
            size: 32,
            threshold: 22,
        })
    };
    assert_eq!(
        salted
            .subcommittee(12345)
            .unwrap()
            .seats()
            .collect::<Vec<_>>(),
        vec![(1, 10), (2, 6), (3, 16)]
    );
}

#[test]
fn sampled_quorum_seats_of_keyless_members_cannot_sign() {
    let (committee, signatures) = setup();
    let partial = without_keys(&committee, 1);
    // This seed draws member 0, which has no key, and enough other seats for the threshold.
    let quorum = SampledQuorum {
        size: 8,
        threshold: 5,
    };
    let partial = partial.with_quorum(quorum);
    let seed = (0..)
        .find(|seed| {
            let seats: BTreeMap<u32, u32> = partial
                .with_quorum(quorum)
                .subcommittee(*seed)
                .unwrap()
                .seats()
                .collect();
            seats.get(&0).copied().unwrap_or(0) > 0
                && seats.values().sum::<u32>() - seats.get(&0).unwrap() >= quorum.threshold
        })
        .unwrap();
    let subcommittee = partial.with_quorum(quorum).subcommittee(seed).unwrap();
    let (inside, _) = split_by_seat(&subcommittee, &signatures);
    assert_eq!(inside[0].authority_index, signatures[0].authority_index);

    let error =
        PqQuorumSignInfo::new_from_sign_infos_sampled(inside.clone(), &partial, &subcommittee)
            .unwrap_err()
            .to_string();
    assert!(error.contains("has no ML-DSA-44 key"), "{error}");
    let error = inside[0]
        .verify_secure(&data(), &partial)
        .unwrap_err()
        .to_string();
    assert!(error.contains("has no ML-DSA-44 key"), "{error}");
    PqQuorumSignInfo::new_from_sign_infos_sampled(inside[1..].to_vec(), &partial, &subcommittee)
        .unwrap()
        .verify_secure_sampled(&data(), &partial, &subcommittee)
        .unwrap();
}

#[test]
fn sampled_quorum_rejects_zero_stake_signers() {
    let (committee, signatures) = setup_with(0, &data(), vec![0, 1000, 2000, 7000]);
    let subcommittee = committee
        .with_quorum(SampledQuorum {
            size: 64,
            threshold: 1,
        })
        .subcommittee(0)
        .unwrap();
    let error = signatures[0]
        .verify_secure(&data(), &committee)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::UnknownSigner { .. }),
        "{error:?}"
    );
    let error = PqQuorumSignInfo::new_from_sign_infos_sampled(
        vec![signatures[0].clone(), signatures[3].clone()],
        &committee,
        &subcommittee,
    )
    .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::UnknownSigner { .. }),
        "{error:?}"
    );
}

#[test]
fn subcommittee_draw_is_stable_for_large_committee() {
    // This committee has 100 members with uneven stakes, and every tenth member has zero stake.
    // Other verifiers can check their implementation against this digest of the seats.
    let weights = (0..100u64)
        .map(|i| {
            if i % 10 == 4 {
                0
            } else {
                (i * 37 % 23 + 1) * 10
            }
        })
        .collect();
    let (committee, _) = Committee::new_simple_test_committee_with_normalized_voting_power(weights);
    let committee = PqCommittee::new(Arc::new(committee), BTreeMap::new(), SAMPLED, SALT).unwrap();
    let subcommittee = committee
        .with_quorum(SampledQuorum {
            size: 4096,
            threshold: 1,
        })
        .subcommittee(987654321)
        .unwrap();
    for (index, _) in subcommittee.seats() {
        assert_ne!(committee.committee().stake_by_index(index), Some(0));
    }
    let seats: Vec<(u32, u32)> = subcommittee.seats().collect();
    assert_eq!(seats.iter().map(|(_, seats)| seats).sum::<u32>(), 4096);
    let stakes: Vec<StakeUnit> = committee.committee().stakes().collect();
    let digest = Hex::encode(Blake2b256::digest(bcs::to_bytes(&(stakes, seats)).unwrap()).digest);
    assert_eq!(
        digest,
        "009463e519e45dd971a9b57beaabdb9a79a5a00be666fc2ff6a88de06336cd41"
    );
}

#[test]
fn stake_fallback_threshold_is_inclusive() {
    let (committee, signatures) = setup_with(0, &data(), vec![1, 1666, 1667, 6666]);
    let quorum = SampledQuorum {
        size: 1,
        threshold: 1,
    };
    let committee = committee.with_quorum(quorum);
    // This seed draws one seat for member 1 or 2, so members 0 and 3 hold no seat.
    let seed = (0..)
        .find(|seed| {
            let (index, _) = committee
                .with_quorum(quorum)
                .subcommittee(*seed)
                .unwrap()
                .seats()
                .next()
                .unwrap();
            index == 1 || index == 2
        })
        .unwrap();
    let subcommittee = committee.with_quorum(quorum).subcommittee(seed).unwrap();
    let new = |signers: &[&PqSignInfo]| {
        let signers = signers.iter().map(|info| (*info).clone()).collect();
        PqQuorumSignInfo::new_from_sign_infos_sampled(signers, &committee, &subcommittee)
    };
    new(&[&signatures[0], &signatures[3]])
        .unwrap()
        .verify_secure_sampled(&data(), &committee, &subcommittee)
        .unwrap();
    let error = new(&[&signatures[3]]).unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::InvalidSignature { error } if error.contains("not in the subcommittee")),
        "{error:?}"
    );
}

#[test]
fn end_of_epoch_checkpoint_needs_stake_quorum() {
    let (committee, _) = setup();
    let sequence_number = seed_with_outsider(&committee, SAMPLED, 1);
    let checkpoint = CheckpointSummary {
        epoch: 0,
        sequence_number,
        network_total_transactions: 0,
        content_digest: *CheckpointContents::new_with_digests_only_for_tests([]).digest(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: GasCostSummary::default(),
        timestamp_ms: 0,
        checkpoint_commitments: vec![],
        end_of_epoch_data: Some(EndOfEpochData {
            next_epoch_committee: vec![],
            next_epoch_protocol_version: ProtocolVersion::MIN,
            epoch_commitments: vec![],
        }),
        version_specific_data: vec![],
    };
    let (committee, signatures) = setup_with(0, &checkpoint, vec![2500; 4]);
    let subcommittee = committee.subcommittee(sequence_number).unwrap();
    let (inside, _) = split_by_seat(&subcommittee, &signatures);

    // Two members hold the threshold of seats but only 5000 stake.
    let error = PqCertifiedCheckpointSummary::new_sampled(
        checkpoint.clone(),
        inside[..2].to_vec(),
        &committee,
        &subcommittee,
    )
    .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
        "{error:?}"
    );
    PqCertifiedCheckpointSummary::new_sampled(
        checkpoint.clone(),
        signatures.clone(),
        &committee,
        &subcommittee,
    )
    .unwrap()
    .verify_authority_signatures_sampled(&committee, &subcommittee)
    .unwrap();
    // The subcommittee is checked even though the stake rule applies.
    let (next_committee, next_signatures) = setup_with(1, &checkpoint, vec![2500; 4]);
    let next_subcommittee = next_committee.subcommittee(sequence_number).unwrap();
    let other_seed = committee.subcommittee(sequence_number + 1).unwrap();
    let lower_seed = committee.subcommittee(sequence_number - 1).unwrap();
    let stake_cert = PqCertifiedCheckpointSummary::new_from_data_and_sig(
        checkpoint.clone(),
        certify(&committee, &signatures),
    );
    for wrong in [&next_subcommittee, &other_seed, &lower_seed] {
        for error in [
            PqCertifiedCheckpointSummary::new_sampled(
                checkpoint.clone(),
                signatures.clone(),
                &committee,
                wrong,
            )
            .unwrap_err(),
            stake_cert
                .verify_authority_signatures_sampled(&committee, wrong)
                .unwrap_err(),
        ] {
            assert!(
                matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(_)),
                "{error:?}"
            );
        }
    }
    // The committee must be for the epoch of the checkpoint, even when the signatures match the
    // committee.
    let error = PqCertifiedCheckpointSummary::new_sampled(
        checkpoint.clone(),
        next_signatures,
        &next_committee,
        &next_subcommittee,
    )
    .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::WrongEpoch { .. }),
        "{error:?}"
    );

    let cert = PqCertifiedCheckpointSummary::new_from_data_and_sig(
        checkpoint.clone(),
        PqQuorumSignInfo::new_from_sign_infos_sampled(
            inside[..2].to_vec(),
            &committee,
            &subcommittee,
        )
        .unwrap(),
    );
    let error = cert
        .verify_authority_signatures_sampled(&committee, &subcommittee)
        .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
        "{error:?}"
    );

    PqCertifiedCheckpointSummary::new_from_data_and_sig(
        checkpoint.clone(),
        certify(&committee, &signatures),
    )
    .verify_authority_signatures_sampled(&committee, &subcommittee)
    .unwrap();
}

#[test]
fn subcommittee_rejects_committee_without_valid_stake() {
    let quorum = SampledQuorum {
        size: 1,
        threshold: 1,
    };
    let (committee, _) = setup();
    for stakes in [vec![0, 0], vec![u64::MAX, 1]] {
        let mut members = committee.committee().clone();
        members.voting_rights = members
            .voting_rights
            .iter()
            .take(2)
            .map(|(name, _)| *name)
            .zip_debug_eq(stakes)
            .collect();
        let error = PqCommittee::new(Arc::new(members), BTreeMap::new(), quorum, SALT)
            .unwrap()
            .subcommittee(0)
            .unwrap_err();
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(_)),
            "{error:?}"
        );
    }
}

#[test]
fn subcommittee_draw_uses_total_stake() {
    // The stakes do not sum to 10000, so the draw must reduce modulo their total of 19.
    let (committee, _) = setup();
    let mut members = committee.committee().clone();
    members.voting_rights = members
        .voting_rights
        .iter()
        .map(|(name, _)| *name)
        .zip_debug_eq([3, 5, 0, 11])
        .collect();
    let subcommittee = PqCommittee::new(Arc::new(members), BTreeMap::new(), SAMPLED, SALT)
        .unwrap()
        .with_quorum(SampledQuorum {
            size: 16,
            threshold: 1,
        })
        .subcommittee(42)
        .unwrap();
    assert_eq!(
        subcommittee.seats().collect::<Vec<_>>(),
        vec![(0, 1), (1, 2), (3, 13)]
    );
}

#[test]
fn one_signer_can_hold_the_threshold() {
    let (committee, signatures) = setup();
    let quorum = SampledQuorum {
        size: 3,
        threshold: 2,
    };
    // The seed must give one member two seats and leave out a member after it.
    let seed = (0..)
        .find(|seed| {
            let subcommittee = committee.with_quorum(quorum).subcommittee(*seed).unwrap();
            let seats: BTreeMap<u32, u32> = subcommittee.seats().collect();
            seats.iter().any(|(index, count)| {
                *count >= 2 && (index + 1..4).any(|later| !seats.contains_key(&later))
            })
        })
        .unwrap();
    let subcommittee = committee.with_quorum(quorum).subcommittee(seed).unwrap();
    let (index, _) = subcommittee.seats().find(|(_, seats)| *seats >= 2).unwrap();
    // The signer holds 2500 stake, which is far below the stake quorum.
    let signer = vec![signatures[index as usize].clone()];
    let cert =
        PqQuorumSignInfo::new_from_sign_infos_sampled(signer, &committee, &subcommittee).unwrap();
    cert.verify_secure_sampled(&data(), &committee, &subcommittee)
        .unwrap();

    // A member without a seat cannot join, although the seat holder alone reaches the threshold.
    // The member without a seat comes after the seat holder in committee order, so the check
    // cannot stop once the seats reach the threshold.
    let outsider = (index + 1..4)
        .find(|i| !subcommittee.seats().any(|(seated, _)| seated == *i))
        .unwrap();
    let signers = vec![
        signatures[index as usize].clone(),
        signatures[outsider as usize].clone(),
    ];
    let mut with_outsider = certify(&committee, &signatures);
    let indexes: Vec<u32> = signers.iter().map(|s| s.authority_index).collect();
    let keep: Vec<bool> = with_outsider
        .signers_map
        .iter()
        .map(|index| indexes.contains(&index))
        .collect();
    with_outsider.signers_map = indexes.iter().copied().collect();
    with_outsider.schemes.truncate(indexes.len());
    let mut kept = keep.iter();
    with_outsider
        .merkle_proofs
        .retain(|_| *kept.next().unwrap());
    let mut kept = keep.iter();
    with_outsider.signatures.retain(|_| *kept.next().unwrap());
    for error in [
        PqQuorumSignInfo::new_from_sign_infos_sampled(signers, &committee, &subcommittee)
            .unwrap_err(),
        with_outsider
            .verify_secure_sampled(&data(), &committee, &subcommittee)
            .unwrap_err(),
    ] {
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidSignature { error } if error.contains("not in the subcommittee")),
            "{error:?}"
        );
    }
}

#[test]
fn sampled_checkpoint_epoch_must_match_signatures() {
    // The epoch-0 committee signs a summary of epoch 1.
    let summary = CheckpointSummary {
        epoch: 1,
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
    let (committee, signatures) = setup_with(0, &summary, vec![2500; 4]);
    let subcommittee = committee
        .with_quorum(SampledQuorum {
            size: 64,
            threshold: 1,
        })
        .subcommittee(1)
        .unwrap();
    let error = PqCertifiedCheckpointSummary::new_from_data_and_sig(
        summary,
        certify(&committee, &signatures),
    )
    .verify_authority_signatures_sampled(&committee, &subcommittee)
    .unwrap_err();
    assert!(
        matches!(error.as_inner(), SuiErrorKind::WrongEpoch { .. }),
        "{error:?}"
    );
}

/// Returns the form of `committee` that the last checkpoint of the previous epoch commits to.
fn committed(committee: &PqCommittee) -> PQCommittee {
    PQCommittee {
        public_keys: committee
            .keys
            .iter()
            .map(|key| {
                key.clone()
                    .map(|key| ValidatorPqPublicKey::MLDSA44(key).to_bytes())
            })
            .collect(),
        subcommittee_size: committee.sampled_quorum.unwrap().size,
        subcommittee_threshold: committee.sampled_quorum.unwrap().threshold,
    }
}

/// Returns the last checkpoint of epoch 0, which commits to `committee` as the next committee.
fn last_checkpoint(
    committee: &PqCommittee,
    epoch_commitments: Vec<CheckpointCommitment>,
) -> CheckpointSummary {
    CheckpointSummary {
        epoch: 0,
        sequence_number: 1,
        network_total_transactions: 0,
        content_digest: *CheckpointContents::new_with_digests_only_for_tests([]).digest(),
        previous_digest: None,
        epoch_rolling_gas_cost_summary: GasCostSummary::default(),
        timestamp_ms: 0,
        checkpoint_commitments: vec![],
        end_of_epoch_data: Some(EndOfEpochData {
            next_epoch_committee: committee.committee().voting_rights.clone(),
            next_epoch_protocol_version: ProtocolVersion::MIN,
            epoch_commitments,
        }),
        version_specific_data: vec![],
    }
}

#[test]
fn next_committee_comes_from_last_checkpoint() {
    // Member 0 has no key, and the stakes differ, so a key at the wrong index would be noticed.
    let (committee, signatures) = setup_with(1, &data(), vec![1000, 2000, 3000, 4000]);
    let rule = SampledQuorum {
        size: 4,
        threshold: 3,
    };
    let committee = without_keys(&committee, 1).with_quorum(rule);
    let live_objects = ECMHLiveObjectSetDigest {
        digest: crate::digests::Digest::new([1; 32]),
    };
    let commitments = vec![live_objects.clone().into(), committed(&committee).into()];
    let summary = last_checkpoint(&committee, commitments.clone());
    let summary: CheckpointSummary = bcs::from_bytes(&bcs::to_bytes(&summary).unwrap()).unwrap();

    let next = summary.next_epoch_pq_committee().unwrap().unwrap();
    assert_eq!(next.sampled_quorum(), Some(rule));
    // The digest of the checkpoint that commits to the committee salts its draws.
    assert_eq!(next.salt, summary.digest());
    assert_eq!(next.committee().epoch(), 1);
    assert_eq!(
        next.committee().voting_rights,
        committee.committee().voting_rights
    );
    assert!(next.keys == committee.keys);
    certify(&committee, &signatures[1..])
        .verify_secure(&data(), &next)
        .unwrap();
    signatures[0].verify_secure(&data(), &next).unwrap_err();

    // The live object set digest is found wherever the post-quantum committee is.
    for commitments in [
        commitments.clone(),
        commitments.into_iter().rev().collect::<Vec<_>>(),
    ] {
        assert_eq!(
            CheckpointCommitment::live_object_set_digest(&commitments),
            Some(&live_objects)
        );
    }
    assert_eq!(
        CheckpointCommitment::live_object_set_digest(&[committed(&committee).into()]),
        None
    );
}

#[test]
fn next_committee_is_optional() {
    let (committee, _) = setup();
    let mut summary = last_checkpoint(&committee, vec![]);
    assert!(summary.next_epoch_pq_committee().unwrap().is_none());
    summary.end_of_epoch_data = None;
    assert!(summary.next_epoch_pq_committee().unwrap().is_none());
}

#[test]
fn invalid_committed_rule_needs_stake() {
    let (committee, _) = setup();
    for (size, threshold) in [(4, 0), (2, 3), (5, 1)] {
        let mut commitment = committed(&committee);
        commitment.subcommittee_size = size;
        commitment.subcommittee_threshold = threshold;
        let next = last_checkpoint(&committee, vec![commitment.into()])
            .next_epoch_pq_committee()
            .unwrap()
            .unwrap();
        assert_eq!(next.sampled_quorum(), None);

        let subcommittee = next.subcommittee(7).unwrap();
        assert_eq!(subcommittee.seats().count(), 0);
        assert_eq!(subcommittee.threshold(), None);
        let sampled = Quorum::Sampled(&subcommittee);
        next.check_quorum(&RoaringBitmap::from_iter([0, 1, 2]), sampled)
            .unwrap();
        for signers in [vec![], vec![0, 1]] {
            let error = next
                .check_quorum(&RoaringBitmap::from_iter(signers), sampled)
                .unwrap_err();
            assert!(
                matches!(error.as_inner(), SuiErrorKind::CertificateRequiresQuorum),
                "{error:?}"
            );
        }
    }
}

#[test]
fn invalid_next_committee_is_rejected() {
    let (committee, _) = setup();
    let valid = committed(&committee);
    let check = |commitments: Vec<CheckpointCommitment>, message: &str| {
        let error = last_checkpoint(&committee, commitments)
            .next_epoch_pq_committee()
            .err()
            .unwrap();
        assert!(
            matches!(error.as_inner(), SuiErrorKind::InvalidCommittee(e) if e.contains(message)),
            "{error:?}"
        );
    };
    let check_modified = |modify: &dyn Fn(&mut PQCommittee), message: &str| {
        let mut committee = valid.clone();
        modify(&mut committee);
        check(vec![committee.into()], message);
    };

    check_modified(&|c| c.public_keys.truncate(3), "expected 4");
    check_modified(&|c| c.public_keys.push(None), "expected 4");
    check(
        vec![valid.clone().into(), valid.clone().into()],
        "more than one",
    );

    let mut unsorted = last_checkpoint(&committee, vec![valid.into()]);
    unsorted
        .end_of_epoch_data
        .as_mut()
        .unwrap()
        .next_epoch_committee
        .reverse();
    let error = unsorted.next_epoch_pq_committee().err().unwrap();
    assert!(error.to_string().contains("not sorted"), "{error}");

    // A repeated member is not in strictly increasing order.
    let mut repeated = last_checkpoint(&committee, vec![committed(&committee).into()]);
    let members = &mut repeated
        .end_of_epoch_data
        .as_mut()
        .unwrap()
        .next_epoch_committee;
    members[1] = members[0];
    let error = repeated.next_epoch_pq_committee().err().unwrap();
    assert!(error.to_string().contains("not sorted"), "{error}");
}

#[test]
fn decoding_limits_the_number_of_keys() {
    let (committee, _) = setup();
    let decode_committee = |keys: usize| {
        let mut committed = committed(&committee);
        committed.public_keys = vec![None; keys];
        let bytes = bcs::to_bytes(&committed).unwrap();
        let json = serde_json::to_string(&committed).unwrap();
        (
            bcs::from_bytes::<PQCommittee>(&bytes).is_ok(),
            serde_json::from_str::<PQCommittee>(&json).is_ok(),
        )
    };
    assert_eq!(decode_committee(150), (true, true));
    assert_eq!(decode_committee(151), (false, false));
}

#[test]
fn decoding_limits_the_number_of_pq_committees() {
    let (committee, _) = setup();
    let pq: CheckpointCommitment = committed(&committee).into();
    let live_objects: CheckpointCommitment = ECMHLiveObjectSetDigest {
        digest: crate::digests::Digest::new([1; 32]),
    }
    .into();
    let decodes = |summary: &CheckpointSummary| {
        let bytes = bcs::to_bytes(summary).unwrap();
        let json = serde_json::to_string(summary).unwrap();
        (
            bcs::from_bytes::<CheckpointSummary>(&bytes).is_ok(),
            serde_json::from_str::<CheckpointSummary>(&json).is_ok(),
        )
    };

    let mut summary = last_checkpoint(
        &committee,
        vec![live_objects.clone(), pq.clone(), live_objects.clone()],
    );
    assert_eq!(decodes(&summary), (true, true));
    summary
        .end_of_epoch_data
        .as_mut()
        .unwrap()
        .epoch_commitments
        .push(pq.clone());
    assert_eq!(decodes(&summary), (false, false));

    let mut summary = last_checkpoint(&committee, vec![]);
    summary.checkpoint_commitments = vec![live_objects.clone(); 3];
    assert_eq!(decodes(&summary), (true, true));
    summary.checkpoint_commitments.push(pq);
    assert_eq!(decodes(&summary), (false, false));
}

#[test]
fn decoding_limits_the_lists_of_a_certificate() {
    let cert = |schemes: usize, proofs: usize, signatures: usize| PqQuorumSignInfo {
        epoch: 0,
        signers_map: RoaringBitmap::new(),
        schemes: vec![VALIDATOR_MLDSA44_FLAG; schemes],
        merkle_proofs: vec![MerkleProof::default(); proofs],
        signatures: vec![vec![]; signatures],
    };
    let decodes = |cert: PqQuorumSignInfo| {
        let bytes = bcs::to_bytes(&cert).unwrap();
        let json = serde_json::to_string(&cert).unwrap();
        (
            bcs::from_bytes::<PqQuorumSignInfo>(&bytes).is_ok(),
            serde_json::from_str::<PqQuorumSignInfo>(&json).is_ok(),
        )
    };
    assert_eq!(decodes(cert(150, 150, 150)), (true, true));
    assert_eq!(decodes(cert(151, 0, 0)), (false, false));
    assert_eq!(decodes(cert(0, 151, 0)), (false, false));
    assert_eq!(decodes(cert(0, 0, 151)), (false, false));
}

#[test]
fn debug_output_shows_a_change_of_keys() {
    let (committee, _) = setup();
    let committed = committed(&committee);
    let mut changed = committed.clone();
    changed.public_keys.swap(0, 1);
    assert_ne!(format!("{committed:?}"), format!("{changed:?}"));
    // The output omits the key bytes.
    assert!(format!("{committed:?}").len() < 400);
}

#[test]
fn committed_key_of_unknown_scheme_counts_as_missing() {
    let (committee, signatures) = setup_with(1, &data(), vec![2500; 4]);
    let mut committed = committed(&committee);
    // The length of a key of an unknown scheme is also unknown.
    committed.public_keys[0] = Some(vec![0xff; 10]);
    let next = last_checkpoint(&committee, vec![committed.into()])
        .next_epoch_pq_committee()
        .unwrap()
        .unwrap();
    assert!(next.keys == without_keys(&committee, 1).keys);
    // The member and its stake are still in the committee.
    assert_eq!(
        next.committee().voting_rights,
        committee.committee().voting_rights
    );
    signatures[0].verify_secure(&data(), &next).unwrap_err();
    certify(&committee, &signatures[1..])
        .verify_secure(&data(), &next)
        .unwrap();
}

#[test]
fn committed_key_that_cannot_be_parsed_counts_as_missing() {
    let (committee, signatures) = setup_with(1, &data(), vec![2500; 4]);
    let empty = |c: &mut PQCommittee| c.public_keys[0] = Some(vec![]);
    let truncated = |c: &mut PQCommittee| {
        c.public_keys[0].as_mut().unwrap().pop();
    };
    for modify in [&empty as &dyn Fn(&mut PQCommittee), &truncated] {
        let mut committed = committed(&committee);
        modify(&mut committed);
        let next = last_checkpoint(&committee, vec![committed.into()])
            .next_epoch_pq_committee()
            .unwrap()
            .unwrap();
        assert!(next.keys == without_keys(&committee, 1).keys);
        assert_eq!(
            next.committee().voting_rights,
            committee.committee().voting_rights
        );
        signatures[0].verify_secure(&data(), &next).unwrap_err();
        certify(&committee, &signatures[1..])
            .verify_secure(&data(), &next)
            .unwrap();
    }
}

#[test]
fn committed_keys_are_base64_in_json() {
    let (committee, _) = setup();
    let committed = committed(&without_keys(&committee, 1));
    let json = serde_json::to_value(&committed).unwrap();
    assert!(json["publicKeys"][0].is_null());
    assert_eq!(
        json["publicKeys"][1],
        Base64::encode(committed.public_keys[1].as_ref().unwrap())
    );
    assert_eq!(json["subcommitteeSize"], SAMPLED.size);
    assert_eq!(json["subcommitteeThreshold"], SAMPLED.threshold);
    assert_eq!(
        serde_json::from_value::<PQCommittee>(json).unwrap(),
        committed
    );
}
