// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::base_types::{EpochId, MoveObjectType, ObjectID, TransactionDigest};
use crate::collection_types::Bag;
use crate::dynamic_field::DynamicFieldInfo;
use crate::error::SuiErrorKind;
use crate::id::UID;
use crate::object::{MoveObject, Object, Owner};
use crate::storage::{BackingPackageStore, PackageObject, check_child_object_owner};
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

// The stored role is the value of the Move constant, not the index of the variant.
#[test]
fn role_serializes_as_move_constant() {
    for (role, value) in [
        (ValidatorPqPubkeyRole::Protocol, 0u8),
        (ValidatorPqPubkeyRole::Network, 1),
        (ValidatorPqPubkeyRole::Worker, 2),
    ] {
        assert_eq!(bcs::to_bytes(&role).unwrap(), vec![value]);
        assert_eq!(
            bcs::from_bytes::<ValidatorPqPubkeyRole>(&[value]).unwrap(),
            role
        );
    }
    assert!(bcs::from_bytes::<ValidatorPqPubkeyRole>(&[3]).is_err());
}

/// A store of dynamic field objects that keeps every version that is written to it.
#[derive(Default)]
struct TestStore {
    objects: Vec<Object>,
    fails: bool,
}

impl BackingPackageStore for TestStore {
    fn get_package_object(&self, _package_id: &ObjectID) -> SuiResult<Option<PackageObject>> {
        Ok(None)
    }
}

impl RuntimeObjectResolver for TestStore {
    fn read_child_object(
        &self,
        parent: &ObjectID,
        child: &ObjectID,
        child_version_upper_bound: SequenceNumber,
    ) -> SuiResult<Option<Object>> {
        if self.fails {
            return Err(SuiErrorKind::Storage("the store fails".to_owned()).into());
        }
        self.objects
            .iter()
            .filter(|object| object.id() == *child && object.version() <= child_version_upper_bound)
            .max_by_key(|object| object.version())
            .cloned()
            .map(|object| check_child_object_owner(parent, object))
            .transpose()
    }

    fn get_object_received_at_version(
        &self,
        _owner: &ObjectID,
        _receiving_object_id: &ObjectID,
        _receive_object_at_version: SequenceNumber,
        _epoch_id: EpochId,
    ) -> SuiResult<Option<Object>> {
        unimplemented!()
    }
}

fn metadata(extra_fields: ObjectID, size: u64) -> ValidatorMetadataV1 {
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
            id: UID::new(extra_fields),
            size,
        },
    }
}

/// The dynamic field of the bag `extra_fields` that holds `bytes` as the key for `role`,
/// written at `version`.
fn pubkey_field(
    extra_fields: ObjectID,
    role: ValidatorPqPubkeyRole,
    version: u64,
    bytes: Vec<u8>,
) -> Object {
    let key = PqPubkeyKey {
        role: role as u8,
        next_epoch: false,
    };
    let field = DynamicFieldKey(extra_fields, key, PqPubkeyKey::get_type_tag())
        .into_field(bytes)
        .unwrap()
        .into_inner();
    let type_ = MoveObjectType::from(DynamicFieldInfo::dynamic_field_type(
        PqPubkeyKey::get_type_tag(),
        Vec::<u8>::get_type_tag(),
    ));
    let move_object = unsafe {
        MoveObject::new_from_execution_with_limit(
            type_,
            false,
            SequenceNumber::from_u64(version),
            bcs::to_bytes(&field).unwrap(),
            u64::MAX,
        )
    }
    .unwrap();
    Object::new_move(
        move_object,
        Owner::ObjectOwner(extra_fields.into()),
        TransactionDigest::genesis_marker(),
    )
}

#[test]
fn committee_keys_are_read_for_every_role_with_a_key() {
    let extra_fields = ObjectID::from_single_byte(7);
    let network = pubkey_bytes(&keypair(1));
    let worker = pubkey_bytes(&keypair(2));
    let store = TestStore {
        objects: vec![
            pubkey_field(
                extra_fields,
                ValidatorPqPubkeyRole::Network,
                5,
                network.clone(),
            ),
            pubkey_field(
                extra_fields,
                ValidatorPqPubkeyRole::Worker,
                5,
                worker.clone(),
            ),
        ],
        fails: false,
    };
    let pubkeys = get_validator_pq_public_keys(
        &store,
        &metadata(extra_fields, 2),
        SequenceNumber::from_u64(5),
    )
    .unwrap();
    let pubkeys: Vec<_> = pubkeys
        .into_iter()
        .map(|(role, pubkey)| (role, pubkey.to_bytes()))
        .collect();
    assert_eq!(
        pubkeys,
        vec![
            (ValidatorPqPubkeyRole::Network, network),
            (ValidatorPqPubkeyRole::Worker, worker),
        ]
    );
}

// The store holds a key that was written after the version of the system state object that
// the caller holds. The read returns the key as of that version, not the latest key.
#[test]
fn committee_keys_are_read_as_of_the_system_state_object_version() {
    let extra_fields = ObjectID::from_single_byte(7);
    let role = ValidatorPqPubkeyRole::Network;
    let old = pubkey_bytes(&keypair(1));
    let new = pubkey_bytes(&keypair(2));
    let store = TestStore {
        objects: vec![
            pubkey_field(extra_fields, role, 5, old.clone()),
            pubkey_field(extra_fields, role, 9, new.clone()),
        ],
        fails: false,
    };
    let read = |version| {
        get_validator_pq_public_keys(
            &store,
            &metadata(extra_fields, 1),
            SequenceNumber::from_u64(version),
        )
        .unwrap()
        .into_iter()
        .map(|(_, pubkey)| pubkey.to_bytes())
        .collect::<Vec<_>>()
    };
    assert!(read(4).is_empty());
    assert_eq!(read(5), vec![old.clone()]);
    assert_eq!(read(8), vec![old]);
    assert_eq!(read(9), vec![new]);
}

// A key of a scheme that this binary does not know is left out. The keys of the other roles
// are still read.
#[test]
fn committee_key_of_unknown_scheme_is_skipped() {
    let extra_fields = ObjectID::from_single_byte(7);
    let worker = pubkey_bytes(&keypair(2));
    let store = TestStore {
        objects: vec![
            pubkey_field(
                extra_fields,
                ValidatorPqPubkeyRole::Network,
                5,
                vec![0xff, 1, 2, 3],
            ),
            pubkey_field(
                extra_fields,
                ValidatorPqPubkeyRole::Worker,
                5,
                worker.clone(),
            ),
        ],
        fails: false,
    };
    let pubkeys = get_validator_pq_public_keys(
        &store,
        &metadata(extra_fields, 2),
        SequenceNumber::from_u64(5),
    )
    .unwrap();
    assert_eq!(pubkeys.len(), 1);
    assert_eq!(pubkeys[0].0, ValidatorPqPubkeyRole::Worker);
    assert_eq!(pubkeys[0].1.to_bytes(), worker);
}

#[test]
fn committee_key_read_error_is_returned() {
    let extra_fields = ObjectID::from_single_byte(7);
    let store = TestStore {
        objects: vec![],
        fails: true,
    };
    let err = get_validator_pq_public_keys(
        &store,
        &metadata(extra_fields, 1),
        SequenceNumber::from_u64(5),
    )
    .unwrap_err();
    assert!(matches!(err.as_inner(), SuiErrorKind::Storage(_)));

    // The bag of a validator without keys is empty, so the store is not read.
    let pubkeys = get_validator_pq_public_keys(
        &store,
        &metadata(extra_fields, 0),
        SequenceNumber::from_u64(5),
    )
    .unwrap();
    assert!(pubkeys.is_empty());
}
