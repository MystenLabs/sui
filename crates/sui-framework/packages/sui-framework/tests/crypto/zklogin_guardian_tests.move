// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#[test_only]
module sui::zklogin_guardian_tests;

use std::bcs;
use std::unit_test::{assert_eq, destroy};
use sui::event;
use sui::hash;
use sui::nitro_attestation::{document_for_testing, pcr_for_testing};
use sui::zklogin_guardian::{Self, EnclaveKeyRegistered, EnclaveKeyRemoved};

public struct OtherParent has key {
    id: UID,
}

#[test, expected_failure(abort_code = zklogin_guardian::EInvalidParent)]
fun create_rejects_non_system_uid() {
    let mut ctx = tx_context::dummy();
    let mut parent = OtherParent { id: object::new(&mut ctx) };
    zklogin_guardian::create(&mut parent.id);
    abort
}

fun operator_ctx(): TxContext {
    tx_context::new_from_hint(zklogin_guardian::operator_for_testing(), 0, 0, 0, 0)
}

fun test_document(
    pcr_val: vector<u8>,
    attested_pk: Option<vector<u8>>,
): sui::nitro_attestation::NitroAttestationDocument {
    document_for_testing(vector[pcr_for_testing(0, pcr_val)], attested_pk)
}

#[test]
fun remove_frees_slot_and_emits_event() {
    let ctx = &mut operator_ctx();
    let keys = vector[option::some(b"a"), option::some(b"b")];
    let mut state = zklogin_guardian::new_for_testing(1, keys, ctx);

    state.remove(b"b", ctx);

    assert_eq!(state.keys_for_testing(), vector[option::some(b"a"), option::none()]);
    assert_eq!(
        event::events_by_type<EnclaveKeyRemoved>(),
        vector[zklogin_guardian::removed_for_testing(1, b"b")],
    );
    destroy(state);
}

#[test, expected_failure(abort_code = zklogin_guardian::EKeyNotRegistered)]
fun remove_rejects_unregistered_key() {
    let ctx = &mut operator_ctx();
    let mut state = zklogin_guardian::new_for_testing(1, vector[option::some(b"a")], ctx);
    state.remove(b"b", ctx);
    abort
}

#[test, expected_failure(abort_code = zklogin_guardian::ENotOperator)]
fun remove_rejects_non_operator() {
    let ctx = &mut tx_context::dummy();
    let mut state = zklogin_guardian::new_for_testing(1, vector[option::some(b"a")], ctx);
    state.remove(b"a", ctx);
    abort
}

#[test, expected_failure(abort_code = zklogin_guardian::EWrongInnerVersion)]
fun remove_rejects_wrong_version() {
    let ctx = &mut operator_ctx();
    let mut state = zklogin_guardian::new_for_testing(2, vector[option::some(b"a")], ctx);
    state.remove(b"a", ctx);
    abort
}

#[test]
fun register_fills_slot_and_emits_event() {
    let ctx = &mut tx_context::dummy();
    let mut state = zklogin_guardian::new_for_testing(
        1,
        vector[option::some(b"a"), option::none()],
        ctx,
    );
    let doc = test_document(b"pcr", option::some(hash::blake2b256(&b"b")));

    state.register_document_for_testing(&doc, &vector[pcr_for_testing(0, b"pcr")], b"b");

    assert_eq!(state.keys_for_testing(), vector[option::some(b"a"), option::some(b"b")]);
    assert_eq!(
        event::events_by_type<EnclaveKeyRegistered>(),
        vector[zklogin_guardian::registered_for_testing(1, b"b")],
    );
    destroy(state);
}

#[test, expected_failure(abort_code = zklogin_guardian::EUnexpectedPcrs)]
fun register_rejects_unapproved_pcrs() {
    let ctx = &mut tx_context::dummy();
    let mut state = zklogin_guardian::new_for_testing(1, vector[option::none()], ctx);
    let doc = test_document(b"other", option::some(hash::blake2b256(&b"a")));
    state.register_document_for_testing(&doc, &vector[pcr_for_testing(0, b"pcr")], b"a");
    abort
}

#[test, expected_failure(abort_code = zklogin_guardian::EUnexpectedPublicKey)]
fun register_rejects_unexpected_public_key() {
    let ctx = &mut tx_context::dummy();
    let mut state = zklogin_guardian::new_for_testing(1, vector[option::none()], ctx);
    let doc = test_document(b"pcr", option::some(hash::blake2b256(&b"other")));
    state.register_document_for_testing(&doc, &vector[pcr_for_testing(0, b"pcr")], b"a");
    abort
}

#[test, expected_failure(abort_code = zklogin_guardian::EWrongInnerVersion)]
fun register_rejects_wrong_version() {
    let ctx = &mut tx_context::dummy();
    let mut state = zklogin_guardian::new_for_testing(2, vector[option::none()], ctx);
    let doc = test_document(b"pcr", option::some(hash::blake2b256(&b"a")));
    state.register_document_for_testing(&doc, &vector[pcr_for_testing(0, b"pcr")], b"a");
    abort
}

#[test]
fun pcr_policy_matches_measurements_by_index() {
    let pcrs = vector[
        pcr_for_testing(0, b"first"),
        pcr_for_testing(4, b"extra"),
        pcr_for_testing(8, b"last"),
    ];
    let expected = vector[pcr_for_testing(8, b"last"), pcr_for_testing(0, b"first")];
    assert!(zklogin_guardian::matches_pcrs_for_testing(&pcrs, &expected));
    assert!(!zklogin_guardian::matches_pcrs_for_testing(&vector[], &expected));
    assert!(
        !zklogin_guardian::matches_pcrs_for_testing(
            &pcrs,
            &vector[pcr_for_testing(0, b"first"), pcr_for_testing(8, b"wrong")],
        ),
    );
    assert!(
        !zklogin_guardian::matches_pcrs_for_testing(
            &pcrs,
            &vector[pcr_for_testing(7, b"last")],
        ),
    );
    assert!(
        !zklogin_guardian::matches_pcrs_for_testing(
            &pcrs,
            &vector[pcr_for_testing(0, b"last")],
        ),
    );
    assert!(!zklogin_guardian::matches_pcrs_for_testing(&pcrs, &vector[]));
}

#[test]
fun reuse_lowest_vacant_slot() {
    let max_keys = zklogin_guardian::max_keys_for_testing();
    let mut keys = vector::tabulate!(max_keys, |i| {
        option::some(vector[i as u8])
    });
    keys[127].extract();
    keys[1].extract();
    let replacement = b"replacement";
    assert_eq!(zklogin_guardian::insert_key_for_testing(&mut keys, replacement), 1);
    assert!(keys[0].contains(&vector[0u8]));
    assert!(keys[1].contains(&replacement));
    assert!(keys[2].contains(&vector[2u8]));
    assert!(keys[127].is_none());
    assert_eq!(zklogin_guardian::insert_key_for_testing(&mut keys, b"last"), 127);
}

#[test, expected_failure(abort_code = zklogin_guardian::ETooManyEnclaveKeys)]
fun reject_excess_key() {
    let max_keys = zklogin_guardian::max_keys_for_testing();
    let mut keys = vector::tabulate!(max_keys, |_| option::none());
    max_keys.do!(|i| {
        let key = vector[i as u8];
        assert_eq!(zklogin_guardian::insert_key_for_testing(&mut keys, key), i as u8);
    });
    zklogin_guardian::insert_key_for_testing(&mut keys, b"excess");
}

#[test, expected_failure(abort_code = zklogin_guardian::EUnexpectedPublicKey)]
fun reject_empty_key() {
    let ctx = &mut tx_context::dummy();
    let mut state = zklogin_guardian::new_for_testing(1, vector[option::none()], ctx);
    let doc = test_document(b"pcr", option::some(hash::blake2b256(&vector[])));
    state.register_document_for_testing(&doc, &vector[pcr_for_testing(0, b"pcr")], vector[]);
    abort
}

#[test]
fun attested_public_key_matches_blake2b256_hash() {
    let p384_key = vector::tabulate!(50, |i| i as u8);
    let p384_hash = hash::blake2b256(&p384_key);
    assert!(
        zklogin_guardian::matches_attested_public_key_for_testing(
            &option::some(p384_hash),
            &p384_key,
        ),
    );

    let mldsa_key = vector::tabulate!(1953, |i| (i % 256) as u8);
    let mldsa_hash = hash::blake2b256(&mldsa_key);
    assert!(
        zklogin_guardian::matches_attested_public_key_for_testing(
            &option::some(mldsa_hash),
            &mldsa_key,
        ),
    );

    assert!(!zklogin_guardian::matches_attested_public_key_for_testing(&option::none(), &p384_key));
    assert!(
        !zklogin_guardian::matches_attested_public_key_for_testing(
            &option::some(mldsa_hash),
            &p384_key,
        ),
    );
}

#[test]
fun remove_and_register_different_key_reuses_slot() {
    let ctx = &mut operator_ctx();
    let mut state = zklogin_guardian::new_for_testing(
        1,
        vector[option::some(b"first"), option::some(b"second")],
        ctx,
    );
    let pcr = vector[pcr_for_testing(0, b"pcr")];
    let doc = test_document(b"pcr", option::some(hash::blake2b256(&b"third")));

    state.remove(b"first", ctx);
    state.register_document_for_testing(&doc, &pcr, b"third");

    assert_eq!(state.keys_for_testing(), vector[option::some(b"third"), option::some(b"second")]);
    assert_eq!(
        event::events_by_type<EnclaveKeyRemoved>(),
        vector[zklogin_guardian::removed_for_testing(0, b"first")],
    );
    assert_eq!(
        event::events_by_type<EnclaveKeyRegistered>(),
        vector[zklogin_guardian::registered_for_testing(0, b"third")],
    );
    destroy(state);
}

#[test]
fun capacity_with_large_keys_within_object_size_limit() {
    let max_keys = zklogin_guardian::max_keys_for_testing();
    let mut keys = vector::tabulate!(max_keys, |_| option::none());
    // 1,953 bytes = flagged ML-DSA-65 public key (1-byte scheme flag + 1,952-byte key).
    let template = vector::tabulate!(1952, |_| 1u8);
    max_keys.do!(|i| {
        let mut key = template;
        key.push_back(i as u8);
        assert_eq!(zklogin_guardian::insert_key_for_testing(&mut keys, key), i as u8);
    });
    // Must stay below Sui's 256,000-byte max_move_object_size (leaving headroom for DF wrapper).
    assert!(bcs::to_bytes(&keys).length() < 255_000);
}

#[test, expected_failure(abort_code = zklogin_guardian::EKeyAlreadyRegistered)]
fun reject_duplicate_after_removal() {
    let mut keys = vector[option::some(b"first"), option::some(b"second")];
    keys[0].extract();
    zklogin_guardian::insert_key_for_testing(&mut keys, b"second");
}
