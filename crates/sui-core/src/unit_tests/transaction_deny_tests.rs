// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::authority::auth_unit_test_utils::{
    publish_package_on_single_authority, upgrade_package_on_single_authority,
};
use crate::authority::authority_test_utils::dev_inspect_for_testing;
use crate::authority::test_authority_builder::TestAuthorityBuilder;
use crate::authority::{AuthorityState, ExecutionEnv};
use crate::test_utils::make_transfer_sui_transaction;
use fastcrypto::ed25519::Ed25519KeyPair;
use fastcrypto::traits::KeyPair;
use move_core_types::ident_str;
use shared_crypto::intent::{Intent, IntentMessage};
use std::path::PathBuf;
use std::sync::Arc;
use sui_config::certificate_deny_config::CertificateDenyConfigBuilder;
use sui_config::transaction_deny_config::{TransactionDenyConfig, TransactionDenyConfigBuilder};
use sui_macros::sim_test;
use sui_swarm_config::genesis_config::{AccountConfig, DEFAULT_GAS_AMOUNT};
use sui_swarm_config::network_config::NetworkConfig;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::base_types::{ObjectID, ObjectRef, SuiAddress};
use sui_types::crypto::{Signature, SignatureScheme, SuiKeyPair, get_key_pair};
use sui_types::effects::TransactionEffectsAPI;
use sui_types::error::{SuiErrorKind, SuiResult, UserInputError};
use sui_types::executable_transaction::VerifiedExecutableTransaction;
use sui_types::execution_status::{ExecutionErrorKind, ExecutionFailure, ExecutionStatus};
use sui_types::multisig::{MultiSig, MultiSigPublicKey};
use sui_types::object::{Object, Owner};
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
use sui_types::transaction::{
    CallArg, GasData, ProgrammableTransaction, TEST_ONLY_GAS_UNIT_FOR_TRANSFER, Transaction,
    TransactionData, TransactionDataAPI, TransactionDataV1, TransactionExpiration, TransactionKind,
    VerifiedTransaction,
};
use sui_types::transaction_executor::TransactionChecks;
use sui_types::utils::get_zklogin_user_address;
use sui_types::utils::{
    keys, make_zklogin_tx, to_sender_signed_transaction,
    to_sender_signed_transaction_with_multi_signers,
};

const ACCOUNT_NUM: usize = 5;
const GAS_OBJECT_COUNT: usize = 15;

async fn setup_test(deny_config: TransactionDenyConfig) -> (NetworkConfig, Arc<AuthorityState>) {
    let network_config =
        sui_swarm_config::network_config_builder::ConfigBuilder::new_with_temp_dir()
            .with_accounts(vec![
                AccountConfig {
                    address: None,
                    gas_amounts: vec![DEFAULT_GAS_AMOUNT; GAS_OBJECT_COUNT],
                };
                ACCOUNT_NUM
            ])
            .build();
    let state = TestAuthorityBuilder::new()
        .with_transaction_deny_config(deny_config)
        .with_network_config(&network_config, 0)
        .build()
        .await;
    (network_config, state)
}

async fn reload_state_with_new_deny_config(
    network_config: &NetworkConfig,
    state: Arc<AuthorityState>,
    config: TransactionDenyConfig,
) -> Arc<AuthorityState> {
    TestAuthorityBuilder::new()
        .with_transaction_deny_config(config)
        .with_network_config(network_config, 0)
        .with_store(state.database_for_testing().clone())
        .build()
        .await
}

type Account = (SuiAddress, Ed25519KeyPair, Vec<ObjectRef>);

/// Collect each account's gas coins from the genesis objects. Callers use this
/// on a freshly built state, before any transaction has touched the coins.
fn get_accounts_and_coins(network_config: &NetworkConfig) -> Vec<Account> {
    let accounts: Vec<_> = network_config
        .account_keys
        .iter()
        .map(|account| {
            let address: SuiAddress = account.public().into();
            let objects: Vec<_> = network_config
                .genesis
                .objects()
                .iter()
                .filter(|o| o.is_gas_coin() && o.owner == Owner::AddressOwner(address))
                .map(|o| o.compute_object_reference())
                .collect();
            assert_eq!(objects.len(), GAS_OBJECT_COUNT);
            (address, account.copy(), objects)
        })
        .collect();
    assert_eq!(accounts.len(), ACCOUNT_NUM);
    accounts
}

fn process_zklogin_tx(tx: Transaction, state: &Arc<AuthorityState>) -> SuiResult<()> {
    let epoch_store = state.epoch_store_for_testing();
    let verified_tx = VerifiedTransaction::new_from_verified(tx);
    state.handle_vote_transaction(&epoch_store, verified_tx)
}

fn transfer_with_account(
    sender_account: &Account,
    sponsor_account: &Account,
    state: &Arc<AuthorityState>,
) -> SuiResult<()> {
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_transfer_sui_allow_sponsor(
        sender_account.0,
        sender_account.0,
        None,
        sponsor_account.2[0],
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
        sponsor_account.0,
    );
    let tx = if sender_account.0 == sponsor_account.0 {
        to_sender_signed_transaction(data, &sender_account.1)
    } else {
        to_sender_signed_transaction_with_multi_signers(
            data,
            vec![&sender_account.1, &sponsor_account.1],
        )
    };
    let epoch_store = state.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    state.handle_vote_transaction(&epoch_store, tx)
}

fn handle_move_call_transaction(
    state: &Arc<AuthorityState>,
    package: ObjectID,
    module_name: &'static str,
    function_name: &'static str,
    args: Vec<CallArg>,
    account: &Account,
    gas_payment_index: usize,
) -> SuiResult<()> {
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_move_call(
        account.0,
        package,
        ident_str!(module_name).to_owned(),
        ident_str!(function_name).to_owned(),
        vec![],
        account.2[gas_payment_index],
        args,
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
    )
    .unwrap();
    let epoch_store = state.epoch_store_for_testing();
    let tx = to_sender_signed_transaction(data, &account.1);
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    state.handle_vote_transaction(&epoch_store, tx)
}

fn assert_denied<T: std::fmt::Debug>(result: &SuiResult<T>) {
    assert!(matches!(
        result.as_ref().unwrap_err().as_inner(),
        SuiErrorKind::UserInputError {
            error: UserInputError::TransactionDenied { .. }
        }
    ));
}

#[sim_test]
async fn test_user_transaction_disabled() {
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .disable_user_transaction()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    assert_denied(&transfer_with_account(&accounts[0], &accounts[0], &state));
}

fn submit_gasless_with_account(
    sender_account: &Account,
    state: &Arc<AuthorityState>,
) -> SuiResult<()> {
    let data = TransactionData::V1(TransactionDataV1 {
        kind: TransactionKind::ProgrammableTransaction(ProgrammableTransaction {
            inputs: vec![],
            commands: vec![],
        }),
        sender: sender_account.0,
        gas_data: GasData {
            payment: vec![],
            owner: sender_account.0,
            price: 0,
            budget: 0,
        },
        expiration: TransactionExpiration::None,
    });
    let tx = to_sender_signed_transaction(data, &sender_account.1);
    let epoch_store = state.epoch_store_for_testing();
    let verified_tx = VerifiedTransaction::new_from_verified(tx);
    state.handle_vote_transaction(&epoch_store, verified_tx)
}

#[sim_test]
async fn test_gasless_transaction_disabled() {
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .disable_gasless()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    assert_denied(&submit_gasless_with_account(&accounts[0], &state));
    assert!(transfer_with_account(&accounts[0], &accounts[0], &state).is_ok());
}

#[sim_test]
async fn test_zklogin_transaction_disabled() {
    let (_, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .disable_zklogin_sig()
            .build(),
    )
    .await;
    let (_, tx, _) = make_zklogin_tx(get_zklogin_user_address(), false);
    assert_denied(&process_zklogin_tx(tx, &state));

    let (_, state1) = setup_test(
        TransactionDenyConfigBuilder::new()
            .add_zklogin_disabled_provider("Twitch".to_string())
            .build(),
    )
    .await;
    let (_, tx1, _) = make_zklogin_tx(get_zklogin_user_address(), false);
    assert_denied(&process_zklogin_tx(tx1, &state1));
}

#[sim_test]
async fn test_signature_scheme_denied() {
    let deny = |scheme| {
        TransactionDenyConfigBuilder::new()
            .add_denied_signature_scheme(scheme)
            .build()
    };
    let (network_config, mut state) = setup_test(deny(SignatureScheme::ED25519)).await;
    let accounts = get_accounts_and_coins(&network_config);
    assert_denied(&transfer_with_account(&accounts[0], &accounts[0], &state));

    // The ephemeral key of this zkLogin signature is ed25519.
    let (_, zklogin_tx, _) = make_zklogin_tx(get_zklogin_user_address(), false);
    assert_denied(&process_zklogin_tx(zklogin_tx.clone(), &state));

    // A 2-of-3 multisig of ed25519, secp256k1 and secp256r1 keys is signed by its ed25519 and
    // secp256k1 members. It is denied if the MultiSig scheme is denied, or if both members use
    // denied schemes.
    let keys = keys();
    let pk =
        MultiSigPublicKey::new(keys.iter().map(|k| k.public()).collect(), vec![1; 3], 2).unwrap();
    let sender = SuiAddress::from(&pk);
    let gas = Object::with_id_owner_for_testing(ObjectID::random(), sender);
    state.insert_genesis_object(gas.clone());
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_transfer_sui(
        sender,
        sender,
        None,
        gas.compute_object_reference(),
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
    );
    let msg = IntentMessage::new(Intent::sui_transaction(), data.clone());
    let sigs = keys[..2]
        .iter()
        .map(|k| Signature::new_secure(&msg, k).into())
        .collect();
    let multisig_tx =
        Transaction::from_generic_sig_data(data, vec![MultiSig::combine(sigs, pk).unwrap().into()]);
    for (schemes, denied) in [
        (vec![SignatureScheme::MultiSig], true),
        (
            vec![SignatureScheme::ED25519, SignatureScheme::Secp256k1],
            true,
        ),
        (vec![SignatureScheme::ED25519], false),
        (vec![SignatureScheme::Secp256k1], false),
        (vec![SignatureScheme::Secp256r1], false),
    ] {
        let mut config = TransactionDenyConfigBuilder::new();
        for scheme in &schemes {
            config = config.add_denied_signature_scheme(*scheme);
        }
        state = reload_state_with_new_deny_config(&network_config, state, config.build()).await;
        let epoch_store = state.epoch_store_for_testing();
        let verified_tx = epoch_store
            .verify_transaction_require_no_aliases(multisig_tx.clone())
            .unwrap()
            .into_tx();
        let result = state.handle_vote_transaction(&epoch_store, verified_tx);
        if !denied {
            result.unwrap();
            continue;
        }
        assert_denied(&result);
        assert_eq!(
            result
                .unwrap_err()
                .to_string()
                .contains("Every multisig member signature"),
            schemes != [SignatureScheme::MultiSig],
            "{schemes:?}"
        );
    }
    state =
        reload_state_with_new_deny_config(&network_config, state, deny(SignatureScheme::Secp256r1))
            .await;
    transfer_with_account(&accounts[0], &accounts[0], &state).unwrap();
}

#[sim_test]
async fn test_signature_scheme_denied_for_sponsor() {
    let (network_config, mut state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let sponsor = &get_accounts_and_coins(&network_config)[0];
    let sender_key = SuiKeyPair::Secp256k1(get_key_pair().1);
    let sender = SuiAddress::from(&sender_key.public());
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_transfer_sui_allow_sponsor(
        sender,
        sender,
        None,
        sponsor.2[0],
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
        sponsor.0,
    );
    let tx = to_sender_signed_transaction_with_multi_signers(data, vec![&sender_key, &sponsor.1]);

    // The sender signs with secp256k1 and the sponsor signs with ed25519.
    for (scheme, denied) in [
        (SignatureScheme::ED25519, true),
        (SignatureScheme::Secp256k1, true),
        (SignatureScheme::Secp256r1, false),
    ] {
        let config = TransactionDenyConfigBuilder::new()
            .add_denied_signature_scheme(scheme)
            .build();
        state = reload_state_with_new_deny_config(&network_config, state, config).await;
        let epoch_store = state.epoch_store_for_testing();
        let verified_tx = epoch_store
            .verify_transaction_require_no_aliases(tx.clone())
            .unwrap()
            .into_tx();
        let result = state.handle_vote_transaction(&epoch_store, verified_tx);
        if denied {
            assert_denied(&result);
        } else {
            result.unwrap();
        }
    }
}

#[sim_test]
async fn test_multisig_with_post_quantum_member_not_denied() {
    let (_, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .add_denied_signature_scheme(SignatureScheme::ED25519)
            .build(),
    )
    .await;
    let ed25519_a = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed25519_b = SuiKeyPair::Ed25519(get_key_pair().1);
    let mldsa65 =
        SuiKeyPair::from_bytes(&[&[SignatureScheme::MLDSA65.flag()][..], &[7; 32]].concat())
            .unwrap();
    let epoch_store = state.epoch_store_for_testing();
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let vote = |members: &[&SuiKeyPair], threshold, signers: &[&SuiKeyPair]| {
        let pks = members.iter().map(|k| k.public()).collect();
        let pk = MultiSigPublicKey::new(pks, vec![1; members.len()], threshold).unwrap();
        let sender = SuiAddress::from(&pk);
        let gas = Object::with_id_owner_for_testing(ObjectID::random(), sender);
        state.insert_genesis_object(gas.clone());
        let data = TransactionData::new_transfer_sui(
            sender,
            sender,
            None,
            gas.compute_object_reference(),
            TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
            rgp,
        );
        let msg = IntentMessage::new(Intent::sui_transaction(), data.clone());
        let sigs = signers
            .iter()
            .map(|k| Signature::new_secure(&msg, *k).into())
            .collect();
        let multisig = MultiSig::combine(sigs, pk).unwrap();
        let tx = Transaction::from_generic_sig_data(data, vec![multisig.into()]);
        let tx = epoch_store
            .verify_transaction_require_no_aliases(tx)
            .unwrap()
            .into_tx();
        state.handle_vote_transaction(&epoch_store, tx)
    };

    vote(&[&ed25519_a, &mldsa65], 2, &[&ed25519_a, &mldsa65]).unwrap();

    // A 2-of-3 multisig is denied only when both ed25519 members sign without the ML-DSA-65 member.
    let members = [&ed25519_a, &ed25519_b, &mldsa65];
    vote(&members, 2, &[&ed25519_a, &mldsa65]).unwrap();
    assert_denied(&vote(&members, 2, &[&ed25519_a, &ed25519_b]));
}

#[sim_test]
async fn test_object_denied() {
    // We need to create the authority state once to get one of the gas coin object IDs.
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);
    // Re-create the state such that we could specify a gas coin object to be denied.
    let obj_ref = accounts[0].2[0];
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_denied_object(obj_ref.0)
            .build(),
    )
    .await;
    assert_denied(&transfer_with_account(&accounts[0], &accounts[0], &state));
}

#[sim_test]
async fn test_signer_denied() {
    // We need to create the authority state once to get one of the account addresses.
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);

    // Re-create the state such that we could specify an address to be denied.
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_denied_address(accounts[0].0)
            .add_denied_address(accounts[1].0)
            .build(),
    )
    .await;
    // Test that sender (accounts[0]) would be denied.
    assert_denied(&transfer_with_account(&accounts[0], &accounts[0], &state));
    // Test that sponsor (accounts[1]) would be denied.
    assert_denied(&transfer_with_account(&accounts[2], &accounts[1], &state));
}

#[sim_test]
async fn test_shared_object_transaction_disabled() {
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .disable_shared_object_transaction()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    let gas_price = state.reference_gas_price_for_testing().unwrap();
    let account = &accounts[0];
    let tx = TestTransactionBuilder::new(account.0, account.2[0], gas_price)
        .call_staking(account.2[1], SuiAddress::default())
        .build_and_sign(&account.1);
    let epoch_store = state.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    let result = state.handle_vote_transaction(&epoch_store, tx);
    assert_denied(&result);
}

#[tokio::test]
async fn test_package_publish_disabled() {
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .disable_package_publish()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/object_basics");
    let (sender, keypair, gas_object) = (accounts[0].0, &accounts[0].1, accounts[0].2[0]);
    let tx = TestTransactionBuilder::new(sender, gas_object, rgp)
        .publish(path)
        .build_and_sign(keypair);
    let epoch_store = state.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    let result = state.handle_vote_transaction(&epoch_store, tx);
    assert_denied(&result);
}

#[tokio::test]
async fn test_package_denied() {
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Publish 3 packages, where b depends on c, and a depends on b.
    // Also upgrade c to c', and upgrade b to b' (which will start using c' instead of c as dependency).
    let (tx_c, (package_c, cap_c)) = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/c"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[0],
        [("c", ObjectID::ZERO)],
        vec![],
        &state,
    )
    .await
    .unwrap();
    let (tx_b, (package_b, cap_b)) = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/b"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[1],
        [("b", ObjectID::ZERO), ("c", package_c)],
        vec![package_c],
        &state,
    )
    .await
    .unwrap();
    let (tx_a, (package_a, cap_a)) = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[2],
        [("b", package_b), ("c", package_c)],
        vec![package_b, package_c],
        &state,
    )
    .await
    .unwrap();
    let (tx_c_prime, package_c_prime) = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/c"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[3],
        package_c,
        cap_c,
        [("c", ObjectID::ZERO)],
        vec![],
        &state,
    )
    .await
    .unwrap();
    let (tx_b_prime, package_b_prime) = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/b"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[4],
        package_b,
        cap_b,
        [("b", ObjectID::ZERO), ("c", package_c)],
        [("C", package_c_prime)],
        &state,
    )
    .await
    .unwrap();

    let batch = state.get_cache_commit().build_db_batch(
        state.epoch_store_for_testing().epoch(),
        &[tx_c, tx_b, tx_a, tx_c_prime, tx_b_prime],
    );

    state.get_cache_commit().commit_transaction_outputs(
        state.epoch_store_for_testing().epoch(),
        batch,
        &[tx_c, tx_b, tx_a, tx_c_prime, tx_b_prime],
    );

    // Re-create the state such that we could deny package c.
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_denied_package(package_c)
            .build(),
    )
    .await;

    // Calling modules in package c directly should fail.
    let result = handle_move_call_transaction(&state, package_c, "c", "c", vec![], &accounts[0], 5);
    assert_denied(&result);

    // Calling modules in package b should fail too as it directly depends on c.
    let result = handle_move_call_transaction(&state, package_c, "b", "b", vec![], &accounts[0], 6);
    assert_denied(&result);

    // Calling modules in package a should fail too as it indirectly depends on c.
    let result = handle_move_call_transaction(&state, package_c, "a", "a", vec![], &accounts[0], 7);
    assert_denied(&result);

    // Calling modules in c' should succeed as it is not denied.
    let result =
        handle_move_call_transaction(&state, package_c_prime, "c", "c", vec![], &accounts[0], 8);
    assert!(result.is_ok());

    // Calling modules in b' should succeed as it no longer depends on c.
    let result =
        handle_move_call_transaction(&state, package_b_prime, "b", "b", vec![], &accounts[0], 9);
    assert!(result.is_ok());

    // Publish a should fail because it has a dependency on c, which is denied.
    let result = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[10],
        [("b", package_b), ("c", package_c)],
        vec![package_b, package_c],
        &state,
    )
    .await;
    assert_denied(&result);

    // Upgrade a using old c as dependency should fail.
    let result = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[11],
        package_a,
        cap_a,
        [("b", package_b), ("c", package_c)],
        [("B", package_b), ("C", package_c)],
        &state,
    )
    .await;
    assert_denied(&result);

    // Upgrade a using c' as dependency will succeed since it no longer depends on c.
    let result = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[12],
        package_a,
        cap_a,
        [("b", package_b), ("c", package_c)],
        [("B", package_b), ("C", package_c_prime)],
        &state,
    )
    .await;
    assert!(result.is_ok());
}

#[sim_test]
async fn test_certificate_deny() {
    let (network_config, state) = setup_test(TransactionDenyConfig::default()).await;
    let (sender, key, gas_objects) = get_accounts_and_coins(&network_config).pop().unwrap();
    let tx = make_transfer_sui_transaction(
        gas_objects[0],
        sender,
        None,
        sender,
        &key,
        state.reference_gas_price_for_testing().unwrap(),
    );
    let digest = *tx.digest();
    let state = TestAuthorityBuilder::new()
        .with_network_config(&network_config, 0)
        .with_certificate_deny_config(
            CertificateDenyConfigBuilder::new()
                .add_certificate_deny(digest)
                .build(),
        )
        .build()
        .await;
    let epoch_store = state.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    state
        .handle_vote_transaction(&epoch_store, tx.clone())
        .unwrap();
    // Create an executable transaction as if certified by consensus
    let executable = VerifiedExecutableTransaction::new_from_consensus(tx, epoch_store.epoch());
    let (effects, _) = state
        .try_execute_executable_for_test(&executable, ExecutionEnv::new())
        .await;
    assert!(matches!(
        effects.status(),
        &ExecutionStatus::Failure(ExecutionFailure {
            error: ExecutionErrorKind::CertificateDenied,
            ..
        })
    ));
}

/// Test that the address deny list also checks the actual signing key's address,
/// not just the declared sender/sponsor. With address aliases, the actual signer
/// may differ from the declared sender, so both must be checked.
#[sim_test]
async fn test_actual_signer_denied_via_alias() {
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);

    // accounts[0] is the declared sender, accounts[1] is the actual signer (alias).
    // Deny accounts[1]'s address (the actual signer), but NOT accounts[0] (the sender).
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_denied_address(accounts[1].0)
            .build(),
    )
    .await;

    // Construct a transaction with sender=accounts[0], but signed by accounts[1]'s key.
    // This simulates the alias scenario where accounts[1] signs on behalf of accounts[0].
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_transfer_sui_allow_sponsor(
        accounts[0].0,
        accounts[0].0,
        None,
        accounts[0].2[0],
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
        accounts[0].0,
    );
    // Sign with accounts[1]'s key instead of accounts[0]'s key.
    let tx = to_sender_signed_transaction(data, &accounts[1].1);

    // Directly call the deny check (skipping signature verification, since alias-aware
    // verification would accept this signature at that layer).
    let tx_data = tx.data().transaction_data();
    let result = sui_transaction_checks::deny::check_transaction_for_signing(
        tx_data,
        tx.data().tx_signatures(),
        &tx_data.input_objects().unwrap(),
        &tx_data.receiving_objects(),
        state.local_transaction_deny_config(),
        state.get_backing_package_store().as_ref(),
    );
    assert_denied(&result);
}

/// Verify that when the actual signer is NOT denied, the transaction passes.
#[sim_test]
async fn test_non_denied_actual_signer_allowed() {
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);

    // Deny accounts[2], but neither accounts[0] (sender) nor accounts[1] (signer).
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_denied_address(accounts[2].0)
            .build(),
    )
    .await;

    // Transaction sender=accounts[0], signed by accounts[1] (neither is denied).
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let data = TransactionData::new_transfer_sui_allow_sponsor(
        accounts[0].0,
        accounts[0].0,
        None,
        accounts[0].2[0],
        TEST_ONLY_GAS_UNIT_FOR_TRANSFER * rgp,
        rgp,
        accounts[0].0,
    );
    let tx = to_sender_signed_transaction(data, &accounts[1].1);

    let tx_data = tx.data().transaction_data();
    let result = sui_transaction_checks::deny::check_transaction_for_signing(
        tx_data,
        tx.data().tx_signatures(),
        &tx_data.input_objects().unwrap(),
        &tx_data.receiving_objects(),
        state.local_transaction_deny_config(),
        state.get_backing_package_store().as_ref(),
    );
    assert!(result.is_ok());
}

// Dynamic transaction checks of the above
#[sim_test]
async fn test_user_transaction_disabled_dynamic_check() {
    let program = include_str!("data/dynamic_checks/reject_all.star");
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .add_dynamic_transaction_checks(program.to_string())
            .unwrap()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    assert_denied(&transfer_with_account(&accounts[0], &accounts[0], &state));
}

#[sim_test]
async fn test_object_denied_dynamic_check() {
    // We need to create the authority state once to get one of the gas coin object IDs.
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);
    // Re-create the state such that we could specify a gas coin object to be denied.
    let obj_ref = accounts[0].2[0];
    let program = include_str!("data/dynamic_checks/object_denied.star")
        .replace("$OBJECT_ID", &format!("{}", obj_ref.0));
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_dynamic_transaction_checks(program)
            .unwrap()
            .build(),
    )
    .await;
    assert_denied(&transfer_with_account(&accounts[0], &accounts[0], &state));
}

#[sim_test]
async fn test_shared_object_transaction_disabled_dynamic_check() {
    let program = include_str!("data/dynamic_checks/shared_object_disabled.star");
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .add_dynamic_transaction_checks(program.to_string())
            .unwrap()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    let gas_price = state.reference_gas_price_for_testing().unwrap();
    let account = &accounts[0];
    let tx = TestTransactionBuilder::new(account.0, account.2[0], gas_price)
        .call_staking(account.2[1], SuiAddress::default())
        .build_and_sign(&account.1);
    let epoch_store = state.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    let result = state.handle_vote_transaction(&epoch_store, tx);
    assert_denied(&result);
}

#[tokio::test]
async fn test_package_publish_disabled_dynamic_check() {
    let program = include_str!("data/dynamic_checks/publish_disabled.star");
    let (network_config, state) = setup_test(
        TransactionDenyConfigBuilder::new()
            .add_dynamic_transaction_checks(program.to_string())
            .unwrap()
            .build(),
    )
    .await;
    let accounts = get_accounts_and_coins(&network_config);
    let rgp = state.reference_gas_price_for_testing().unwrap();
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("src/unit_tests/data/object_basics");
    let (sender, keypair, gas_object) = (accounts[0].0, &accounts[0].1, accounts[0].2[0]);
    let tx = TestTransactionBuilder::new(sender, gas_object, rgp)
        .publish(path)
        .build_and_sign(keypair);
    let epoch_store = state.epoch_store_for_testing();
    let tx = epoch_store
        .verify_transaction_require_no_aliases(tx)
        .unwrap()
        .into_tx();
    let result = state.handle_vote_transaction(&epoch_store, tx);
    assert_denied(&result);
}

#[tokio::test]
async fn test_package_denied_dynamic_check() {
    let (network_config, state) = setup_test(TransactionDenyConfigBuilder::new().build()).await;
    let accounts = get_accounts_and_coins(&network_config);
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    // Publish 3 packages, where b depends on c, and a depends on b.
    // Also upgrade c to c', and upgrade b to b' (which will start using c' instead of c as dependency).
    let (tx_c, (package_c, cap_c)) = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/c"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[0],
        [("c", ObjectID::ZERO)],
        vec![],
        &state,
    )
    .await
    .unwrap();
    let (tx_b, (package_b, cap_b)) = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/b"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[1],
        [("b", ObjectID::ZERO), ("c", package_c)],
        vec![package_c],
        &state,
    )
    .await
    .unwrap();
    let (tx_a, (package_a, cap_a)) = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[2],
        [("b", package_b), ("c", package_c)],
        vec![package_b, package_c],
        &state,
    )
    .await
    .unwrap();
    let (tx_c_prime, package_c_prime) = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/c"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[3],
        package_c,
        cap_c,
        [("c", ObjectID::ZERO)],
        vec![],
        &state,
    )
    .await
    .unwrap();
    let (tx_b_prime, package_b_prime) = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/b"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[4],
        package_b,
        cap_b,
        [("b", ObjectID::ZERO), ("c", package_c)],
        [("C", package_c_prime)],
        &state,
    )
    .await
    .unwrap();

    let batch = state.get_cache_commit().build_db_batch(
        state.epoch_store_for_testing().epoch(),
        &[tx_c, tx_b, tx_a, tx_c_prime, tx_b_prime],
    );

    state.get_cache_commit().commit_transaction_outputs(
        state.epoch_store_for_testing().epoch(),
        batch,
        &[tx_c, tx_b, tx_a, tx_c_prime, tx_b_prime],
    );

    let program = include_str!("data/dynamic_checks/package_denied.star")
        .replace("$OBJECT_ID", &format!("{}", package_c));
    // Re-create the state such that we could deny package c.
    let state = reload_state_with_new_deny_config(
        &network_config,
        state,
        TransactionDenyConfigBuilder::new()
            .add_dynamic_transaction_checks(program.to_string())
            .unwrap()
            .build(),
    )
    .await;

    // Calling modules in package c directly should fail.
    let result = handle_move_call_transaction(&state, package_c, "c", "c", vec![], &accounts[0], 5);
    assert_denied(&result);

    // Calling modules in package b should fail too as it directly depends on c.
    let result = handle_move_call_transaction(&state, package_c, "b", "b", vec![], &accounts[0], 6);
    assert_denied(&result);

    // Calling modules in package a should fail too as it indirectly depends on c.
    let result = handle_move_call_transaction(&state, package_c, "a", "a", vec![], &accounts[0], 7);
    assert_denied(&result);

    // Calling modules in c' should succeed as it is not denied.
    let result =
        handle_move_call_transaction(&state, package_c_prime, "c", "c", vec![], &accounts[0], 8);
    assert!(result.is_ok());

    // Calling modules in b' should succeed as it no longer depends on c.
    let result =
        handle_move_call_transaction(&state, package_b_prime, "b", "b", vec![], &accounts[0], 9);
    assert!(result.is_ok());

    // Publish a should fail because it has a dependency on c, which is denied.
    let result = publish_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[10],
        [("b", package_b), ("c", package_c)],
        vec![package_b, package_c],
        &state,
    )
    .await;
    assert_denied(&result);

    // Upgrade a using old c as dependency should fail.
    let result = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[11],
        package_a,
        cap_a,
        [("b", package_b), ("c", package_c)],
        [("B", package_b), ("C", package_c)],
        &state,
    )
    .await;
    assert_denied(&result);

    // Upgrade a using c' as dependency will succeed since it no longer depends on c.
    let result = upgrade_package_on_single_authority(
        &path.join("src/unit_tests/data/package_deny/a"),
        accounts[0].0,
        &accounts[0].1,
        accounts[0].2[12],
        package_a,
        cap_a,
        [("b", package_b), ("c", package_c)],
        [("B", package_b), ("C", package_c_prime)],
        &state,
    )
    .await;
    assert!(result.is_ok());
}

#[sim_test]
async fn test_dev_inspect_disabled() {
    use sui_types::crypto::get_authority_key_pair;

    let fullnode_key_pair = get_authority_key_pair().1;
    let fullnode = TestAuthorityBuilder::new()
        .with_dev_inspect_disabled()
        .with_keypair(&fullnode_key_pair)
        .build()
        .await;

    let sender = SuiAddress::random_for_testing_only();
    let pt = {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder.transfer_sui(sender, None);
        builder.finish()
    };
    let kind = TransactionKind::programmable(pt);

    // With checks disabled (classic dev inspect), should be denied
    let result = dev_inspect_for_testing(
        &fullnode,
        sender,
        kind.clone(),
        None,
        None,
        None,
        None,
        TransactionChecks::Disabled,
    );
    assert!(result.is_err());
    assert!(matches!(
        result.unwrap_err().as_inner(),
        SuiErrorKind::UnsupportedFeatureError { .. }
    ));

    // With checks enabled, should pass our guard
    let result = dev_inspect_for_testing(
        &fullnode,
        sender,
        kind,
        None,
        None,
        None,
        None,
        TransactionChecks::Enabled,
    );
    assert!(result.is_ok());
}
