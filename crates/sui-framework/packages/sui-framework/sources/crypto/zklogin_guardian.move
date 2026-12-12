// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

/// Registry of enclave signing keys authorized to act as zkLogin guardians.
module sui::zklogin_guardian;

use sui::clock::Clock;
use sui::derived_object;
use sui::nitro_attestation;
use sui::protocol_config;

const ENotOperator: u64 = 0;
const EUnexpectedPcrs: u64 = 1;
const EUnexpectedPublicKey: u64 = 2;
const EKeyAlreadyRegistered: u64 = 3;
const EKeyNotRegistered: u64 = 4;
const EInvalidParent: u64 = 5;

public struct ZkLoginGuardianState has key {
    id: UID,
    active_enclave_ephemeral_pks: vector<vector<u8>>,
}

public struct GuardianStateKey() has copy, drop, store;

/// Creates the shared registry by claiming its ID under the Sui system state UID.
public fun create(system_state_id: &mut UID) {
    assert!(system_state_id.to_address() == @0x5, EInvalidParent);
    transfer::share_object(ZkLoginGuardianState {
        id: derived_object::claim(system_state_id, GuardianStateKey()),
        active_enclave_ephemeral_pks: vector[],
    });
}

/// Registers the ephemeral public key from a verified Nitro attestation.
/// The operator authorizes the key and its attestation by signing the enclosing transaction.
entry fun register(
    state: &mut ZkLoginGuardianState,
    attestation: vector<u8>,
    clock: &Clock,
    ctx: &TxContext,
) {
    let (is_operator, approved_pcrs) = protocol_config::zklogin_guardian_policy(ctx.sender());
    assert!(is_operator, ENotOperator);
    let document = nitro_attestation::load_verified(attestation, clock);

    assert!(matches_pcrs(document.pcrs(), &approved_pcrs), EUnexpectedPcrs);

    let attested = document.public_key();
    assert!(attested.is_some(), EUnexpectedPublicKey);
    let ephemeral_public_key = *attested.borrow();
    assert!(!ephemeral_public_key.is_empty(), EUnexpectedPublicKey);

    let keys = &mut state.active_enclave_ephemeral_pks;
    assert!(!keys.contains(&ephemeral_public_key), EKeyAlreadyRegistered);
    keys.push_back(ephemeral_public_key);
}

/// Any allowlisted operator can revoke an active enclave signing key.
entry fun remove(
    state: &mut ZkLoginGuardianState,
    ephemeral_public_key: vector<u8>,
    ctx: &TxContext,
) {
    let (is_operator, _) = protocol_config::zklogin_guardian_policy(ctx.sender());
    assert!(is_operator, ENotOperator);
    let keys = &mut state.active_enclave_ephemeral_pks;
    let (found, index) = keys.index_of(&ephemeral_public_key);
    assert!(found, EKeyNotRegistered);
    keys.remove(index);
}

#[test]
fun pcr_policy_matches_measurements_by_index() {
    let pcrs = vector[
        nitro_attestation::pcr_for_testing(0, b"first"),
        nitro_attestation::pcr_for_testing(8, b"last"),
    ];
    let expected = vector[
        nitro_attestation::pcr_for_testing(8, b"last"),
        nitro_attestation::pcr_for_testing(0, b"first"),
    ];
    assert!(matches_pcrs(&pcrs, &expected));
    assert!(!matches_pcrs(&pcrs, &vector[nitro_attestation::pcr_for_testing(7, b"last")]));
    assert!(!matches_pcrs(&pcrs, &vector[nitro_attestation::pcr_for_testing(0, b"last")]));
    assert!(!matches_pcrs(&pcrs, &vector[]));
}

#[test]
#[expected_failure(abort_code = EInvalidParent)]
fun create_rejects_non_system_uid() {
    let mut ctx = tx_context::dummy();
    let mut id = object::new(&mut ctx);
    create(&mut id);
    id.delete();
}

fun matches_pcrs(
    pcrs: &vector<nitro_attestation::PCREntry>,
    expected: &vector<nitro_attestation::PCREntry>,
): bool {
    !expected.is_empty() && expected.all!(|entry| {
        pcrs.any!(|pcr| pcr.index() == entry.index() && pcr.value() == entry.value())
    })
}
