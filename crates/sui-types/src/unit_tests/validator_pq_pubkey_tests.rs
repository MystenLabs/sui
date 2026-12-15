// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::Sha256;
use fastcrypto::traits::Signer;
use fastcrypto_pq::mldsa44::{MLDSA44_PUBLIC_KEY_LENGTH, MLDSA44_SIGNATURE_LENGTH, MLDSA44KeyPair};
use fastcrypto_pq::mldsa65::{MLDSA65_PUBLIC_KEY_LENGTH, MLDSA65_SIGNATURE_LENGTH, MLDSA65KeyPair};
use strum::IntoEnumIterator;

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

// The registry reads `SignatureScheme` flags and its own ML-DSA-44 flag from the same byte. No
// variant of `SignatureScheme` has the ML-DSA-44 flag, and `from_flag_byte` does not parse it.
#[test]
fn mldsa44_flag_is_not_a_signature_scheme_flag() {
    assert_eq!(MLDSA44_FLAG, 0x0a);
    for scheme in SignatureScheme::iter() {
        assert_ne!(scheme.flag(), MLDSA44_FLAG, "{scheme}");
    }
    for flag in 0..=u8::MAX {
        if let Ok(scheme) = SignatureScheme::from_flag_byte(&flag) {
            assert_ne!(flag, MLDSA44_FLAG);
            assert_eq!(scheme.flag(), flag);
        }
    }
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
        "fa41a4dd8f3d6ee921d301175217cd9e5370c824611a303a998363a9a6ec91e1"
    );
}

// Signing is hedged, so the proofs come from files. `generate_pq_proof_of_possession` produced
// them for the key pair of the seed `[7; 32]` and the address `[3; 32]`: the ML-DSA-65 proof for
// the protocol role, the ML-DSA-44 proof for the network role.
#[test]
fn fixed_proofs_of_possession_verify() {
    let proof = Hex::decode(include_str!("validator_pq_pubkey_mldsa65_pop.hex").trim()).unwrap();
    assert_eq!(proof.len(), MLDSA65_SIGNATURE_LENGTH);
    verify_pq_pubkey_registration(
        ValidatorPqPubkeyRole::Protocol as u8,
        &pubkey_bytes(&keypair(7)),
        &proof,
        address(3),
    )
    .unwrap();

    let proof = Hex::decode(include_str!("validator_pq_pubkey_mldsa44_pop.hex").trim()).unwrap();
    assert_eq!(proof.len(), MLDSA44_SIGNATURE_LENGTH);
    verify_pq_pubkey_registration(
        ValidatorPqPubkeyRole::Network as u8,
        &pubkey_bytes(&mldsa44_keypair(7)),
        &proof,
        address(3),
    )
    .unwrap();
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

/// Registers the public key of `keypair` for `role` with a valid proof. Returns the error of
/// the registration, and asserts that a registered key has the bytes that were registered.
fn registers<K: KeyPair>(
    keypair: &K,
    role: ValidatorPqPubkeyRole,
) -> Result<(), PqPubkeyRegistrationError>
where
    ValidatorPqPublicKey: From<K::PubKey>,
{
    let bytes = pubkey_bytes(keypair);
    let pop = generate_pq_proof_of_possession(keypair, role, address(3));
    let pubkey = verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3))?;
    assert_eq!(pubkey.to_bytes(), bytes);
    Ok(())
}

#[test]
fn each_role_accepts_the_keys_of_one_scheme() {
    let invalid = Err(PqPubkeyRegistrationError::InvalidPubkey);
    for role in ROLES {
        let (mldsa65, mldsa44) = if role == ValidatorPqPubkeyRole::Network {
            (invalid, Ok(()))
        } else {
            (Ok(()), invalid)
        };
        assert_eq!(registers(&keypair(1), role), mldsa65);
        assert_eq!(registers(&mldsa44_keypair(1), role), mldsa44);
    }
}

#[test]
fn malformed_pubkey_is_rejected() {
    let keypair = keypair(1);
    let mldsa44_keypair = mldsa44_keypair(1);
    let bytes = pubkey_bytes(&keypair);
    let mldsa44_bytes = pubkey_bytes(&mldsa44_keypair);
    let with_flag = |flag: u8| {
        let mut bytes = bytes.clone();
        bytes[0] = flag;
        bytes
    };
    let malformed = [
        vec![],
        vec![SignatureScheme::MLDSA65.flag()],
        vec![MLDSA44_FLAG],
        bytes[1..].to_vec(),
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.as_slice(), &[0]].concat(),
        with_flag(SignatureScheme::ED25519.flag()),
        with_flag(MLDSA44_FLAG),
        [&bytes[..1], &mldsa44_bytes[1..]].concat(),
        mldsa44_bytes[1..].to_vec(),
        mldsa44_bytes[..mldsa44_bytes.len() - 1].to_vec(),
        [mldsa44_bytes.as_slice(), &[0]].concat(),
        with_flag(0x08),
        with_flag(0x09),
    ];
    let pops = [
        (
            ValidatorPqPubkeyRole::Protocol,
            generate_pq_proof_of_possession(&keypair, ValidatorPqPubkeyRole::Protocol, address(3))
                .as_ref()
                .to_vec(),
        ),
        (
            ValidatorPqPubkeyRole::Network,
            generate_pq_proof_of_possession(
                &mldsa44_keypair,
                ValidatorPqPubkeyRole::Network,
                address(3),
            )
            .as_ref()
            .to_vec(),
        ),
    ];
    for bytes in malformed {
        for (role, pop) in &pops {
            assert_eq!(
                verify_pq_pubkey_registration(*role as u8, &bytes, pop, address(3)),
                Err(PqPubkeyRegistrationError::InvalidPubkey)
            );
        }
    }
}

// The proof registers one key for one role of one validator. A validator cannot register the
// key of another validator, because it cannot produce the proof for its own address.
#[test]
fn proof_of_possession_binds_key_role_and_validator() {
    let keypair = keypair(1);
    let role = ValidatorPqPubkeyRole::Protocol;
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
}

// The signed message has the flag of the scheme. A signature of the same key over the message
// with another flag does not register the key.
#[test]
fn proof_of_possession_signs_the_scheme_flag() {
    let role = ValidatorPqPubkeyRole::Network;
    let err = Err(PqPubkeyRegistrationError::InvalidProofOfPossession);

    let keypair = mldsa44_keypair(1);
    let bytes = pubkey_bytes(&keypair);
    let verify = |pop: &MLDSA44Signature| {
        verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)).map(|_| ())
    };
    let pop = keypair.sign(&proof_of_possession_digest(role as u8, &bytes, address(3)));
    assert_eq!(verify(&pop), Ok(()));
    let pop = keypair.sign(&proof_of_possession_digest(
        role as u8,
        &bytes[1..],
        address(3),
    ));
    assert_eq!(verify(&pop), err);
    let mut other_flag_bytes = bytes.clone();
    other_flag_bytes[0] = SignatureScheme::MLDSA65.flag();
    let pop: MLDSA44Signature = keypair.sign(&proof_of_possession_digest(
        role as u8,
        &other_flag_bytes,
        address(3),
    ));
    assert_eq!(
        verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)).map(|_| ()),
        err
    );

    let role = ValidatorPqPubkeyRole::Protocol;
    let keypair = self::keypair(1);
    let bytes = pubkey_bytes(&keypair);
    let mut other_flag_bytes = bytes.clone();
    other_flag_bytes[0] = MLDSA44_FLAG;
    let pop: MLDSA65Signature = keypair.sign(&proof_of_possession_digest(
        role as u8,
        &other_flag_bytes,
        address(3),
    ));
    assert_eq!(
        verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)).map(|_| ()),
        err
    );
}

// A stored key of a scheme that its role does not accept is not a key of that role.
#[test]
fn stored_key_of_another_scheme_is_absent() {
    let mldsa65_bytes = pubkey_bytes(&keypair(1));
    let mldsa44_bytes = pubkey_bytes(&mldsa44_keypair(1));
    let stored = |role, bytes: &[u8]| {
        stored_pq_public_key(role, bytes)
            .unwrap()
            .map(|pubkey| pubkey.to_bytes())
    };
    for role in ROLES {
        let (accepted, other) = if role == ValidatorPqPubkeyRole::Network {
            (&mldsa44_bytes, &mldsa65_bytes)
        } else {
            (&mldsa65_bytes, &mldsa44_bytes)
        };
        assert_eq!(stored(role, accepted), Some(accepted.clone()));
        assert_eq!(stored(role, other), None);
        assert!(stored_pq_public_key(role, &accepted[1..]).is_err());
    }
}
