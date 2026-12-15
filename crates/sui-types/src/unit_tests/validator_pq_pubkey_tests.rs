// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::base_types::ObjectID;
use crate::collection_types::Bag;
use crate::crypto::SignatureScheme;
use crate::digests::TransactionDigest;
use crate::dynamic_field::{DynamicFieldInfo, Field};
use crate::id::UID;
use crate::in_memory_storage::InMemoryStorage;
use crate::object::{MoveObject, Object, Owner};
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::hash::Sha256;
use fastcrypto::traits::KeyPair;
use fastcrypto::traits::Signer;
use fastcrypto_pq::mldsa44::{MLDSA44_PUBLIC_KEY_LENGTH, MLDSA44_SIGNATURE_LENGTH, MLDSA44KeyPair};
use fastcrypto_pq::mldsa65::{MLDSA65_PUBLIC_KEY_LENGTH, MLDSA65KeyPair};
use strum::IntoEnumIterator;

const ROLES: [ValidatorPqPubkeyRole; 3] = [
    ValidatorPqPubkeyRole::Protocol,
    ValidatorPqPubkeyRole::Network,
    ValidatorPqPubkeyRole::Worker,
];

fn keypair(seed: u8) -> MLDSA44KeyPair {
    MLDSA44KeyPair::from_bytes(&[seed; 32]).unwrap()
}

fn pubkey_bytes(keypair: &MLDSA44KeyPair) -> Vec<u8> {
    ValidatorPqPublicKey::MLDSA44(keypair.public().clone()).to_bytes()
}

/// The bytes that the registry of an older binary stored for an ML-DSA-65 key.
fn mldsa65_pubkey_bytes(seed: u8) -> Vec<u8> {
    let keypair = MLDSA65KeyPair::from_bytes(&[seed; 32]).unwrap();
    let bytes = [
        &[SignatureScheme::MLDSA65.flag()],
        keypair.public().as_ref(),
    ]
    .concat();
    assert_eq!(bytes.len(), 1 + MLDSA65_PUBLIC_KEY_LENGTH);
    bytes
}

fn address(byte: u8) -> SuiAddress {
    SuiAddress::from_bytes([byte; 32]).unwrap()
}

#[test]
fn encoding_round_trips() {
    let bytes = pubkey_bytes(&keypair(1));
    assert_eq!(bytes.len(), 1 + MLDSA44_PUBLIC_KEY_LENGTH);
    assert_eq!(bytes[0], VALIDATOR_MLDSA44_FLAG);
    let pubkey = ValidatorPqPublicKey::from_bytes(&bytes).unwrap();
    assert!(matches!(pubkey, ValidatorPqPublicKey::MLDSA44(_)));
    assert_eq!(pubkey.to_bytes(), bytes);
}

// The encoding of the registry uses the same flag space as `SignatureScheme`. No variant of
// `SignatureScheme` has the ML-DSA-44 flag, and `from_flag_byte` does not parse it.
#[test]
fn mldsa44_flag_is_not_a_signature_scheme_flag() {
    assert_eq!(VALIDATOR_MLDSA44_FLAG, 0x0a);
    for scheme in SignatureScheme::iter() {
        assert_ne!(scheme.flag(), VALIDATOR_MLDSA44_FLAG, "{scheme}");
    }
    for flag in 0..=u8::MAX {
        if let Ok(scheme) = SignatureScheme::from_flag_byte(&flag) {
            assert_ne!(flag, VALIDATOR_MLDSA44_FLAG);
            assert_eq!(scheme.flag(), flag);
        }
    }
}

// A change to the message that a proof of possession signs makes every existing proof invalid.
#[test]
fn proof_of_possession_digest_is_stable() {
    let digest = proof_of_possession_digest(
        ValidatorPqPubkeyRole::Network as u8,
        &[VALIDATOR_MLDSA44_FLAG, 1, 2, 3],
        address(3),
    );
    assert_eq!(
        Hex::encode(digest),
        "fa41a4dd8f3d6ee921d301175217cd9e5370c824611a303a998363a9a6ec91e1"
    );
}

// Signing is hedged, so the proof comes from a file. `generate_pq_proof_of_possession` produced
// it for the key pair of the seed `[7; 32]`, the network role and the address `[3; 32]`.
#[test]
fn fixed_proof_of_possession_verifies() {
    let proof = Hex::decode(include_str!("validator_pq_pubkey_mldsa44_pop.hex").trim()).unwrap();
    assert_eq!(proof.len(), MLDSA44_SIGNATURE_LENGTH);
    verify_pq_pubkey_registration(
        ValidatorPqPubkeyRole::Network as u8,
        &pubkey_bytes(&keypair(7)),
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
    let keypair = keypair(7);
    assert_eq!(
        Hex::encode(Sha256::digest(keypair.public().as_ref()).digest),
        "86c769d3b468de487eb9a09f242f7fa0b997a07ef4ded49627e7bf9539f28b62"
    );
}

#[test]
fn every_role_accepts_mldsa44() {
    let keypair = keypair(1);
    let bytes = pubkey_bytes(&keypair);
    for role in ROLES {
        let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
        assert_eq!(pop.as_ref().len(), MLDSA44_SIGNATURE_LENGTH);
        let pubkey =
            verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)).unwrap();
        assert_eq!(pubkey.to_bytes(), bytes);
    }
}

#[test]
fn every_role_rejects_mldsa65() {
    let bytes = mldsa65_pubkey_bytes(1);
    for role in ROLES {
        let pop = generate_pq_proof_of_possession(&keypair(1), role, address(3));
        assert_eq!(
            verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)),
            Err(PqPubkeyRegistrationError::InvalidPubkey)
        );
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
    let malformed = [
        vec![],
        vec![VALIDATOR_MLDSA44_FLAG],
        bytes[1..].to_vec(),
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.as_slice(), &[0]].concat(),
        [&bytes[..1], &mldsa65_pubkey_bytes(1)[1..]].concat(),
        with_flag(SignatureScheme::ED25519.flag()),
        with_flag(SignatureScheme::MLDSA65.flag()),
        with_flag(0x08),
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
    for other_role in [
        ValidatorPqPubkeyRole::Protocol,
        ValidatorPqPubkeyRole::Worker,
    ] {
        assert_eq!(verify(other_role, &bytes, pop.as_ref(), address(3)), err);
    }
    let other_bytes = pubkey_bytes(&self::keypair(2));
    assert_eq!(verify(role, &other_bytes, pop.as_ref(), address(3)), err);

    let truncated = &pop.as_ref()[..MLDSA44_SIGNATURE_LENGTH - 1];
    assert_eq!(verify(role, &bytes, truncated, address(3)), err);
    assert_eq!(verify(role, &bytes, &[], address(3)), err);
}

// The signed message has the flag of the scheme. A signature of the same key over the message
// without the flag, or with another flag, does not register the key.
#[test]
fn proof_of_possession_signs_the_scheme_flag() {
    let role = ValidatorPqPubkeyRole::Network;
    let keypair = keypair(1);
    let bytes = pubkey_bytes(&keypair);
    let verify_proof_over = |signed_bytes: &[u8]| {
        let pop: MLDSA44Signature = keypair.sign(&proof_of_possession_digest(
            role as u8,
            signed_bytes,
            address(3),
        ));
        verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3)).map(|_| ())
    };
    let mut other_flag_bytes = bytes.clone();
    other_flag_bytes[0] = SignatureScheme::MLDSA65.flag();

    let err = Err(PqPubkeyRegistrationError::InvalidProofOfPossession);
    assert_eq!(verify_proof_over(&bytes), Ok(()));
    assert_eq!(verify_proof_over(&bytes[1..]), err);
    assert_eq!(verify_proof_over(&other_flag_bytes), err);
}

// A node can hold a key that this binary cannot parse, for example an ML-DSA-65 key that a
// validator registered with an older binary. The node runs without that key.
#[test]
fn stored_key_that_does_not_parse_is_skipped() {
    let bytes = pubkey_bytes(&keypair(1));
    let stored = |bytes: &[u8]| {
        ValidatorPqPublicKey::from_bytes_or_skip(bytes, &address(3), ValidatorPqPubkeyRole::Network)
            .map(|pubkey| pubkey.to_bytes())
    };
    assert_eq!(stored(&bytes), Some(bytes.clone()));
    assert_eq!(stored(&mldsa65_pubkey_bytes(1)), None);
    assert_eq!(stored(&bytes[1..]), None);
    assert_eq!(stored(&[]), None);
}

fn metadata(extra_fields_id: ObjectID) -> ValidatorMetadataV1 {
    ValidatorMetadataV1 {
        sui_address: address(3),
        protocol_pubkey_bytes: vec![],
        network_pubkey_bytes: vec![],
        worker_pubkey_bytes: vec![],
        proof_of_possession_bytes: vec![],
        name: String::new(),
        description: String::new(),
        image_url: String::new(),
        project_url: String::new(),
        net_address: String::new(),
        p2p_address: String::new(),
        primary_address: String::new(),
        worker_address: String::new(),
        next_epoch_protocol_pubkey_bytes: None,
        next_epoch_proof_of_possession: None,
        next_epoch_network_pubkey_bytes: None,
        next_epoch_worker_pubkey_bytes: None,
        next_epoch_net_address: None,
        next_epoch_p2p_address: None,
        next_epoch_primary_address: None,
        next_epoch_worker_address: None,
        extra_fields: Bag {
            id: UID::new(extra_fields_id),
            size: 1,
        },
    }
}

/// A store that holds the current network key field of the validator with `metadata`.
fn store_with_network_key_field<V>(
    metadata: &ValidatorMetadataV1,
    value: V,
    owner: ObjectID,
) -> InMemoryStorage
where
    V: Serialize + MoveTypeTagTrait,
{
    let key = PqPubkeyKey {
        role: ValidatorPqPubkeyRole::Network as u8,
        next_epoch: false,
    };
    let field_id = DynamicFieldKey(
        metadata.extra_fields.id.id.bytes,
        key.clone(),
        PqPubkeyKey::get_type_tag(),
    )
    .into_id_with_bound(SequenceNumber::from_u64(1))
    .unwrap()
    .1;
    let contents = bcs::to_bytes(&Field {
        id: UID::new(field_id),
        name: key,
        value,
    })
    .unwrap();
    let type_ =
        DynamicFieldInfo::dynamic_field_type(PqPubkeyKey::get_type_tag(), V::get_type_tag());
    // SAFETY: A dynamic field does not have public transfer.
    let field = unsafe {
        MoveObject::new_from_execution_with_limit(
            type_.into(),
            false,
            SequenceNumber::from_u64(1),
            contents,
            u64::MAX,
        )
    }
    .unwrap();
    InMemoryStorage::new(vec![Object::new_move(
        field,
        Owner::ObjectOwner(owner.into()),
        TransactionDigest::genesis_marker(),
    )])
}

fn read_network_key(
    store: &InMemoryStorage,
    metadata: &ValidatorMetadataV1,
) -> SuiResult<Option<Vec<u8>>> {
    get_validator_pq_public_key(
        store,
        metadata,
        SequenceNumber::from_u64(1),
        ValidatorPqPubkeyRole::Network,
    )
    .map(|pubkey| pubkey.map(|pubkey| pubkey.to_bytes()))
}

// The reader skips a stored key that this binary cannot parse. It still fails on a field that
// it cannot read.
#[test]
fn reader_skips_a_stored_key_that_does_not_parse() {
    let bag_id = ObjectID::from_single_byte(1);
    let metadata = metadata(bag_id);
    let bytes = pubkey_bytes(&keypair(1));

    let store = store_with_network_key_field(&metadata, bytes.clone(), bag_id);
    assert_eq!(
        read_network_key(&store, &metadata).unwrap(),
        Some(bytes.clone())
    );
    assert_eq!(
        get_validator_pq_public_key(
            &store,
            &metadata,
            SequenceNumber::from_u64(1),
            ValidatorPqPubkeyRole::Worker,
        )
        .unwrap(),
        None
    );

    let store = store_with_network_key_field(&metadata, mldsa65_pubkey_bytes(1), bag_id);
    assert_eq!(read_network_key(&store, &metadata).unwrap(), None);

    let store = store_with_network_key_field(&metadata, u64::MAX, bag_id);
    assert!(read_network_key(&store, &metadata).is_err());

    let store = store_with_network_key_field(&metadata, bytes, ObjectID::from_single_byte(2));
    assert!(read_network_key(&store, &metadata).is_err());
}
