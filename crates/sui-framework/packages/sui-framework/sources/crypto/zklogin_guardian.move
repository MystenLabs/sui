// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

/// Registry of enclave signing keys authorized to act as zkLogin guardians.
module sui::zklogin_guardian;

use sui::clock;
use sui::derived_object;
use sui::dynamic_field;
use sui::event;
use sui::hash;
use sui::nitro_attestation;

#[error(code = 0)]
const ENotOperator: vector<u8> = b"Caller is not the configured zkLogin guardian operator.";
#[error(code = 1)]
const EUnexpectedPcrs: vector<u8> =
    b"Attestation PCR measurements do not match the approved policy.";
#[error(code = 2)]
const EUnexpectedPublicKey: vector<u8> =
    b"Attested public key does not match the provided public key.";
#[error(code = 3)]
const EKeyAlreadyRegistered: vector<u8> = b"Enclave public key is already registered.";
#[error(code = 4)]
const EKeyNotRegistered: vector<u8> = b"Enclave public key is not registered.";
#[error(code = 5)]
const EInvalidParent: vector<u8> = b"Registry parent must be the Sui system state (0x5).";
#[error(code = 6)]
const EGuardianNotEnabled: vector<u8> = b"zkLogin guardian is not enabled on this network.";
#[error(code = 7)]
const EWrongInnerVersion: vector<u8> = b"Unsupported zkLogin guardian state version.";
#[error(code = 8)]
const ETooManyEnclaveKeys: vector<u8> = b"Maximum number of active enclave public keys reached.";

const MAX_KEYS: u64 = 128;
const CURRENT_VERSION: u64 = 1;

/// Singleton shared registry on each network with a zkLogin guardian policy.
/// Its object ID is derived from the Sui system state's UID (0x5).
/// The version selects the dynamic field containing the active key set.
public struct ZkLoginGuardianState has key {
    id: UID,
    version: u64,
}

public struct ZkLoginGuardianStateV1 has store {
    /// 128 fixed slots indexed from 0 to 127. Removing a key leaves other indices unchanged.
    active_enclave_public_keys: vector<Option<vector<u8>>>,
}

public struct GuardianStateKey() has copy, drop, store;

/// Emitted when an enclave signing key becomes active.
public struct EnclaveKeyRegistered has copy, drop {
    key_index: u8,
    public_key: vector<u8>,
}

/// Emitted when an enclave signing key is removed from the active set.
public struct EnclaveKeyRemoved has copy, drop {
    key_index: u8,
    public_key: vector<u8>,
}

/// Creates the shared registry once on networks with a guardian policy.
/// This function is public so the system package at 0x3 can call it.
/// Only the Sui system state UID (0x5) can serve as the parent.
public fun create(system_state_id: &mut UID) {
    assert!(system_state_id.to_address() == @0x5, EInvalidParent);
    let (operator, approved_pcrs) = operator_policy();
    assert!(operator.is_some() && !approved_pcrs.is_empty(), EGuardianNotEnabled);
    let mut state = ZkLoginGuardianState {
        id: derived_object::claim(system_state_id, GuardianStateKey()),
        version: CURRENT_VERSION,
    };
    dynamic_field::add(
        &mut state.id,
        CURRENT_VERSION,
        ZkLoginGuardianStateV1 {
            active_enclave_public_keys: vector::tabulate!(MAX_KEYS, |_| option::none()),
        },
    );
    transfer::share_object(state);
}

/// Registers an attested enclave key in the lowest vacant slot and emits its index.
/// `public_key` is treated as opaque non-empty key bytes whose `blake2b256` digest must match
/// the attestation document's `public_key` field.
entry fun register(
    state: &mut ZkLoginGuardianState,
    attestation: vector<u8>,
    public_key: vector<u8>,
    ctx: &TxContext,
) {
    let approved_pcrs = authorize_operator(ctx);
    let document = nitro_attestation::load_verified(attestation, clock::borrow());
    state.register_document(&document, &approved_pcrs, public_key);
}

fun register_document(
    state: &mut ZkLoginGuardianState,
    document: &nitro_attestation::NitroAttestationDocument,
    approved_pcrs: &vector<nitro_attestation::PCREntry>,
    public_key: vector<u8>,
) {
    assert!(matches_pcrs(document.pcrs(), approved_pcrs), EUnexpectedPcrs);
    assert!(matches_attested_public_key(document.public_key(), &public_key), EUnexpectedPublicKey);

    let key_index = insert_key(&mut state.load_inner_mut().active_enclave_public_keys, public_key);
    event::emit(EnclaveKeyRegistered { key_index, public_key });
}

/// Only the operator can remove a key. PCR changes and new registrations leave it active.
/// Removal frees its slot immediately and leaves all other key indices unchanged.
/// The operator can register the same key again with a valid attestation.
entry fun remove(state: &mut ZkLoginGuardianState, public_key: vector<u8>, ctx: &TxContext) {
    let _ = authorize_operator(ctx);
    let keys = &mut state.load_inner_mut().active_enclave_public_keys;
    let index = keys
        .find_index!(|slot| slot.is_some_and!(|key| key == &public_key))
        .destroy_or!(abort EKeyNotRegistered);
    let public_key = keys[index].extract();
    event::emit(EnclaveKeyRemoved { key_index: index as u8, public_key });
}

/// Returns the configured operator and approved PCRs, or (none, []) if disabled.
native fun operator_policy(): (Option<address>, vector<nitro_attestation::PCREntry>);

fun authorize_operator(ctx: &TxContext): vector<nitro_attestation::PCREntry> {
    let (operator, approved_pcrs) = operator_policy();
    assert!(operator.is_some_and!(|addr| addr == ctx.sender()), ENotOperator);
    approved_pcrs
}

fun insert_key(keys: &mut vector<Option<vector<u8>>>, public_key: vector<u8>): u8 {
    assert!(!public_key.is_empty(), EUnexpectedPublicKey);
    assert!(!keys.any!(|slot| slot.is_some_and!(|key| key == &public_key)), EKeyAlreadyRegistered);
    let index = keys.find_index!(|slot| slot.is_none()).destroy_or!(abort ETooManyEnclaveKeys);
    keys[index].fill(public_key);
    index as u8
}

fun load_inner_mut(self: &mut ZkLoginGuardianState): &mut ZkLoginGuardianStateV1 {
    assert!(self.version == CURRENT_VERSION, EWrongInnerVersion);
    dynamic_field::borrow_mut(&mut self.id, self.version)
}

fun matches_pcrs(
    pcrs: &vector<nitro_attestation::PCREntry>,
    expected: &vector<nitro_attestation::PCREntry>,
): bool {
    !expected.is_empty() && expected.all!(|entry| {
        pcrs.any!(|pcr| pcr.index() == entry.index() && pcr.value() == entry.value())
    })
}

fun matches_attested_public_key(attested: &Option<vector<u8>>, public_key: &vector<u8>): bool {
    attested.is_some_and!(|expected| expected == &hash::blake2b256(public_key))
}

#[test_only]
public(package) fun max_keys_for_testing(): u64 {
    MAX_KEYS
}

#[test_only]
public(package) fun insert_key_for_testing(
    keys: &mut vector<Option<vector<u8>>>,
    public_key: vector<u8>,
): u8 {
    insert_key(keys, public_key)
}

#[test_only]
public(package) fun matches_pcrs_for_testing(
    pcrs: &vector<nitro_attestation::PCREntry>,
    expected: &vector<nitro_attestation::PCREntry>,
): bool {
    matches_pcrs(pcrs, expected)
}

#[test_only]
public(package) fun matches_attested_public_key_for_testing(
    attested: &Option<vector<u8>>,
    public_key: &vector<u8>,
): bool {
    matches_attested_public_key(attested, public_key)
}

#[test_only]
public(package) fun new_for_testing(
    version: u64,
    active_enclave_public_keys: vector<Option<vector<u8>>>,
    ctx: &mut TxContext,
): ZkLoginGuardianState {
    let mut id = object::new(ctx);
    dynamic_field::add(&mut id, version, ZkLoginGuardianStateV1 { active_enclave_public_keys });
    ZkLoginGuardianState { id, version }
}

#[test_only]
public(package) fun keys_for_testing(state: &mut ZkLoginGuardianState): vector<Option<vector<u8>>> {
    state.load_inner_mut().active_enclave_public_keys
}

#[test_only]
public(package) fun register_document_for_testing(
    state: &mut ZkLoginGuardianState,
    document: &nitro_attestation::NitroAttestationDocument,
    approved_pcrs: &vector<nitro_attestation::PCREntry>,
    public_key: vector<u8>,
) {
    state.register_document(document, approved_pcrs, public_key);
}

#[test_only]
public(package) fun registered_for_testing(
    key_index: u8,
    public_key: vector<u8>,
): EnclaveKeyRegistered {
    EnclaveKeyRegistered { key_index, public_key }
}

#[test_only]
public(package) fun removed_for_testing(key_index: u8, public_key: vector<u8>): EnclaveKeyRemoved {
    EnclaveKeyRemoved { key_index, public_key }
}

#[test_only]
public(package) fun operator_for_testing(): address {
    let (operator, _) = operator_policy();
    operator.destroy_some()
}
