// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::traits::KeyPair;
use move_core_types::identifier::Identifier;
use rand::{SeedableRng, rngs::StdRng};
use sui_protocol_config::ZkLoginGuardianPolicy;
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
// This signed document comes from the framework's Nitro attestation test.
const WEATHER_ENCLAVE_ATTESTATION: &str = include_str!("weather_enclave_attestation.hex");
const WEATHER_ENCLAVE_CLOCK_MS: u64 = 1_747_071_568_899;
const PCR16_CLOCK_MS: u64 = 1_762_795_380_000;

#[test]
fn zklogin_guardian_register_and_remove() {
    let (operator, key) = deterministic_random_account_key();
    let (mut sim, pcrs, register_args, remove_args) = setup(&key, &[operator]);

    set_policy(&mut sim, operator, pcrs);
    call_guardian(&mut sim, &key, "register", register_args.clone())
        .status()
        .unwrap();
    let duplicate = call_guardian(&mut sim, &key, "register", register_args);
    assert_guardian_abort(&duplicate, "register", 3);

    call_guardian(&mut sim, &key, "remove", remove_args.clone())
        .status()
        .unwrap();
    let removed = call_guardian(&mut sim, &key, "remove", remove_args);
    assert_guardian_abort(&removed, "remove", 4);
}

#[test]
fn zklogin_guardian_operator_rotation() {
    let (old_operator, old_key) = deterministic_random_account_key();
    let (new_operator, new_key) = get_key_pair_from_rng(&mut StdRng::seed_from_u64(1));
    let (mut sim, pcrs, register_args, remove_args) =
        setup(&old_key, &[old_operator, new_operator]);

    set_policy(&mut sim, old_operator, pcrs.clone());
    call_guardian(&mut sim, &old_key, "register", register_args.clone())
        .status()
        .unwrap();

    set_policy(&mut sim, new_operator, pcrs);
    let old_register = call_guardian(&mut sim, &old_key, "register", register_args.clone());
    assert_guardian_abort(&old_register, "register", 0);
    let old_remove = call_guardian(&mut sim, &old_key, "remove", remove_args.clone());
    assert_guardian_abort(&old_remove, "remove", 0);

    // The replacement passes operator authorization and finds the existing key.
    let new_register = call_guardian(&mut sim, &new_key, "register", register_args);
    assert_guardian_abort(&new_register, "register", 3);
    call_guardian(&mut sim, &new_key, "remove", remove_args)
        .status()
        .unwrap();
}

#[test]
fn zklogin_guardian_requires_attested_public_key() {
    let (operator, key) = deterministic_random_account_key();
    let attestation = Hex::decode(NITRO_ATTESTATION_NO_PUBLIC_KEY).unwrap();
    let (_, _, attested) = parse_nitro_attestation(&attestation, true, true, true, true).unwrap();
    assert!(attested.public_key.is_none());
    let pcrs = [0, 1, 2]
        .into_iter()
        .map(|index| (index, attested.pcr_map.get(&index).unwrap().clone()))
        .collect();
    let (mut sim, registry) = setup_registry(&key, &[operator], 1_731_627_987_382);
    set_policy(&mut sim, operator, pcrs);
    let rejected = call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &attestation),
    );
    assert_guardian_abort(&rejected, "register", 2);

    assert!(active_enclave_keys(&sim, registry).is_empty());
}

#[test]
fn zklogin_guardian_pcr_rotation_preserves_registered_keys_until_removed() {
    let (operator, key) = deterministic_random_account_key();
    let (old_attestation, mut old_pcrs, old_key) =
        load_attestation(WEATHER_ENCLAVE_ATTESTATION, [0, 1, 2]);
    let (new_attestation, new_pcrs, new_key) =
        load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    assert_ne!(old_key, new_key);

    let (mut sim, registry) = setup_registry(&key, &[operator], WEATHER_ENCLAVE_CLOCK_MS);
    let old_register_args = registration_args(registry, &old_attestation);
    set_policy(&mut sim, operator, old_pcrs.clone());
    call_guardian(&mut sim, &key, "register", old_register_args.clone())
        .status()
        .unwrap();

    // A mismatch in one measurement must reject registration even when the other two match.
    old_pcrs.last_mut().unwrap().1[0] ^= 1;
    set_policy(&mut sim, operator, old_pcrs);
    let partial_match = call_guardian(&mut sim, &key, "register", old_register_args.clone());
    assert_guardian_abort(&partial_match, "register", 1);

    set_policy(&mut sim, operator, new_pcrs);
    let stale = call_guardian(&mut sim, &key, "register", old_register_args);
    assert_guardian_abort(&stale, "register", 1);

    // The replacement document's signing certificate is valid at a later time.
    sim.advance_clock(Duration::from_millis(
        PCR16_CLOCK_MS - WEATHER_ENCLAVE_CLOCK_MS,
    ))
    .status()
    .unwrap();
    call_guardian(
        &mut sim,
        &key,
        "register",
        registration_args(registry, &new_attestation),
    )
    .status()
    .unwrap();
    assert_eq!(
        active_enclave_keys(&sim, registry),
        vec![old_key.clone(), new_key.clone()],
    );

    call_guardian(&mut sim, &key, "remove", removal_args(registry, &old_key))
        .status()
        .unwrap();
    assert_eq!(active_enclave_keys(&sim, registry), vec![new_key]);
}

fn setup(
    key: &AccountKeyPair,
    accounts: &[SuiAddress],
) -> (
    Simulacrum<StdRng>,
    PcrMeasurements,
    Vec<CallArg>,
    Vec<CallArg>,
) {
    let (attestation, pcrs, public_key) = load_attestation(NITRO_ATTESTATION_PCR16, [0, 1, 16]);
    let (sim, registry) = setup_registry(key, accounts, PCR16_CLOCK_MS);
    let register_args = registration_args(registry, &attestation);
    let remove_args = removal_args(registry, &public_key);
    (sim, pcrs, register_args, remove_args)
}

fn load_attestation(fixture: &str, indices: [u8; 3]) -> (Vec<u8>, PcrMeasurements, Vec<u8>) {
    let attestation = Hex::decode(fixture.trim()).unwrap();
    let (_, _, attested) = parse_nitro_attestation(&attestation, true, true, true, true).unwrap();
    let public_key = attested.public_key.unwrap();
    let pcrs = indices
        .into_iter()
        .map(|index| (index, attested.pcr_map.get(&index).unwrap().clone()))
        .collect();
    (attestation, pcrs, public_key)
}

fn setup_registry(
    key: &AccountKeyPair,
    accounts: &[SuiAddress],
    timestamp_ms: u64,
) -> (Simulacrum<StdRng>, ObjectArg) {
    let mut sim = Simulacrum::new_with_protocol_version_and_accounts(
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
    );

    let created = call(
        &mut sim,
        key,
        SUI_SYSTEM_PACKAGE_ID,
        "sui_system",
        "create_zklogin_guardian_state",
        vec![CallArg::SUI_SYSTEM_MUT],
    );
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

fn registration_args(registry: ObjectArg, attestation: &[u8]) -> Vec<CallArg> {
    vec![
        CallArg::Object(registry),
        CallArg::Pure(bcs::to_bytes(attestation).unwrap()),
        CallArg::CLOCK_IMM,
    ]
}

fn removal_args(registry: ObjectArg, public_key: &[u8]) -> Vec<CallArg> {
    vec![
        CallArg::Object(registry),
        CallArg::Pure(bcs::to_bytes(public_key).unwrap()),
    ]
}

fn active_enclave_keys(sim: &Simulacrum<StdRng>, registry: ObjectArg) -> Vec<Vec<u8>> {
    let state = SimulatorStore::get_object(sim.store(), &registry.id()).unwrap();
    let (_, active_keys): (ObjectID, Vec<Vec<u8>>) =
        bcs::from_bytes(state.data.try_as_move().unwrap().contents()).unwrap();
    active_keys
}

fn set_policy(sim: &mut Simulacrum<StdRng>, operator: SuiAddress, approved_pcrs: PcrMeasurements) {
    let mut config = sim.protocol_config().clone();
    config.set_zklogin_guardian_policy_for_testing(ZkLoginGuardianPolicy {
        operators: vec![operator.into()],
        approved_pcrs,
        threshold: 1,
    });
    sim.epoch_state = EpochState::new_with_protocol_config(
        sim.system_state(),
        config,
        sim.epoch_state.chain_identifier(),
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
    let (error, _) = effects.status().clone().unwrap_err();
    let ExecutionErrorKind::MoveAbort(location, actual_code) = error else {
        panic!("expected guardian Move abort, got {error:?}");
    };
    assert_eq!(location.module.name().as_str(), "zklogin_guardian");
    assert_eq!(location.function_name.as_deref(), Some(function));
    assert_eq!(actual_code, code);
}
