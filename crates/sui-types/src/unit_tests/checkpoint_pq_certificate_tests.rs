// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use consensus_config::{PqKeyPair, PqScheme};
use mysten_common::ZipDebugEqIteratorExt;
use rand::{SeedableRng, rngs::StdRng};
use sui_protocol_config::{ProtocolConfig, ProtocolVersion};

use super::*;
use crate::base_types::ExecutionDigests;
use crate::gas::GasCostSummary;
use crate::messages_checkpoint::{CheckpointContents, EndOfEpochData};

const EPOCH: EpochId = 1;
const FIRST: CheckpointSequenceNumber = 10;
const COUNT: u64 = 12;

struct Setup {
    committee: Committee,
    pq_committee: PqCommittee,
    names: Vec<AuthorityName>,
    keys: Vec<PqKeyPair>,
    /// Checkpoints `FIRST..FIRST + COUNT` of `EPOCH`. The last one ends the epoch.
    summaries: Vec<CheckpointSummary>,
    next_epoch_pq_committee: PqCommittee,
}

fn summary(sequence_number: CheckpointSequenceNumber, last: bool) -> CheckpointSummary {
    let contents =
        CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::random()]);
    let end_of_epoch_data = last.then(|| EndOfEpochData {
        next_epoch_committee: vec![],
        next_epoch_protocol_version: ProtocolVersion::MAX,
        epoch_commitments: vec![],
    });
    CheckpointSummary::new(
        &ProtocolConfig::get_for_max_version_UNSAFE(),
        EPOCH,
        sequence_number,
        0,
        &contents,
        None,
        GasCostSummary::default(),
        end_of_epoch_data,
        0,
        vec![],
        vec![],
    )
}

fn setup() -> Setup {
    let (committee, _) = Committee::new_simple_test_committee_of_size(4);
    let committee = Committee::new(EPOCH, committee.voting_rights.iter().cloned().collect());
    let names: Vec<_> = committee.names().copied().collect();
    let mut rng = StdRng::from_seed([7; 32]);
    let keys: Vec<_> = names
        .iter()
        .map(|_| PqKeyPair::generate(PqScheme::MlDsa65, &mut rng))
        .collect();
    let pq_committee = PqCommittee::new(
        EPOCH,
        names
            .iter()
            .zip_debug_eq(keys.iter())
            .map(|(name, key)| (*name, key.public()))
            .collect(),
    );
    let next_epoch_pq_committee = PqCommittee::new(
        EPOCH + 1,
        [(
            names[0],
            PqKeyPair::generate(PqScheme::MlDsa65, &mut rng).public(),
        )]
        .into(),
    );
    let summaries = (FIRST..FIRST + COUNT)
        .map(|sequence_number| summary(sequence_number, sequence_number == FIRST + COUNT - 1))
        .collect();
    Setup {
        committee,
        pq_committee,
        names,
        keys,
        summaries,
        next_epoch_pq_committee,
    }
}

impl Setup {
    fn leaves(&self) -> Vec<SignedHash> {
        self.summaries
            .iter()
            .map(|summary| checkpoint_leaf(summary, Some(&self.next_epoch_pq_committee)))
            .collect()
    }

    /// The certificate of checkpoint `index` signed by the members at `signers`.
    fn certificate(&self, index: usize, signers: &[usize]) -> PqCheckpointCertificate {
        let signers: Vec<_> = signers
            .iter()
            .map(|signer| (self.names[*signer], &self.keys[*signer]))
            .collect();
        let summary = &self.summaries[index];
        let next = summary
            .end_of_epoch_data
            .is_some()
            .then(|| self.next_epoch_pq_committee.clone());
        sign_pq_certificate_for_testing(
            EPOCH,
            summary.sequence_number,
            &self.leaves(),
            index as u64,
            &signers,
            next,
        )
    }

    fn verify(
        &self,
        certificate: &PqCheckpointCertificate,
        index: usize,
    ) -> Result<(), PqCertificateError> {
        certificate.verify(&self.summaries[index], &self.committee, &self.pq_committee)
    }
}

#[test]
fn witnesses_of_a_quorum_certify_a_checkpoint() {
    let setup = setup();
    let certificate = setup.certificate(4, &[0, 1, 3]);
    setup.verify(&certificate, 4).unwrap();

    // Two of four members are below the quorum.
    let certificate = setup.certificate(4, &[0, 1]);
    assert!(matches!(
        setup.verify(&certificate, 4),
        Err(PqCertificateError::BelowQuorum { .. })
    ));
}

#[test]
fn a_certificate_does_not_certify_another_checkpoint() {
    let setup = setup();
    let certificate = setup.certificate(4, &[0, 1, 2]);
    assert!(matches!(
        setup.verify(&certificate, 5),
        Err(PqCertificateError::WrongCheckpoint { .. })
    ));

    // A checkpoint with the same sequence number that the trees do not hold.
    let other = summary(FIRST + 4, false);
    assert!(matches!(
        certificate.verify(&other, &setup.committee, &setup.pq_committee),
        Err(PqCertificateError::NotCovered(_, Some(_)))
    ));
}

#[test]
fn each_witness_must_be_a_valid_signature_of_a_member_key() {
    let setup = setup();
    let valid = setup.certificate(2, &[0, 1, 2]);

    // A signer that is repeated, or not a member of the committee.
    let mut repeated = valid.clone();
    repeated.entries[2] = repeated.entries[1].clone();
    assert!(matches!(
        setup.verify(&repeated, 2),
        Err(PqCertificateError::UnknownOrRepeatedSigner(_))
    ));
    let mut stranger = valid.clone();
    stranger.entries[0].authority = AuthorityName::ZERO;
    assert!(matches!(
        setup.verify(&stranger, 2),
        Err(PqCertificateError::UnknownOrRepeatedSigner(_))
    ));

    // A member without a key.
    let mut keys = setup.pq_committee.keys().clone();
    keys.remove(&setup.names[1]);
    let without_key = PqCommittee::new(EPOCH, keys);
    assert!(matches!(
        valid.verify(&setup.summaries[2], &setup.committee, &without_key),
        Err(PqCertificateError::NoKey(_))
    ));

    // A witness that another member signed.
    let mut swapped = valid.clone();
    swapped.entries[0].witness = swapped.entries[1].witness.clone();
    assert!(matches!(
        setup.verify(&swapped, 2),
        Err(PqCertificateError::InvalidSignature(..))
    ));

    // Bytes that are not a witness.
    let mut malformed = valid.clone();
    malformed.entries[0].witness = vec![1, 2, 3];
    assert!(matches!(
        setup.verify(&malformed, 2),
        Err(PqCertificateError::MalformedWitness(_))
    ));
    let mut too_large = valid.clone();
    too_large.entries[0].witness = vec![0; MAX_PQ_WITNESS_BYTES + 1];
    assert!(matches!(
        setup.verify(&too_large, 2),
        Err(PqCertificateError::MalformedWitness(_))
    ));
}

#[test]
fn witnesses_and_committees_must_be_of_the_checkpoint_epoch() {
    let setup = setup();
    let signers: Vec<_> = (0..3).map(|i| (setup.names[i], &setup.keys[i])).collect();
    let other_epoch =
        sign_pq_certificate_for_testing(EPOCH + 1, FIRST + 2, &setup.leaves(), 2, &signers, None);
    assert!(matches!(
        setup.verify(&other_epoch, 2),
        Err(PqCertificateError::WrongWitnessEpoch(_, _))
    ));

    let certificate = setup.certificate(2, &[0, 1, 2]);
    let next_committee = PqCommittee::new(EPOCH + 1, setup.pq_committee.keys().clone());
    assert!(matches!(
        certificate.verify(&setup.summaries[2], &setup.committee, &next_committee),
        Err(PqCertificateError::WrongCommittee { .. })
    ));
}

#[test]
fn the_last_checkpoint_of_an_epoch_binds_the_next_committee() {
    let setup = setup();
    let last = COUNT as usize - 1;
    let certificate = setup.certificate(last, &[0, 1, 2]);
    setup.verify(&certificate, last).unwrap();
    assert_eq!(
        certificate.next_epoch_pq_committee(),
        Some(&setup.next_epoch_pq_committee)
    );

    // Another next epoch committee does not match the signed leaf.
    let mut replaced = certificate.clone();
    replaced.next_epoch_pq_committee = Some(PqCommittee::new(
        EPOCH + 1,
        setup.pq_committee.keys().clone(),
    ));
    assert!(matches!(
        setup.verify(&replaced, last),
        Err(PqCertificateError::NotCovered(_, Some(_)))
    ));
    let mut dropped = certificate.clone();
    dropped.next_epoch_pq_committee = None;
    assert!(matches!(
        setup.verify(&dropped, last),
        Err(PqCertificateError::NotCovered(_, Some(_)))
    ));

    // A committee of another epoch, or a committee on a checkpoint that does not end the epoch.
    let mut wrong_epoch = certificate.clone();
    wrong_epoch.next_epoch_pq_committee = Some(setup.pq_committee.clone());
    assert_eq!(
        setup.verify(&wrong_epoch, last),
        Err(PqCertificateError::UnexpectedNextCommittee)
    );
    let mut extra = setup.certificate(3, &[0, 1, 2]);
    extra.next_epoch_pq_committee = Some(setup.next_epoch_pq_committee.clone());
    assert_eq!(
        setup.verify(&extra, 3),
        Err(PqCertificateError::UnexpectedNextCommittee)
    );
}

#[test]
fn witnesses_of_equal_tree_sizes_share_a_path() {
    let setup = setup();
    let leaves = setup.leaves();
    let signer = |index: usize| (setup.names[index], &setup.keys[index]);
    let sequence_number = setup.summaries[4].sequence_number;
    // Members 0 and 1 sign the tree of all checkpoints, and member 2 a smaller tree.
    let large = sign_pq_certificate_for_testing(
        EPOCH,
        sequence_number,
        &leaves,
        4,
        &[signer(0), signer(1)],
        None,
    );
    let small = sign_pq_certificate_for_testing(
        EPOCH,
        sequence_number,
        &leaves[..8],
        4,
        &[signer(2)],
        None,
    );
    assert_eq!(large.proofs.len(), 1);
    let mut certificate = large.clone();
    certificate.entries.extend(small.entries.clone());
    certificate.proofs.extend(small.proofs.clone());
    setup.verify(&certificate, 4).unwrap();

    // Each signed size needs its path.
    let mut missing = certificate.clone();
    missing.proofs.remove(&8);
    assert!(matches!(
        setup.verify(&missing, 4),
        Err(PqCertificateError::NotCovered(_, None))
    ));

    // A path that no witness uses is rejected.
    let mut unused = large.clone();
    unused.proofs.extend(small.proofs);
    assert_eq!(
        setup.verify(&unused, 4),
        Err(PqCertificateError::UnusedProof)
    );
}
