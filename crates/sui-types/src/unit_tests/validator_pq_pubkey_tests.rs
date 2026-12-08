// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use fastcrypto::traits::KeyPair;
use fastcrypto_pq::mldsa65::{MLDSA65_PUBLIC_KEY_LENGTH, MLDSA65_SIGNATURE_LENGTH};

fn keypair(seed: u8) -> MLDSA65KeyPair {
    MLDSA65KeyPair::from_bytes(&[seed; 32]).unwrap()
}

fn pubkey_bytes(keypair: &MLDSA65KeyPair) -> Vec<u8> {
    ValidatorPqPublicKey::MLDSA65(keypair.public().clone()).to_bytes()
}

fn address(byte: u8) -> SuiAddress {
    SuiAddress::from_bytes([byte; 32]).unwrap()
}

#[test]
fn encoding_round_trips() {
    let bytes = pubkey_bytes(&keypair(1));
    assert_eq!(bytes.len(), 1 + MLDSA65_PUBLIC_KEY_LENGTH);
    assert_eq!(bytes[0], SignatureScheme::MLDSA65.flag());
    let pubkey = ValidatorPqPublicKey::from_bytes(&bytes).unwrap();
    assert_eq!(pubkey.scheme(), SignatureScheme::MLDSA65);
    assert_eq!(pubkey.to_bytes(), bytes);
}

#[test]
fn registration_is_accepted() {
    let keypair = keypair(1);
    for role in [
        ValidatorPqPubkeyRole::Protocol,
        ValidatorPqPubkeyRole::Network,
        ValidatorPqPubkeyRole::Worker,
    ] {
        let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
        assert_eq!(pop.as_ref().len(), MLDSA65_SIGNATURE_LENGTH);
        let pubkey = verify_pq_pubkey_registration(
            role as u8,
            &pubkey_bytes(&keypair),
            pop.as_ref(),
            address(3),
        )
        .unwrap();
        assert_eq!(pubkey.to_bytes(), pubkey_bytes(&keypair));
    }
}

#[test]
fn malformed_pubkey_is_rejected() {
    let keypair = keypair(1);
    let role = ValidatorPqPubkeyRole::Network;
    let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
    let bytes = pubkey_bytes(&keypair);
    let other_scheme = {
        let mut bytes = bytes.clone();
        bytes[0] = SignatureScheme::ED25519.flag();
        bytes
    };
    let malformed = [
        vec![],
        vec![SignatureScheme::MLDSA65.flag()],
        bytes[1..].to_vec(),
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.as_slice(), &[0]].concat(),
        other_scheme,
    ];
    for bytes in malformed {
        assert_eq!(
            verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)),
            Err(PqPubkeyRegistrationError::InvalidPubkey)
        );
    }
}

// The proof registers one key for one role of one validator. A validator cannot register the
// key of another validator, because it cannot produce the proof for its own address.
#[test]
fn proof_of_possession_binds_key_role_and_validator() {
    let keypair = keypair(1);
    let role = ValidatorPqPubkeyRole::Network;
    let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
    let verify = |role: ValidatorPqPubkeyRole, pubkey: &[u8], pop: &[u8], sui_address| {
        verify_pq_pubkey_registration(role as u8, pubkey, pop, sui_address).map(|_| ())
    };
    let bytes = pubkey_bytes(&keypair);
    verify(role, &bytes, pop.as_ref(), address(3)).unwrap();

    let err = Err(PqPubkeyRegistrationError::InvalidProofOfPossession);
    assert_eq!(verify(role, &bytes, pop.as_ref(), address(4)), err);
    assert_eq!(
        verify(
            ValidatorPqPubkeyRole::Worker,
            &bytes,
            pop.as_ref(),
            address(3)
        ),
        err
    );
    let other_bytes = pubkey_bytes(&self::keypair(2));
    assert_eq!(verify(role, &other_bytes, pop.as_ref(), address(3)), err);

    let truncated = &pop.as_ref()[..MLDSA65_SIGNATURE_LENGTH - 1];
    assert_eq!(verify(role, &bytes, truncated, address(3)), err);
    assert_eq!(verify(role, &bytes, &[], address(3)), err);
}
