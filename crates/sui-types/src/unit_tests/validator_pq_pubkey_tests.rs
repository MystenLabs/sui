// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::Sha256;
use fastcrypto_pq::mldsa44::{MLDSA44_PUBLIC_KEY_LENGTH, MLDSA44_SIGNATURE_LENGTH, MLDSA44KeyPair};
use fastcrypto_pq::mldsa65::{MLDSA65_PUBLIC_KEY_LENGTH, MLDSA65_SIGNATURE_LENGTH, MLDSA65KeyPair};

const ROLES: [ValidatorPqPubkeyRole; 3] = [
    ValidatorPqPubkeyRole::Protocol,
    ValidatorPqPubkeyRole::Network,
    ValidatorPqPubkeyRole::Worker,
];

fn keypair(seed: u8) -> MLDSA65KeyPair {
    MLDSA65KeyPair::from_bytes(&[seed; 32]).unwrap()
}

fn mldsa44_keypair(seed: u8) -> MLDSA44KeyPair {
    MLDSA44KeyPair::from_bytes(&[seed; 32]).unwrap()
}

fn pubkey_bytes<K: KeyPair>(keypair: &K) -> Vec<u8>
where
    ValidatorPqPublicKey: From<K::PubKey>,
{
    ValidatorPqPublicKey::from(keypair.public().clone()).to_bytes()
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
    assert!(matches!(pubkey, ValidatorPqPublicKey::MLDSA65(_)));
    assert_eq!(pubkey.to_bytes(), bytes);

    let bytes = pubkey_bytes(&mldsa44_keypair(1));
    assert_eq!(bytes.len(), 1 + MLDSA44_PUBLIC_KEY_LENGTH);
    assert_eq!(bytes[0], MLDSA44_FLAG);
    let pubkey = ValidatorPqPublicKey::from_bytes(&bytes).unwrap();
    assert!(matches!(pubkey, ValidatorPqPublicKey::MLDSA44(_)));
    assert_eq!(pubkey.to_bytes(), bytes);
}

// The registry reads `SignatureScheme` flags and its own ML-DSA-44 flag from the same byte, so an
// account scheme must not take the ML-DSA-44 flag. The match does not compile when
// `SignatureScheme` gets a variant, so that the variant is added to the list.
#[test]
fn mldsa44_flag_is_not_a_signature_scheme_flag() {
    use SignatureScheme::*;
    let schemes = [
        ED25519,
        Secp256k1,
        Secp256r1,
        BLS12381,
        MultiSig,
        ZkLoginAuthenticator,
        PasskeyAuthenticator,
        MLDSA65,
    ];
    assert_eq!(MLDSA44_FLAG, 0x08);
    for scheme in schemes {
        match scheme {
            ED25519 | Secp256k1 | Secp256r1 | BLS12381 | MultiSig | ZkLoginAuthenticator
            | PasskeyAuthenticator | MLDSA65 => assert_ne!(scheme.flag(), MLDSA44_FLAG),
        }
    }
    assert!(SignatureScheme::from_flag_byte(&MLDSA44_FLAG).is_err());
}

// A change to the message that a proof of possession signs makes every existing proof invalid.
#[test]
fn proof_of_possession_digest_is_stable() {
    let digest = proof_of_possession_digest(
        ValidatorPqPubkeyRole::Network as u8,
        &[MLDSA44_FLAG, 1, 2, 3],
        address(3),
    );
    assert_eq!(
        Hex::encode(digest),
        "f57b7949516ad0c421617a85d0cd64fceb785575f5674382887327ec5bc0b4c8"
    );
}

// A node signs its TLS certificate with the ML-DSA-44 key that sui-tls derives from a seed with
// aws-lc-rs. A validator can derive the key pair from the same seed with fastcrypto to register
// the key, so both libraries must derive the same public key. The digest is of the public key
// that aws-lc-rs derives from the seed `[7; 32]`.
#[test]
fn mldsa44_public_key_of_seed_is_stable() {
    let keypair = mldsa44_keypair(7);
    assert_eq!(
        Hex::encode(Sha256::digest(keypair.public().as_ref()).digest),
        "86c769d3b468de487eb9a09f242f7fa0b997a07ef4ded49627e7bf9539f28b62"
    );
}

#[test]
fn registration_is_accepted() {
    let keypair = keypair(1);
    for role in ROLES {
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
fn mldsa44_is_accepted_for_the_network_role_only() {
    let keypair = mldsa44_keypair(1);
    let bytes = pubkey_bytes(&keypair);
    for role in ROLES {
        let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
        assert_eq!(pop.as_ref().len(), MLDSA44_SIGNATURE_LENGTH);
        let result = verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3));
        if role == ValidatorPqPubkeyRole::Network {
            assert_eq!(result.unwrap().to_bytes(), bytes);
        } else {
            assert_eq!(result, Err(PqPubkeyRegistrationError::InvalidPubkey));
        }
    }
}

#[test]
fn malformed_pubkey_is_rejected() {
    let keypair = keypair(1);
    let role = ValidatorPqPubkeyRole::Network;
    let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
    let bytes = pubkey_bytes(&keypair);
    let with_flag = |flag: u8| {
        let mut bytes = bytes.clone();
        bytes[0] = flag;
        bytes
    };
    let mldsa44_bytes = pubkey_bytes(&mldsa44_keypair(1));
    let malformed = [
        vec![],
        vec![SignatureScheme::MLDSA65.flag()],
        bytes[1..].to_vec(),
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.as_slice(), &[0]].concat(),
        with_flag(SignatureScheme::ED25519.flag()),
        with_flag(mldsa44_bytes[0]),
        [&bytes[..1], &mldsa44_bytes[1..]].concat(),
        mldsa44_bytes[..mldsa44_bytes.len() - 1].to_vec(),
        [mldsa44_bytes.as_slice(), &[0]].concat(),
        with_flag(0x09),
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

#[test]
fn mldsa44_proof_of_possession_binds_key_and_validator() {
    let keypair = mldsa44_keypair(1);
    let role = ValidatorPqPubkeyRole::Network;
    let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
    let verify = |pubkey: &[u8], pop: &[u8], sui_address| {
        verify_pq_pubkey_registration(role as u8, pubkey, pop, sui_address).map(|_| ())
    };
    let bytes = pubkey_bytes(&keypair);
    verify(&bytes, pop.as_ref(), address(3)).unwrap();

    let err = Err(PqPubkeyRegistrationError::InvalidProofOfPossession);
    assert_eq!(verify(&bytes, pop.as_ref(), address(4)), err);
    let other_bytes = pubkey_bytes(&mldsa44_keypair(2));
    assert_eq!(verify(&other_bytes, pop.as_ref(), address(3)), err);

    let truncated = &pop.as_ref()[..MLDSA44_SIGNATURE_LENGTH - 1];
    assert_eq!(verify(&bytes, truncated, address(3)), err);
    assert_eq!(verify(&bytes, &[], address(3)), err);

    // A proof of one scheme does not register a key of the other scheme.
    let mldsa65_keypair = self::keypair(1);
    let mldsa65_pop = generate_pq_proof_of_possession(&mldsa65_keypair, role, address(3));
    assert_eq!(verify(&bytes, mldsa65_pop.as_ref(), address(3)), err);
    let mldsa65_bytes = pubkey_bytes(&mldsa65_keypair);
    assert_eq!(verify(&mldsa65_bytes, pop.as_ref(), address(3)), err);
}
