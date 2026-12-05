// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::crypto::{
    AuthorityKeyPair, AuthorityStrongQuorumSignInfo, KeypairTraits, SuiAuthoritySignature,
};
use crate::gas::GasCostSummary;
use crate::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointContents, CheckpointSummary,
    PqCertifiedCheckpointSummary, PqSignedCheckpointSummary,
};
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use rand::SeedableRng;
use rand::rngs::StdRng;
use shared_crypto::intent::IntentScope;

const DATA: &str = "data";

fn intent() -> Intent {
    Intent::sui_app(IntentScope::CheckpointSummary)
}

fn other_intent() -> Intent {
    Intent::sui_app(IntentScope::SenderSignedTransaction)
}

/// Returns a committee of 4 equal members for the scheme, and a signature from each member. The
/// signatures are in order of committee index.
fn setup(scheme: SignatureScheme) -> (PqCommittee, Vec<PqSignInfo>) {
    setup_with(scheme, 0, &DATA, vec![2500; 4])
}

fn setup_with<T: Serialize>(
    scheme: SignatureScheme,
    epoch: EpochId,
    data: &T,
    stakes: Vec<StakeUnit>,
) -> (PqCommittee, Vec<PqSignInfo>) {
    let (mut committee, mut bls_keys) =
        Committee::new_simple_test_committee_with_normalized_voting_power(stakes.clone());
    assert!(committee.stakes().eq(stakes));
    committee.epoch = epoch;
    let committee = Arc::new(committee);
    bls_keys.sort_by_key(|key| AuthorityName::from(key.public()));
    let name = |key: &AuthorityKeyPair| AuthorityName::from(key.public());

    match scheme {
        SignatureScheme::BLS12381 => {
            let signatures = bls_keys
                .iter()
                .map(|key| AuthoritySignInfo::new(epoch, data, intent(), name(key), key).into())
                .collect();
            (PqCommittee::new_bls12381(committee), signatures)
        }
        SignatureScheme::MLDSA65 => {
            let mut rng = StdRng::from_seed([0; 32]);
            let mut public_keys = BTreeMap::new();
            let mut signatures = vec![];
            for bls_key in &bls_keys {
                let key = MLDSA65KeyPair::generate(&mut rng);
                let name = name(bls_key);
                public_keys.insert(name, key.public().clone());
                signatures.push(PqSignInfo::new_mldsa65(epoch, data, intent(), name, &key));
            }
            (
                PqCommittee::new_mldsa65(committee, public_keys).unwrap(),
                signatures,
            )
        }
        _ => unreachable!(),
    }
}

fn certify(committee: &PqCommittee, signatures: &[PqSignInfo]) -> PqStrongQuorumSignInfo {
    PqQuorumSignInfo::new_from_sign_infos(signatures.to_vec(), committee).unwrap()
}

#[test]
fn sign_and_verify() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup(scheme);

        for signature in &signatures {
            let bytes = bcs::to_bytes(signature).unwrap();
            let signature: PqSignInfo = bcs::from_bytes(&bytes).unwrap();
            signature
                .verify_secure(&DATA, intent(), &committee)
                .unwrap();
            signature
                .verify_secure(&"other", intent(), &committee)
                .unwrap_err();
            signature
                .verify_secure(&DATA, other_intent(), &committee)
                .unwrap_err();
        }

        let mut relabeled = signatures[0].clone();
        relabeled.authority = signatures[1].authority;
        relabeled
            .verify_secure(&DATA, intent(), &committee)
            .unwrap_err();

        // The signer set has a gap, and the signatures are not in committee order.
        let signers = [&signatures[3], &signatures[0], &signatures[2]].map(Clone::clone);
        let bytes = bcs::to_bytes(&certify(&committee, &signers)).unwrap();
        let cert: PqStrongQuorumSignInfo = bcs::from_bytes(&bytes).unwrap();
        cert.verify_secure(&DATA, intent(), &committee).unwrap();
        cert.verify_secure(&"other", intent(), &committee)
            .unwrap_err();
        cert.verify_secure(&DATA, other_intent(), &committee)
            .unwrap_err();
    }
}

#[test]
fn signed_bytes_match_bls12381() {
    let (_, keys) = Committee::new_simple_test_committee();
    let signature =
        AuthoritySignature::new_secure(&IntentMessage::new(intent(), DATA), &7u64, &keys[0]);
    let verify = |intent, epoch| {
        keys[0]
            .public()
            .verify(&signed_bytes(&DATA, intent, epoch), &signature)
    };

    verify(intent(), 7).unwrap();
    verify(intent(), 8).unwrap_err();
    verify(other_intent(), 7).unwrap_err();
}

#[test]
fn mldsa65_signs_digest() {
    let mut rng = StdRng::from_seed([0; 32]);
    let key = MLDSA65KeyPair::generate(&mut rng);
    let info = PqSignInfo::new_mldsa65(7, &DATA, intent(), AuthorityName::ZERO, &key);

    let digest = DefaultHash::digest(signed_bytes(&DATA, intent(), 7)).digest;
    let signature = MLDSA65Signature::from_bytes(&info.signature).unwrap();
    key.public().verify(&digest, &signature).unwrap();
}

#[test]
fn quorum_is_required() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup(scheme);
        let repeated = [&signatures[0], &signatures[1], &signatures[1]].map(Clone::clone);
        for signers in [&signatures[..2], &repeated] {
            let error = PqStrongQuorumSignInfo::new_from_sign_infos(signers.to_vec(), &committee)
                .unwrap_err();
            assert!(matches!(
                error.as_inner(),
                SuiErrorKind::CertificateRequiresQuorum
            ));
        }

        // Two of four members are enough for the validity threshold, but not for the quorum
        // threshold.
        let weak =
            PqQuorumSignInfo::<false>::new_from_sign_infos(signatures[..2].to_vec(), &committee)
                .unwrap();
        weak.verify_secure(&DATA, intent(), &committee).unwrap();
        let strong = PqStrongQuorumSignInfo {
            epoch: weak.epoch,
            scheme: weak.scheme,
            signers_map: weak.signers_map,
            signature: weak.signature,
        };
        let err = strong
            .verify_secure(&DATA, intent(), &committee)
            .unwrap_err();
        assert!(matches!(
            err.as_inner(),
            SuiErrorKind::CertificateRequiresQuorum
        ));
    }
}

#[test]
fn stake_is_counted_by_signer() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup_with(scheme, 0, &DATA, vec![0, 1000, 2000, 7000]);
        let new = |signers: &[PqSignInfo]| {
            PqStrongQuorumSignInfo::new_from_sign_infos(signers.to_vec(), &committee)
        };

        new(&signatures[3..])
            .unwrap()
            .verify_secure(&DATA, intent(), &committee)
            .unwrap();
        new(&signatures[1..3]).unwrap_err();

        // A member without stake cannot sign.
        signatures[0]
            .verify_secure(&DATA, intent(), &committee)
            .unwrap_err();
        new(&[signatures[0].clone(), signatures[3].clone()]).unwrap_err();

        let (larger_committee, _) = Committee::new_simple_test_committee_of_size(5);
        let mut unknown = signatures[3].clone();
        unknown.authority = *larger_committee
            .names()
            .find(|name| !committee.committee().authority_exists(name))
            .unwrap();
        for error in [
            unknown
                .verify_secure(&DATA, intent(), &committee)
                .unwrap_err(),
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
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup_with(scheme, 0, &DATA, vec![1, 1666, 1667, 6666]);
        let new = |signers: &[&PqSignInfo]| {
            let signers = signers.iter().map(|info| (*info).clone()).collect();
            PqStrongQuorumSignInfo::new_from_sign_infos(signers, &committee)
        };
        new(&[&signatures[3]]).unwrap_err();
        new(&[&signatures[0], &signatures[3]])
            .unwrap()
            .verify_secure(&DATA, intent(), &committee)
            .unwrap();
    }
}

#[test]
fn epoch_must_match_committee() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        // The two committees have the same members and keys.
        let (committee, old_signatures) = setup(scheme);
        let old_cert = certify(&committee, &old_signatures);
        let (next_committee, signatures) = setup_with(scheme, 1, &DATA, vec![2500; 4]);
        let cert = certify(&next_committee, &signatures);
        cert.verify_secure(&DATA, intent(), &next_committee)
            .unwrap();

        // The signature covers the epoch.
        let mut relabeled = cert.clone();
        relabeled.epoch = 0;
        relabeled
            .verify_secure(&DATA, intent(), &committee)
            .unwrap_err();

        for result in [
            signatures[0].verify_secure(&DATA, intent(), &committee),
            cert.verify_secure(&DATA, intent(), &committee),
            old_signatures[0].verify_secure(&DATA, intent(), &next_committee),
            old_cert.verify_secure(&DATA, intent(), &next_committee),
        ] {
            assert!(matches!(
                result.unwrap_err().as_inner(),
                SuiErrorKind::WrongEpoch { .. }
            ));
        }
    }
}

#[test]
fn scheme_must_match_committee() {
    let (bls_committee, bls_signatures) = setup(SignatureScheme::BLS12381);
    let bls_cert = certify(&bls_committee, &bls_signatures);

    // This committee has the same members and the same BLS keys.
    let mut rng = StdRng::from_seed([0; 32]);
    let keys = bls_committee
        .committee()
        .names()
        .map(|name| (*name, MLDSA65KeyPair::generate(&mut rng).public().clone()))
        .collect();
    let mldsa_committee = PqCommittee::new_mldsa65(bls_committee.committee.clone(), keys).unwrap();

    bls_cert
        .verify_secure(&DATA, intent(), &bls_committee)
        .unwrap();
    assert_scheme_error(bls_cert.verify_secure(&DATA, intent(), &mldsa_committee));
    assert_scheme_error(bls_signatures[0].verify_secure(&DATA, intent(), &mldsa_committee));

    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup(scheme);
        let mut signature = signatures[0].clone();
        signature.scheme = u8::MAX;
        assert_scheme_error(signature.verify_secure(&DATA, intent(), &committee));
    }
}

fn assert_scheme_error(result: SuiResult) {
    let error = result.unwrap_err().to_string();
    assert!(error.contains("expected signature scheme"), "{error}");
}

#[test]
fn malformed_certificates_are_rejected() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup(scheme);
        let cert = certify(&committee, &signatures);
        let check = |modify: &dyn Fn(&mut PqStrongQuorumSignInfo)| {
            let mut cert = cert.clone();
            modify(&mut cert);
            cert.verify_secure(&DATA, intent(), &committee).unwrap_err();
        };

        check(&|cert| cert.epoch += 1);
        check(&|cert| cert.scheme = u8::MAX);
        check(&|cert| cert.signature.push(0));
        check(&|cert| cert.signature.truncate(cert.signature.len() - 1));
        check(&|cert| cert.signature.clear());
        check(&|cert| {
            cert.signers_map.remove(0);
        });
        check(&|cert| {
            cert.signers_map.insert(4);
        });
    }
}

#[test]
fn malformed_signatures_cannot_be_certified() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup(scheme);
        let check = |modify: &dyn Fn(&mut PqSignInfo)| {
            let mut signatures = signatures.clone();
            modify(&mut signatures[0]);
            PqStrongQuorumSignInfo::new_from_sign_infos(signatures, &committee).unwrap_err();
        };

        check(&|info| info.epoch += 1);
        check(&|info| info.scheme = u8::MAX);
        check(&|info| info.signature.push(0));
    }
}

#[test]
fn unknown_scheme_can_be_decoded() {
    let (committee, signatures) = setup(SignatureScheme::BLS12381);
    let mut cert = certify(&committee, &signatures);
    cert.scheme = u8::MAX;
    cert.signature = vec![1; 1000];

    let bytes = bcs::to_bytes(&cert).unwrap();
    let cert: PqStrongQuorumSignInfo = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(cert.signature, vec![1; 1000]);
    assert_scheme_error(cert.verify_secure(&DATA, intent(), &committee));
}

#[test]
fn mldsa65_signatures_must_be_in_committee_order() {
    let (committee, signatures) = setup(SignatureScheme::MLDSA65);
    let mut cert = certify(&committee, &signatures);
    cert.signature.rotate_left(MLDSA65Signature::LENGTH);
    cert.verify_secure(&DATA, intent(), &committee).unwrap_err();
}

#[test]
fn every_mldsa65_signature_is_verified() {
    let (committee, signatures) = setup(SignatureScheme::MLDSA65);
    let cert = certify(&committee, &signatures);
    for index in 0..signatures.len() {
        let mut cert = cert.clone();
        cert.signature[index * MLDSA65Signature::LENGTH + 100] ^= 1;
        cert.verify_secure(&DATA, intent(), &committee).unwrap_err();
    }
}

#[test]
fn mldsa65_signer_must_be_in_committee() {
    let (committee, signatures) = setup(SignatureScheme::MLDSA65);
    let mut cert = certify(&committee, &signatures);
    cert.signers_map.insert(4);
    cert.signature.extend([0; MLDSA65Signature::LENGTH]);
    let error = cert.verify_secure(&DATA, intent(), &committee).unwrap_err();
    assert!(matches!(
        error.as_inner(),
        SuiErrorKind::UnknownSigner { .. }
    ));
}

#[test]
fn json_signature_is_base64() {
    let (committee, signatures) = setup(SignatureScheme::MLDSA65);
    let cert = certify(&committee, &signatures);
    for (json, signature) in [
        (
            serde_json::to_value(&signatures[0]),
            &signatures[0].signature,
        ),
        (serde_json::to_value(&cert), &cert.signature),
    ] {
        assert!(json.unwrap()["signature"] == Base64::from_bytes(signature).encoded());
    }
}

#[test]
fn certificate_encoding() {
    let (committee, signatures) = setup(SignatureScheme::BLS12381);
    let cert = certify(&committee, &signatures);
    assert_eq!((cert.scheme, cert.signature.len()), (0x04, 48));

    let (committee, signatures) = setup(SignatureScheme::MLDSA65);
    let signers = [3, 0, 2].map(|index| signatures[index].clone());
    let cert = certify(&committee, &signers);
    let expected = [0, 2, 3].map(|index| signatures[index].signature.clone());
    assert_eq!(cert.scheme, 0x07);
    assert!(cert.signature == expected.concat());
}

#[test]
fn mldsa65_keys_are_matched_by_name() {
    let (committee, signatures) = setup(SignatureScheme::MLDSA65);
    let AuthorityKeys::MLDSA65(keys) = &committee.keys else {
        unreachable!()
    };
    let members: BTreeMap<_, _> = committee
        .committee()
        .names()
        .copied()
        .zip_debug_eq(keys.iter().cloned())
        .collect();

    let mut missing = members.clone();
    missing.pop_first();
    assert!(PqCommittee::new_mldsa65(committee.committee.clone(), missing).is_err());

    let (larger_committee, _) = Committee::new_simple_test_committee_of_size(20);
    let mut extra: BTreeMap<_, _> = larger_committee
        .names()
        .map(|name| (*name, keys[0].clone()))
        .collect();
    extra.extend(members);
    assert!(committee.committee().names().next() != extra.keys().next());
    let with_extra = PqCommittee::new_mldsa65(committee.committee.clone(), extra).unwrap();
    certify(&committee, &signatures)
        .verify_secure(&DATA, intent(), &with_extra)
        .unwrap();
}

#[test]
fn mldsa65_committee_requires_all_keys() {
    let (committee, _) = Committee::new_simple_test_committee();
    assert!(PqCommittee::new_mldsa65(Arc::new(committee), BTreeMap::new()).is_err());
}

#[test]
fn uncompressed_bls12381_signature_is_rejected() {
    // This is the uncompressed encoding of the point at infinity.
    let mut uncompressed = vec![0; 96];
    uncompressed[0] = 0x40;
    AggregateAuthoritySignature::from_bytes(&uncompressed).unwrap();
    parse_bls12381::<AggregateAuthoritySignature>(&uncompressed).unwrap_err();
}

#[test]
fn legacy_reader_rejects_agile_certificate() {
    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        let (committee, signatures) = setup(scheme);
        let bytes = bcs::to_bytes(&certify(&committee, &signatures)).unwrap();
        assert!(bcs::from_bytes::<AuthorityStrongQuorumSignInfo>(&bytes).is_err());
    }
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

    for scheme in [SignatureScheme::BLS12381, SignatureScheme::MLDSA65] {
        // The signatures are for epoch 0 and are valid in both cases.
        for epoch in [0, 1] {
            let summary = summary(epoch);
            let (committee, signatures) = setup_with(scheme, 0, &summary, vec![2500; 4]);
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
