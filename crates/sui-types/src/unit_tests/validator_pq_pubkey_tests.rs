// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::base_types::ObjectID;
use crate::collection_types::Bag;
use crate::crypto::SignatureScheme;
use crate::id::UID;
use crate::in_memory_storage::InMemoryStorage;
use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::traits::KeyPair;
use fastcrypto::traits::Signer;
use fastcrypto_pq::mldsa44::{MLDSA44_PUBLIC_KEY_LENGTH, MLDSA44_SIGNATURE_LENGTH, MLDSA44KeyPair};
use fastcrypto_pq::mldsa65::{MLDSA65_PUBLIC_KEY_LENGTH, MLDSA65KeyPair};
use strum::IntoEnumIterator;

const ROLES: [ValidatorPqPubkeyRole; 3] = ValidatorPqPubkeyRole::ALL;

fn keypair(seed: u8) -> MLDSA44KeyPair {
    MLDSA44KeyPair::from_bytes(&[seed; 32]).unwrap()
}

fn pubkey_bytes(keypair: &MLDSA44KeyPair) -> Vec<u8> {
    ValidatorPqPublicKey::MLDSA44(keypair.public().clone()).to_bytes()
}

/// The bytes of an ML-DSA-65 key with flag 0x07, which the registry does not accept.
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
        false,
    )
    .unwrap();
}

#[test]
fn every_role_accepts_mldsa44() {
    let keypair = keypair(1);
    let bytes = pubkey_bytes(&keypair);
    for role in ROLES {
        let pop = generate_pq_proof_of_possession(&keypair, role, address(3));
        assert_eq!(pop.as_ref().len(), MLDSA44_SIGNATURE_LENGTH);
        let pubkey =
            verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3), true)
                .unwrap();
        assert_eq!(pubkey.to_bytes(), bytes);
    }
}

#[test]
fn every_role_rejects_mldsa65() {
    let bytes = mldsa65_pubkey_bytes(1);
    for role in ROLES {
        let pop = generate_pq_proof_of_possession(&keypair(1), role, address(3));
        assert_eq!(
            verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3), true),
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
            verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3), true),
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
        verify_pq_pubkey_registration(role as u8, pubkey, pop, sui_address, true).map(|_| ())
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
        verify_pq_pubkey_registration(role as u8, &bytes, pop.as_ref(), address(3), true)
            .map(|_| ())
    };
    let mut other_flag_bytes = bytes.clone();
    other_flag_bytes[0] = SignatureScheme::MLDSA65.flag();

    let err = Err(PqPubkeyRegistrationError::InvalidProofOfPossession);
    assert_eq!(verify_proof_over(&bytes), Ok(()));
    assert_eq!(verify_proof_over(&bytes[1..]), err);
    assert_eq!(verify_proof_over(&other_flag_bytes), err);
}

// A node can hold a key that this binary cannot parse, for example an ML-DSA-65 key with flag
// 0x07. Parsing returns `None` for it.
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
fn store_with_network_key_field<V>(metadata: &ValidatorMetadataV1, value: V) -> InMemoryStorage
where
    V: Serialize + serde::de::DeserializeOwned + MoveTypeTagTrait,
{
    InMemoryStorage::new(vec![pq_public_key_field_for_testing(
        metadata.extra_fields.id.id.bytes,
        ValidatorPqPubkeyRole::Network,
        value,
    )])
}

type ReadKey = Result<Vec<u8>, Vec<u8>>;

fn read_network_key(
    store: &InMemoryStorage,
    metadata: &ValidatorMetadataV1,
) -> SuiResult<Option<ReadKey>> {
    read_pq_public_key(store, metadata, ValidatorPqPubkeyRole::Network, false)
        .map(|pubkey| pubkey.map(|pubkey| pubkey.map(|pubkey| pubkey.to_bytes())))
}

// The reader returns the bytes of a stored key that this binary cannot parse. It still fails on
// a field that it cannot read.
#[test]
fn reader_returns_a_stored_key_that_does_not_parse_as_bytes() {
    let bag_id = ObjectID::from_single_byte(1);
    let metadata = metadata(bag_id);
    let bytes = pubkey_bytes(&keypair(1));

    let store = store_with_network_key_field(&metadata, bytes.clone());
    assert_eq!(
        read_network_key(&store, &metadata).unwrap(),
        Some(Ok(bytes.clone()))
    );
    assert_eq!(
        read_pq_public_key(&store, &metadata, ValidatorPqPubkeyRole::Worker, false).unwrap(),
        None
    );

    let store = store_with_network_key_field(&metadata, mldsa65_pubkey_bytes(1));
    assert_eq!(
        read_network_key(&store, &metadata).unwrap(),
        Some(Err(mldsa65_pubkey_bytes(1)))
    );

    let store = store_with_network_key_field(&metadata, u64::MAX);
    assert!(read_network_key(&store, &metadata).is_err());
}

// The value of a role is the value of its Move constant.
#[test]
fn role_value_is_move_constant() {
    for (role, value) in [
        (ValidatorPqPubkeyRole::Protocol, 0u8),
        (ValidatorPqPubkeyRole::Network, 1),
        (ValidatorPqPubkeyRole::Worker, 2),
    ] {
        assert_eq!(role as u8, value);
        assert_eq!(ValidatorPqPubkeyRole::from_u8(value), Some(role));
    }
    assert_eq!(ValidatorPqPubkeyRole::from_u8(3), None);
}

fn committee_keys(
    store: &InMemoryStorage,
    metadata: &ValidatorMetadataV1,
) -> Vec<(ValidatorPqPubkeyRole, ReadKey)> {
    get_validator_pq_public_keys(store, metadata)
        .unwrap()
        .into_iter()
        .map(|(role, pubkey)| (role, pubkey.map(|pubkey| pubkey.to_bytes())))
        .collect()
}

// The keys of a validator are read for every role that has one. A key that this binary cannot
// parse comes back as its bytes, and the keys of the other roles are still read.
#[test]
fn committee_keys_are_read_for_every_role_with_a_key() {
    let bag_id = ObjectID::from_single_byte(1);
    let mut metadata = metadata(bag_id);
    let protocol = ValidatorPqPubkeyRole::Protocol;
    let network = ValidatorPqPubkeyRole::Network;
    let worker = ValidatorPqPubkeyRole::Worker;
    let network_bytes = pubkey_bytes(&keypair(1));
    let worker_bytes = pubkey_bytes(&keypair(2));

    let store = InMemoryStorage::new(vec![
        pq_public_key_field_for_testing(bag_id, network, network_bytes.clone()),
        pq_public_key_field_for_testing(bag_id, worker, worker_bytes.clone()),
    ]);
    assert_eq!(
        committee_keys(&store, &metadata),
        vec![
            (network, Ok(network_bytes)),
            (worker, Ok(worker_bytes.clone()))
        ]
    );

    let store = InMemoryStorage::new(vec![
        pq_public_key_field_for_testing(bag_id, protocol, mldsa65_pubkey_bytes(1)),
        pq_public_key_field_for_testing(bag_id, worker, worker_bytes.clone()),
    ]);
    assert_eq!(
        committee_keys(&store, &metadata),
        vec![
            (protocol, Err(mldsa65_pubkey_bytes(1))),
            (worker, Ok(worker_bytes))
        ]
    );

    // The reader does not look up the keys of a validator whose bag is empty.
    metadata.extra_fields.size = 0;
    assert_eq!(committee_keys(&store, &metadata), vec![]);
}

#[test]
fn committee_key_field_that_does_not_decode_is_an_error() {
    let bag_id = ObjectID::from_single_byte(1);
    let metadata = metadata(bag_id);
    let store = store_with_network_key_field(&metadata, u64::MAX);
    assert!(get_validator_pq_public_keys(&store, &metadata).is_err());
}

fn double_keypair(seed: u8) -> Ed25519FnDsa512KeyPair {
    use rand::{SeedableRng, rngs::StdRng};
    let mut rng = StdRng::from_seed([seed; 32]);
    Ed25519FnDsa512KeyPair::generate_with(Ed25519KeyPair::generate(&mut rng), &mut rng)
}

#[test]
fn ed25519_fndsa512_encoding_round_trips() {
    use fastcrypto_pq::fndsa512::FNDSA512_PUBLIC_KEY_LENGTH;
    let bytes = double_keypair(1).public().to_bytes();
    assert_eq!(
        bytes.len(),
        1 + ED25519_PUBLIC_KEY_LENGTH + FNDSA512_PUBLIC_KEY_LENGTH
    );
    assert_eq!(bytes[0], VALIDATOR_ED25519_FNDSA512_FLAG);
    let pubkey = ValidatorPqPublicKey::from_bytes(&bytes).unwrap();
    assert!(matches!(pubkey, ValidatorPqPublicKey::Ed25519FnDsa512(..)));
    assert_eq!(pubkey.to_bytes(), bytes);
}

#[test]
fn ed25519_fndsa512_flag_is_not_a_signature_scheme_flag() {
    assert_eq!(VALIDATOR_ED25519_FNDSA512_FLAG, 0x0b);
    for scheme in SignatureScheme::iter() {
        assert_ne!(scheme.flag(), VALIDATOR_ED25519_FNDSA512_FLAG, "{scheme}");
    }
    assert!(SignatureScheme::from_flag_byte(&VALIDATOR_ED25519_FNDSA512_FLAG).is_err());
}

// An Ed25519 + FN-DSA-512 key signs consensus blocks, so it registers for the Worker role only,
// and only when the protocol allows it.
#[test]
fn ed25519_fndsa512_registers_for_the_worker_role_only() {
    let keypair = double_keypair(1);
    let bytes = keypair.public().to_bytes();
    let pop = keypair.proof_of_possession(address(3));
    let verify = |role: ValidatorPqPubkeyRole, allowed: bool| {
        verify_pq_pubkey_registration(role as u8, &bytes, &pop, address(3), allowed).map(|_| ())
    };
    assert_eq!(verify(ValidatorPqPubkeyRole::Worker, true), Ok(()));
    let err = Err(PqPubkeyRegistrationError::InvalidPubkey);
    for role in ROLES {
        assert_eq!(verify(role, false), err);
    }
    assert_eq!(verify(ValidatorPqPubkeyRole::Protocol, true), err);
    assert_eq!(verify(ValidatorPqPubkeyRole::Network, true), err);
}

// The proof is the Ed25519 signature followed by the FN-DSA-512 signature, and both must verify.
#[test]
fn ed25519_fndsa512_proof_of_possession_needs_both_signatures() {
    let keypair = double_keypair(1);
    let bytes = keypair.public().to_bytes();
    let pop = keypair.proof_of_possession(address(3));
    let verify = |pop: &[u8], sui_address| {
        verify_pq_pubkey_registration(
            ValidatorPqPubkeyRole::Worker as u8,
            &bytes,
            pop,
            sui_address,
            true,
        )
        .map(|_| ())
    };
    assert_eq!(verify(&pop, address(3)), Ok(()));

    let err = Err(PqPubkeyRegistrationError::InvalidProofOfPossession);
    assert_eq!(verify(&pop, address(4)), err);
    for index in [0, ED25519_SIGNATURE_LENGTH + 1] {
        let mut tampered = pop.clone();
        tampered[index] ^= 1;
        assert_eq!(verify(&tampered, address(3)), err);
    }
    assert_eq!(verify(&pop[..ED25519_SIGNATURE_LENGTH], address(3)), err);
    assert_eq!(verify(&pop[..pop.len() - 1], address(3)), err);
    assert_eq!(verify(&[], address(3)), err);
    let other_pop = double_keypair(2).proof_of_possession(address(3));
    assert_eq!(verify(&other_pop, address(3)), err);
}

#[test]
fn malformed_ed25519_fndsa512_pubkey_is_rejected() {
    let bytes = double_keypair(1).public().to_bytes();
    // FN-DSA-512 coefficients must be less than 12289, and 14 bits of ones are 16383.
    let mut bad_fndsa512 = bytes.clone();
    bad_fndsa512[1 + ED25519_PUBLIC_KEY_LENGTH + 1..].fill(0xff);
    let malformed = [
        vec![VALIDATOR_ED25519_FNDSA512_FLAG],
        bytes[..1 + ED25519_PUBLIC_KEY_LENGTH].to_vec(),
        bytes[..bytes.len() - 1].to_vec(),
        [bytes.as_slice(), &[0]].concat(),
        bad_fndsa512,
    ];
    for bytes in malformed {
        assert!(ValidatorPqPublicKey::from_bytes(&bytes).is_err());
    }
}

#[test]
fn ed25519_fndsa512_key_pair_encoding_round_trips() {
    let keypair = double_keypair(1);
    let encoded = keypair.encode_base64();
    let decoded = Ed25519FnDsa512KeyPair::decode_base64(&encoded).unwrap();
    assert_eq!(decoded.public(), keypair.public());
    assert_eq!(decoded.encode_base64(), encoded);
    assert_eq!(
        format!("{decoded:?}"),
        "Ed25519FnDsa512KeyPair(..)",
        "Debug must not print the private key"
    );

    // An Ed25519 key in the `SuiKeyPair` encoding is not a double key.
    use fastcrypto::traits::EncodeDecodeBase64;
    let ed25519 = crate::crypto::SuiKeyPair::Ed25519(keypair.ed25519().copy());
    assert!(Ed25519FnDsa512KeyPair::decode_base64(&ed25519.encode_base64()).is_err());
    assert!(crate::crypto::SuiKeyPair::decode_base64(&encoded).is_err());
}
