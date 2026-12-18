// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::traits::KeyPair;
use move_command_line_common::error_bitset::ErrorBitset;
use move_core_types::identifier::Identifier;
use rand::{SeedableRng, rngs::StdRng};
use sui_protocol_config::{Chain, ZkLoginGuardianPolicy};
use sui_types::crypto::{deterministic_random_account_key, get_key_pair_from_rng};
use sui_types::execution_status::ExecutionErrorKind;
use sui_types::nitro_attestation::parse_nitro_attestation;
use sui_types::transaction::{CallArg, ObjectArg, SharedObjectMutability};
use sui_types::{SUI_FRAMEWORK_PACKAGE_ID, SUI_SYSTEM_PACKAGE_ID};

use super::*;

type PcrMeasurements = Vec<(u8, Vec<u8>)>;

const NITRO_ATTESTATION_NO_PUBLIC_KEY: &str =
    include_str!("../../sui-types/src/unit_tests/nitro_attestation_no_public_key.hex");
const NITRO_ATTESTATION_PCR16: &str =
    include_str!("../../sui-types/src/unit_tests/nitro_attestation_pcr16.hex");
const GUARDIAN_ENCLAVE_ATTESTATION: &str = include_str!("zklogin_guardian_enclave_attestation.hex");
const GUARDIAN_ENCLAVE_PUBLIC_KEY_HEX: &str = "09036f499f2a4c491dd30922d612c264e6ab775e206b66403e54e19e3818b3ff3f250fcd1d4865be8a1d0c2553dfe20a80af";
const GUARDIAN_ENCLAVE_CLOCK_MS: u64 = 1_797_636_464_414;
const WEATHER_ENCLAVE_CLOCK_MS: u64 = 1_747_071_568_899;
const PCR16_CLOCK_MS: u64 = 1_762_795_380_000;

#[test]
fn zklogin_guardian_creation_requires_a_network_policy() {
    let (sender, key) = deterministic_random_account_key();
    let mut sim = setup_sim(&[sender], PCR16_CLOCK_MS);
    for chain in [Chain::Mainnet, Chain::Testnet] {
        let config = ProtocolConfig::get_for_version(ProtocolVersion::new(148), chain);
        sim.epoch_state.set_protocol_config_for_testing(config);
        let effects = create_registry(&mut sim, &key);
        assert_guardian_abort(&effects, "create", 6);
        assert!(effects.created().is_empty());
    }

    set_policy(&mut sim, sender, vec![]);
    let empty_pcrs = create_registry(&mut sim, &key);
    assert_guardian_abort(&empty_pcrs, "create", 6);
    assert!(empty_pcrs.created().is_empty());

    set_policy(&mut sim, sender, vec![(0, vec![0; 48])]);
    let zero_pcrs = create_registry(&mut sim, &key);
    assert_guardian_abort(&zero_pcrs, "operator_policy", 1);
    assert!(zero_pcrs.created().is_empty());
}

#[test]
fn zklogin_guardian_rejects_all_zero_pcrs() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, mut pcrs, _) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let (mut sim, registry) = setup_registry(&key, &[operator], PCR16_CLOCK_MS);
    pcrs[0].1 = vec![0; 48];
    set_policy(&mut sim, operator, pcrs);

    let rejected = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation, b"key"),
    );
    assert_guardian_abort(&rejected, "operator_policy", 1);
    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));
}

#[test]
fn zklogin_guardian_rejects_mismatched_pcrs() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, mut pcrs, _) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let (mut sim, registry) = setup_registry(&key, &[operator], PCR16_CLOCK_MS);

    // Flip one bit in a single approved PCR: partial match must abort with EUnexpectedPcrs (1).
    pcrs.last_mut().unwrap().1[0] ^= 1;
    set_policy(&mut sim, operator, pcrs);
    let partial_match = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation, b"key"),
    );
    assert_guardian_abort(&partial_match, "register_document", 1);

    // Empty approved PCR policy must also abort with EUnexpectedPcrs (1).
    set_policy(&mut sim, operator, vec![]);
    let empty_policy = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation, b"key"),
    );
    assert_guardian_abort(&empty_policy, "register_document", 1);
    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));
}

#[test]
fn zklogin_guardian_register_and_remove() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, pcrs, _) = load_attestation(GUARDIAN_ENCLAVE_ATTESTATION, [0, 1, 2]);
    let public_key = Hex::decode(GUARDIAN_ENCLAVE_PUBLIC_KEY_HEX).unwrap();
    let (mut sim, registry) = setup_registry(&key, &[operator], GUARDIAN_ENCLAVE_CLOCK_MS);
    set_policy(&mut sim, operator, pcrs);
    let remove_args = removal_args(registry, &public_key);
    let missing = call_guardian(&mut sim, &key, "remove", remove_args.clone());
    assert_guardian_abort(&missing, "remove", 4);

    let args = registration_args(registry, &attestation, &public_key);
    let registered = call_guardian(&mut sim, &key, "register", args.clone());
    assert_guardian_event(&sim, &registered, "EnclaveKeyRegistered", 0, &public_key);
    let duplicate = call_guardian(&mut sim, &key, "register", args.clone());
    assert_guardian_abort(&duplicate, "insert_key", 3);

    let removed = call_guardian(&mut sim, &key, "remove", remove_args.clone());
    assert_guardian_event(&sim, &removed, "EnclaveKeyRemoved", 0, &public_key);
    let removed = call_guardian(&mut sim, &key, "remove", remove_args);
    assert_guardian_abort(&removed, "remove", 4);
    call_guardian(&mut sim, &key, "register", args)
        .status()
        .unwrap();
    assert_eq!(
        active_enclave_keys(&sim, registry),
        expected_keys(&[(0, &public_key)])
    );
}

#[test]
fn zklogin_guardian_disabled_policy_rejects_register_and_remove() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, pcrs, public_key) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let public_key = public_key.unwrap();
    let (mut sim, registry) = setup_registry(&key, &[operator], PCR16_CLOCK_MS);
    let register_args = registration_args(registry, &attestation, &public_key);
    let remove_args = removal_args(registry, &public_key);
    set_policy(&mut sim, operator, pcrs);
    let missing = call_guardian(&mut sim, &key, "remove", remove_args.clone());
    assert_guardian_abort(&missing, "remove", 4);

    clear_policy(&mut sim);
    let register_disabled = call_guardian(&mut sim, &key, "register", register_args);
    assert_guardian_abort(&register_disabled, "authorize_operator", 0);
    let remove_disabled = call_guardian(&mut sim, &key, "remove", remove_args);
    assert_guardian_abort(&remove_disabled, "authorize_operator", 0);
    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));
}

#[test]
fn zklogin_guardian_rejects_invalid_and_expired_attestations() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, pcrs, _) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let (mut sim, registry) = setup_registry(&key, &[operator], WEATHER_ENCLAVE_CLOCK_MS);
    set_policy(&mut sim, operator, pcrs);

    let malformed = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, b"not-cose-sign1", b"key"),
    );
    assert_move_abort(
        &malformed,
        "nitro_attestation",
        "load_nitro_attestation_internal",
        1,
    );

    let wrong_clock = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation, b"key"),
    );
    assert_move_abort(
        &wrong_clock,
        "nitro_attestation",
        "load_nitro_attestation_internal",
        2,
    );
    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));
}

#[test]
fn zklogin_guardian_operator_rotation() {
    let (old_operator, old_key) = deterministic_random_account_key();
    let (new_operator, new_key) = get_key_pair_from_rng(&mut StdRng::seed_from_u64(1));
    let (attestation, pcrs, _) = load_attestation(GUARDIAN_ENCLAVE_ATTESTATION, [0, 1, 2]);
    let public_key = Hex::decode(GUARDIAN_ENCLAVE_PUBLIC_KEY_HEX).unwrap();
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

    let removed = call_guardian(&mut sim, &new_key, "remove", remove_args);
    assert_guardian_event(&sim, &removed, "EnclaveKeyRemoved", 0, &public_key);
    let registered = call_guardian(&mut sim, &new_key, "register", register_args);
    assert_guardian_event(&sim, &registered, "EnclaveKeyRegistered", 0, &public_key);
}

#[test]
fn zklogin_guardian_requires_attested_public_key() {
    let (operator, key) = deterministic_random_account_key();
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
    let rejected = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation, b"key"),
    );
    assert_guardian_abort(&rejected, "register_document", 2);

    // Passing a public key whose blake2b256 hash does not match the attested hash must also abort.
    let (pcr16_attestation, pcr16_pcrs, pcr16_key) =
        load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let (mut sim2, registry2) = setup_registry(&key, &[operator], PCR16_CLOCK_MS);
    set_policy(&mut sim2, operator, pcr16_pcrs);
    let mismatched = call_guardian(
        &mut sim2,
        &key,
        "register",
        registration_args(registry2, &pcr16_attestation, &pcr16_key.unwrap()),
    );
    assert_guardian_abort(&mismatched, "register_document", 2);

    assert_eq!(active_enclave_keys(&sim, registry), expected_keys(&[]));
    assert_eq!(active_enclave_keys(&sim2, registry2), expected_keys(&[]));
}

#[test]
fn zklogin_guardian_pcr_rotation_preserves_registered_keys_until_removed() {
    let (operator, key) = deterministic_random_account_key();
    let (attestation, mut old_pcrs, _) = load_attestation(GUARDIAN_ENCLAVE_ATTESTATION, [0, 1, 2]);
    let (_, alt_matching_pcrs, _) = load_attestation(GUARDIAN_ENCLAVE_ATTESTATION, [0, 1, 3]);
    let (_, unrelated_pcrs, _) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let public_key = Hex::decode(GUARDIAN_ENCLAVE_PUBLIC_KEY_HEX).unwrap();

    let (mut sim, registry) = setup_registry(&key, &[operator], GUARDIAN_ENCLAVE_CLOCK_MS);
    let register_args = registration_args(registry, &attestation, &public_key);
    set_policy(&mut sim, operator, old_pcrs.clone());
    let registered = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_event(&sim, &registered, "EnclaveKeyRegistered", 0, &public_key);

    // A mismatch in one measurement must reject registration even when the other two match.
    old_pcrs.last_mut().unwrap().1[0] ^= 1;
    set_policy(&mut sim, operator, old_pcrs);
    let partial_match = call_guardian(&mut sim, &key, "register", register_args.clone());
    assert_guardian_abort(&partial_match, "register_document", 1);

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
    let state = SimulatorStore::get_object(sim.store(), &registry.id()).unwrap();
    let (id, version): (ObjectID, u64) =
        bcs::from_bytes(state.data.try_as_move().unwrap().contents()).unwrap();
    assert_eq!(version, 1);
    sui_types::dynamic_field::get_dynamic_field_from_store(sim.store(), id, &version).unwrap()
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
        return;
    }
    let (error, _) = effects.status().clone().unwrap_err();
    let ExecutionErrorKind::MoveAbort(location, actual_code) = error else {
        panic!("expected zklogin_guardian Move abort, got {error:?}");
    };
    assert_eq!(location.module.name().as_str(), "zklogin_guardian");
    assert_eq!(location.function_name.as_deref(), Some(function));
    assert_eq!(
        ErrorBitset::from_u64(actual_code).and_then(|bitset| bitset.error_code()),
        Some(code as u8),
    );
}

fn assert_move_abort(effects: &TransactionEffects, module: &str, function: &str, code: u64) {
    let (error, _) = effects.status().clone().unwrap_err();
    let ExecutionErrorKind::MoveAbort(location, actual_code) = error else {
        panic!("expected {module} Move abort, got {error:?}");
    };
    assert_eq!(location.module.name().as_str(), module);
    assert_eq!(location.function_name.as_deref(), Some(function));
    assert_eq!(actual_code, code);
}
