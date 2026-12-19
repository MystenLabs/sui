// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::traits::KeyPair;
use move_command_line_common::error_bitset::ErrorBitset;
use move_core_types::identifier::Identifier;
use rand::{SeedableRng, rngs::StdRng};
use sui_protocol_config::{Chain, ZkLoginGuardianPolicy};
use sui_types::crypto::{deterministic_random_account_key, get_key_pair_from_rng};
use sui_types::dynamic_field::get_dynamic_field_object_from_store;
use sui_types::execution_status::ExecutionErrorKind;
use sui_types::nitro_attestation::parse_nitro_attestation;
use sui_types::transaction::{CallArg, ObjectArg, SharedObjectMutability};
use sui_types::zklogin_guardian::{GuardianSnapshot, guardian_object_id};
use sui_types::{SUI_FRAMEWORK_PACKAGE_ID, SUI_SYSTEM_PACKAGE_ID};

use super::*;

type PcrMeasurements = Vec<(u8, Vec<u8>)>;

const NITRO_ATTESTATION_NO_PUBLIC_KEY: &str =
    include_str!("../../sui-types/src/unit_tests/nitro_attestation_no_public_key.hex");
const NITRO_ATTESTATION_PCR16: &str =
    include_str!("../../sui-types/src/unit_tests/nitro_attestation_pcr16.hex");
const GUARDIAN_ENCLAVE_ATTESTATION: &str = include_str!("zklogin_guardian_enclave_attestation.hex");
const GUARDIAN_ENCLAVE_PUBLIC_KEY_HEX: &str = "0903c02c12b5c86c55962ada6068910f42a6d659768b20ca62f3e561e2ce14e670a8bea4bbb37eddd125c6af3df6b2da35a0";
const GUARDIAN_ENCLAVE_CLOCK_MS: u64 = 1_797_643_600_000;
const WEATHER_ENCLAVE_CLOCK_MS: u64 = 1_747_071_568_899;
const PCR16_CLOCK_MS: u64 = 1_762_795_380_000;

#[test]
fn zklogin_guardian_creation_policy_and_singleton() {
    let (operator, operator_key) = deterministic_random_account_key();
    let (non_operator, non_operator_key) = get_key_pair_from_rng(&mut StdRng::seed_from_u64(1));
    let mut sim = setup_sim(&[operator, non_operator], PCR16_CLOCK_MS);
    for chain in [Chain::Mainnet, Chain::Testnet] {
        let config = ProtocolConfig::get_for_version(ProtocolVersion::new(148), chain);
        sim.epoch_state.set_protocol_config_for_testing(config);
        let effects = create_registry(&mut sim, &operator_key);
        assert_guardian_abort(&effects, "create", 6);
        assert!(effects.created().is_empty());
    }

    set_policy(&mut sim, operator, vec![]);
    let empty_pcrs = create_registry(&mut sim, &operator_key);
    assert_guardian_abort(&empty_pcrs, "create", 6);
    assert!(empty_pcrs.created().is_empty());

    set_policy(&mut sim, operator, vec![(0, vec![0; 48])]);
    let zero_pcrs = create_registry(&mut sim, &operator_key);
    assert_guardian_abort(&zero_pcrs, "operator_policy", 1);
    assert!(zero_pcrs.created().is_empty());

    // Creation is permissionless once a valid policy is configured, and strictly a singleton.
    set_policy(&mut sim, operator, vec![(0, vec![1; 48])]);
    let created = create_registry(&mut sim, &non_operator_key);
    created.status().unwrap();
    assert!(!created.created().is_empty());

    let duplicate = create_registry(&mut sim, &operator_key);
    assert_clever_abort(&duplicate, "derived_object", "claim", 0);
    assert!(duplicate.created().is_empty());
}

#[test]
fn zklogin_guardian_snapshot_version_tracks_inner_object() {
    let (operator, operator_key) = deterministic_random_account_key();
    let (attacker, attacker_key) = get_key_pair_from_rng(&mut StdRng::seed_from_u64(2));
    let (attestation, pcrs, public_key) = guardian_fixture();
    let (mut sim, registry) = setup_registry(
        &operator_key,
        &[operator, attacker],
        GUARDIAN_ENCLAVE_CLOCK_MS,
    );
    set_policy(&mut sim, operator, pcrs);

    let initial_snapshot =
        sui_types::zklogin_guardian::GuardianSnapshot::load(sim.store()).unwrap();
    let initial_wrapper_version = SimulatorStore::get_object(sim.store(), &registry.id())
        .unwrap()
        .version();
    assert_eq!(initial_snapshot.version, initial_wrapper_version);

    // An unauthorized transaction mutably referencing the shared wrapper advances the wrapper's
    // version on abort, but must not advance GuardianSnapshot.version.
    let aborted = call_guardian(
        &mut sim,
        &attacker_key,
        "register",
        registration_args(registry, &attestation, &public_key),
    );
    assert_guardian_abort(&aborted, "authorize_operator", 0);

    let after_abort_wrapper_version = SimulatorStore::get_object(sim.store(), &registry.id())
        .unwrap()
        .version();
    let after_abort_snapshot =
        sui_types::zklogin_guardian::GuardianSnapshot::load(sim.store()).unwrap();
    assert!(after_abort_wrapper_version > initial_wrapper_version);
    assert_eq!(after_abort_snapshot.version, initial_snapshot.version);

    // An authorized key update mutates the inner dynamic field and advances GuardianSnapshot.version.
    call_guardian(
        &mut sim,
        &operator_key,
        "register",
        registration_args(registry, &attestation, &public_key),
    )
    .status()
    .unwrap();
    let after_register_snapshot =
        sui_types::zklogin_guardian::GuardianSnapshot::load(sim.store()).unwrap();
    assert!(after_register_snapshot.version > after_abort_snapshot.version);
    assert_eq!(
        after_register_snapshot.active_enclave_public_keys,
        expected_keys(&[(0, &public_key)])
    );
}

#[test]
fn zklogin_guardian_register_and_remove() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, _, public_key) = guardian_fixture();
    let (mut sim, registry) = setup_registry(&key, &[operator], GUARDIAN_ENCLAVE_CLOCK_MS);
    // Keep the real default devnet PCR policy from ProtocolConfig untouched; only set operator.
    let devnet_pcrs = sim
        .epoch_state
        .protocol_config()
        .zklogin_guardian_policy()
        .expect("devnet protocol config must have a zklogin guardian policy")
        .approved_pcrs
        .clone();
    set_policy(&mut sim, operator, devnet_pcrs);

    let registered = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation, &public_key),
    );
    assert_guardian_event(&sim, &registered, "EnclaveKeyRegistered", 0, &public_key);
    assert_eq!(
        active_enclave_keys(&sim, registry),
        expected_keys(&[(0, &public_key)])
    );

    let removed = call_guardian(
        &mut sim,
        &key,
        "remove",
        removal_args(registry, &public_key),
    );
    assert_guardian_event(&sim, &removed, "EnclaveKeyRemoved", 0, &public_key);
    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));
}

#[test]
fn zklogin_guardian_rejects_invalid_attestations() {
    let (operator, key) = deterministic_random_account_key();
    let register = |sim: &mut Simulacrum<StdRng>, registry, document: &[u8], public_key: &[u8]| {
        let effects = call_guardian(
            sim,
            &key,
            "register",
            registration_args(registry, document, public_key),
        );
        assert_eq!(active_enclave_keys(sim, registry), expected_keys(&[]));
        effects
    };
    let assert_nitro_abort = |effects: TransactionEffects, code| {
        assert_move_abort(
            &effects,
            "nitro_attestation",
            "load_nitro_attestation_internal",
            code,
        );
    };

    let (mut attestation, pcrs, public_key) = guardian_fixture();
    let (mut sim, registry) = setup_registry(&key, &[operator], GUARDIAN_ENCLAVE_CLOCK_MS);
    set_policy(&mut sim, operator, pcrs);
    assert_nitro_abort(
        register(&mut sim, registry, b"not-cose-sign1", &public_key),
        1,
    );

    // The final byte of this COSE_Sign1 fixture belongs to the signature.
    *attestation.last_mut().unwrap() ^= 1;
    assert_nitro_abort(register(&mut sim, registry, &attestation, &public_key), 2);

    // The same document fails certificate verification before its validity window
    // and reaches the guardian's key hash check within the window.
    let (document, pcrs, raw_key) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let raw_key = raw_key.unwrap();
    let (mut sim, registry) = setup_registry(&key, &[operator], WEATHER_ENCLAVE_CLOCK_MS);
    set_policy(&mut sim, operator, pcrs.clone());
    assert_nitro_abort(register(&mut sim, registry, &document, &raw_key), 2);

    let (mut sim, registry) = setup_registry(&key, &[operator], PCR16_CLOCK_MS);
    set_policy(&mut sim, operator, pcrs);
    let mismatched = register(&mut sim, registry, &document, &raw_key);
    assert_guardian_abort(&mismatched, "register_document", 2);

    let attestation = Hex::decode(NITRO_ATTESTATION_NO_PUBLIC_KEY.trim()).unwrap();
    let (_, _, attested) = parse_nitro_attestation(&attestation, true, true, true, true).unwrap();
    assert!(attested.public_key.is_none());
    let pcrs: PcrMeasurements = attested
        .pcr_map
        .into_iter()
        .filter(|(_, value)| value.iter().any(|&byte| byte != 0))
        .collect();
    assert!(!pcrs.is_empty());
    let (mut sim, registry) = setup_registry(&key, &[operator], 1_731_627_987_382);
    set_policy(&mut sim, operator, pcrs);
    let missing = register(&mut sim, registry, &attestation, &public_key);
    assert_guardian_abort(&missing, "register_document", 2);
}

#[test]
fn zklogin_guardian_operator_rotation_and_disable() {
    let (old_operator, old_key) = deterministic_random_account_key();
    let (new_operator, new_key) = get_key_pair_from_rng(&mut StdRng::seed_from_u64(1));
    let (attestation, pcrs, public_key) = guardian_fixture();
    let (mut sim, registry) = setup_registry(
        &old_key,
        &[old_operator, new_operator],
        GUARDIAN_ENCLAVE_CLOCK_MS,
    );
    let register_args = registration_args(registry, &attestation, &public_key);
    let remove_args = removal_args(registry, &public_key);
    set_policy(&mut sim, old_operator, pcrs.clone());
    call_guardian(&mut sim, &old_key, "register", register_args.clone())
        .status()
        .unwrap();

    set_policy(&mut sim, new_operator, pcrs);
    let old_register = call_guardian(&mut sim, &old_key, "register", register_args.clone());
    assert_guardian_abort(&old_register, "authorize_operator", 0);
    let old_remove = call_guardian(&mut sim, &old_key, "remove", remove_args.clone());
    assert_guardian_abort(&old_remove, "authorize_operator", 0);

    let removed = call_guardian(&mut sim, &new_key, "remove", remove_args.clone());
    assert_guardian_event(&sim, &removed, "EnclaveKeyRemoved", 0, &public_key);
    let registered = call_guardian(&mut sim, &new_key, "register", register_args.clone());
    assert_guardian_event(&sim, &registered, "EnclaveKeyRegistered", 0, &public_key);

    // Clearing the policy disables both registration and removal while leaving the key untouched.
    clear_policy(&mut sim);
    let register_disabled = call_guardian(&mut sim, &new_key, "register", register_args);
    assert_guardian_abort(&register_disabled, "authorize_operator", 0);
    let remove_disabled = call_guardian(&mut sim, &new_key, "remove", remove_args);
    assert_guardian_abort(&remove_disabled, "authorize_operator", 0);
    assert_eq!(
        active_enclave_keys(&sim, registry),
        expected_keys(&[(0, &public_key)]),
    );
}

#[test]
fn zklogin_guardian_pcr_rotation_preserves_registered_keys_until_removed() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, mut old_pcrs, public_key) = guardian_fixture();
    let (_, alt_matching_pcrs, _) = load_attestation(GUARDIAN_ENCLAVE_ATTESTATION, [0, 1, 3]);
    let (_, unrelated_pcrs, _) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);

    let (mut sim, registry) = setup_registry(&key, &[operator], GUARDIAN_ENCLAVE_CLOCK_MS);
    let register_args = registration_args(registry, &attestation, &public_key);
    set_policy(&mut sim, operator, old_pcrs.clone());
    let registered = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_event(&sim, &registered, "EnclaveKeyRegistered", 0, &public_key);

    // A mismatch in one measurement must reject registration even when the other two match.
    old_pcrs.last_mut().unwrap().1[0] ^= 1;
    set_policy(&mut sim, operator, old_pcrs.clone());
    let partial_match = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_abort(&partial_match, "register_document", 1);

    // An all-zero approved PCR must abort in the native policy check.
    old_pcrs[0].1 = vec![0; 48];
    set_policy(&mut sim, operator, old_pcrs);
    let zero_pcr = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_abort(&zero_pcr, "operator_policy", 1);

    // An empty approved PCR policy must reject registration with EUnexpectedPcrs (1).
    set_policy(&mut sim, operator, vec![]);
    let empty_policy = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_abort(&empty_policy, "register_document", 1);

    // Rotating to a different PCR policy rejects re-registration but keeps the existing key active.
    set_policy(&mut sim, operator, unrelated_pcrs);
    let stale = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_abort(&stale, "register_document", 1);
    assert_eq!(
        active_enclave_keys(&sim, registry),
        expected_keys(&[(0, &public_key)]),
    );

    // The operator can still remove the key under the rotated PCR policy.
    let removed = call_guardian(
        &mut sim,
        &key,
        "remove",
        removal_args(registry, &public_key),
    );
    assert_guardian_event(&sim, &removed, "EnclaveKeyRemoved", 0, &public_key);
    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));

    // Rotating to another matching PCR policy allows registering again.
    set_policy(&mut sim, operator, alt_matching_pcrs);
    let restored = call_guardian(&mut sim, &key, "register", register_args);
    assert_guardian_event(&sim, &restored, "EnclaveKeyRegistered", 0, &public_key);
    assert_eq!(
        active_enclave_keys(&sim, registry),
        expected_keys(&[(0, &public_key)]),
    );
}

fn guardian_fixture() -> (Vec<u8>, PcrMeasurements, Vec<u8>) {
    let (attestation, pcrs, _) = load_attestation(GUARDIAN_ENCLAVE_ATTESTATION, [0, 1, 2]);
    let public_key = Hex::decode(GUARDIAN_ENCLAVE_PUBLIC_KEY_HEX).unwrap();
    (attestation, pcrs, public_key)
}

fn load_attestation(
    fixture: &str,
    indices: [u8; 3],
) -> (Vec<u8>, PcrMeasurements, Option<Vec<u8>>) {
    let attestation = Hex::decode(fixture.trim()).unwrap();
    let (_, _, attested) = parse_nitro_attestation(&attestation, true, true, true, true).unwrap();
    let pcrs = indices
        .into_iter()
        .map(|index| (index, attested.pcr_map.get(&index).unwrap().clone()))
        .collect();
    (attestation, pcrs, attested.public_key)
}

fn setup_registry(
    key: &AccountKeyPair,
    accounts: &[SuiAddress],
    timestamp_ms: u64,
) -> (Simulacrum<StdRng>, ObjectArg) {
    let mut sim = setup_sim(accounts, timestamp_ms);
    assert!(matches!(
        GuardianSnapshot::load(sim.store()).unwrap_err().as_inner(),
        sui_types::error::SuiErrorKind::InvalidSignature { .. }
    ));
    let created = create_registry(&mut sim, key);
    created.status().unwrap();
    let (id, initial_shared_version) = created
        .created()
        .into_iter()
        .find_map(|((id, _, _), owner)| match owner {
            Owner::Shared {
                initial_shared_version,
            } => Some((id, initial_shared_version)),
            _ => None,
        })
        .expect("the guardian registry is shared");
    let registry = ObjectArg::SharedObject {
        id,
        initial_shared_version,
        mutability: SharedObjectMutability::Mutable,
    };
    (sim, registry)
}

fn setup_sim(accounts: &[SuiAddress], timestamp_ms: u64) -> Simulacrum<StdRng> {
    Simulacrum::new_with_protocol_version_and_accounts(
        StdRng::seed_from_u64(0),
        timestamp_ms,
        ProtocolVersion::MAX,
        accounts
            .iter()
            .map(|&address| AccountConfig {
                address: Some(address),
                gas_amounts: vec![100_000_000_000],
            })
            .collect(),
    )
}

fn create_registry(sim: &mut Simulacrum<StdRng>, key: &AccountKeyPair) -> TransactionEffects {
    call(
        sim,
        key,
        SUI_SYSTEM_PACKAGE_ID,
        "sui_system",
        "create_zklogin_guardian_state",
        vec![CallArg::SUI_SYSTEM_MUT],
    )
}

fn registration_args(registry: ObjectArg, attestation: &[u8], public_key: &[u8]) -> Vec<CallArg> {
    vec![
        CallArg::Object(registry),
        CallArg::Pure(bcs::to_bytes(attestation).unwrap()),
        CallArg::Pure(bcs::to_bytes(public_key).unwrap()),
    ]
}

fn removal_args(registry: ObjectArg, public_key: &[u8]) -> Vec<CallArg> {
    vec![
        CallArg::Object(registry),
        CallArg::Pure(bcs::to_bytes(public_key).unwrap()),
    ]
}

fn expected_keys(occupied: &[(usize, &[u8])]) -> Vec<Option<Vec<u8>>> {
    let mut slots = vec![None; 128];
    for &(index, key) in occupied {
        slots[index] = Some(key.to_vec());
    }
    slots
}

fn active_enclave_keys(sim: &Simulacrum<StdRng>, registry: ObjectArg) -> Vec<Option<Vec<u8>>> {
    assert_eq!(registry.id(), guardian_object_id());
    let snapshot = GuardianSnapshot::load(sim.store()).unwrap();
    let inner = get_dynamic_field_object_from_store(sim.store(), registry.id(), &1u64).unwrap();
    assert_eq!(snapshot.version, inner.version());
    snapshot.active_enclave_public_keys
}

fn set_policy(sim: &mut Simulacrum<StdRng>, operator: SuiAddress, approved_pcrs: PcrMeasurements) {
    let mut config = sim.protocol_config().clone();
    config.set_zklogin_guardian_policy_for_testing(ZkLoginGuardianPolicy {
        operator: operator.into(),
        approved_pcrs,
    });
    sim.epoch_state.set_protocol_config_for_testing(config);
}

fn clear_policy(sim: &mut Simulacrum<StdRng>) {
    let mut config = sim.protocol_config().clone();
    config.clear_zklogin_guardian_policy_for_testing();
    sim.epoch_state.set_protocol_config_for_testing(config);
}

fn assert_guardian_event(
    sim: &Simulacrum<StdRng>,
    effects: &TransactionEffects,
    event_name: &str,
    key_index: u8,
    public_key: &[u8],
) {
    effects.status().unwrap();
    let events = sim
        .store()
        .get_transaction_events(effects.transaction_digest())
        .unwrap();
    let [event] = events.data.as_slice() else {
        panic!("expected one guardian event");
    };
    assert_eq!(event.package_id, SUI_FRAMEWORK_PACKAGE_ID);
    assert_eq!(event.type_.module.as_str(), "zklogin_guardian");
    assert_eq!(event.type_.name.as_str(), event_name);
    assert_eq!(
        event.contents,
        bcs::to_bytes(&(key_index, public_key)).unwrap()
    );
}

fn call_guardian(
    sim: &mut Simulacrum<StdRng>,
    key: &AccountKeyPair,
    function: &str,
    args: Vec<CallArg>,
) -> TransactionEffects {
    call(
        sim,
        key,
        SUI_FRAMEWORK_PACKAGE_ID,
        "zklogin_guardian",
        function,
        args,
    )
}

fn call(
    sim: &mut Simulacrum<StdRng>,
    key: &AccountKeyPair,
    package: ObjectID,
    module: &str,
    function: &str,
    args: Vec<CallArg>,
) -> TransactionEffects {
    let sender = SuiAddress::from(key.public());
    let mut builder = ProgrammableTransactionBuilder::new();
    builder
        .move_call(
            package,
            Identifier::new(module).unwrap(),
            Identifier::new(function).unwrap(),
            vec![],
            args,
        )
        .unwrap();
    let gas = sim
        .store()
        .owned_objects(sender)
        .next()
        .unwrap()
        .compute_object_reference();
    let data = TransactionData::new_programmable(
        sender,
        vec![gas],
        builder.finish(),
        5_000_000_000,
        sim.reference_gas_price(),
    );
    sim.execute_transaction(Transaction::from_data_and_signer(data, vec![key]))
        .unwrap()
        .0
}

fn assert_guardian_abort(effects: &TransactionEffects, function: &str, code: u64) {
    if function == "operator_policy" {
        assert_move_abort(effects, "zklogin_guardian", function, code);
    } else {
        assert_clever_abort(effects, "zklogin_guardian", function, code as u8);
    }
}

fn assert_clever_abort(effects: &TransactionEffects, module: &str, function: &str, code: u8) {
    assert!(effects.events_digest().is_none());
    let (error, _) = effects.status().clone().unwrap_err();
    let ExecutionErrorKind::MoveAbort(location, actual_code) = error else {
        panic!("expected {module} Move abort, got {error:?}");
    };
    assert_eq!(location.module.name().as_str(), module);
    assert_eq!(location.function_name.as_deref(), Some(function));
    assert_eq!(
        ErrorBitset::from_u64(actual_code).and_then(|bitset| bitset.error_code()),
        Some(code),
    );
}

fn assert_move_abort(effects: &TransactionEffects, module: &str, function: &str, code: u64) {
    assert!(effects.events_digest().is_none());
    let (error, _) = effects.status().clone().unwrap_err();
    let ExecutionErrorKind::MoveAbort(location, actual_code) = error else {
        panic!("expected {module} Move abort, got {error:?}");
    };
    assert_eq!(location.module.name().as_str(), module);
    assert_eq!(location.function_name.as_deref(), Some(function));
    assert_eq!(actual_code, code);
}
