// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::authority::AuthorityState;
use crate::authority::authority_store::ObjectLockStatus;
use crate::authority::test_authority_builder::TestAuthorityBuilder;
use fastcrypto::{ed25519::Ed25519KeyPair, traits::KeyPair};
use fastcrypto_zkp::bn254::zk_login::{OIDCProvider, ZkLoginInputs, parse_jwks};
use move_core_types::{ident_str, identifier::Identifier};
use rand::{SeedableRng, rngs::StdRng};
use shared_crypto::intent::{Intent, IntentMessage};
use sui_types::crypto::{PublicKey, SuiSignature, ToFromBytes, ZkLoginPublicIdentifier};
use sui_types::utils::get_one_zklogin_inputs;
use sui_types::{
    authenticator_state::ActiveJwk,
    base_types::{FullObjectRef, dbg_addr},
    crypto::{AccountKeyPair, Signature, SuiKeyPair, get_key_pair},
    error::{SuiResult, UserInputError},
    messages_consensus::ConsensusDeterminedVersionAssignments,
    multisig::{MultiSig, MultiSigPublicKey},
    signature::GenericSignature,
    transaction::{
        Argument, AuthenticatorStateUpdate, CallArg, Command, GenesisTransaction, ObjectArg,
        ProgrammableTransaction, SharedObjectMutability, Transaction, TransactionData,
        TransactionDataAPI, TransactionKind,
    },
    utils::{load_test_vectors, to_sender_signed_transaction},
    zk_login_authenticator::ZkLoginAuthenticator,
    zk_login_util::DEFAULT_JWK_BYTES,
};

use crate::authority::authority_tests::{call_move_, create_gas_objects, publish_object_basics};
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use sui_types::SUI_SYSTEM_PACKAGE_ID;
use sui_types::sui_system_state::SUI_SYSTEM_MODULE_NAME;
use sui_types::transaction::TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS;

use sui_macros::sim_test;
macro_rules! assert_matches {
    ($expression:expr, $pattern:pat $(if $guard: expr)?) => {
        match $expression {
            $pattern $(if $guard)? => {}
            ref e => panic!(
                "assertion failed: `(left == right)` \
                 (left: `{:?}`, right: `{:?}`)",
                e,
                stringify!($pattern $(if $guard)?)
            ),
        }
    };
}

use crate::{
    authority_client::NetworkAuthorityClient,
    authority_server::{AuthorityServer, AuthorityServerHandle},
};

use super::*;
use sui_types::digests::ConsensusCommitDigest;
use sui_types::messages_consensus::{
    ConsensusCommitPrologue, ConsensusCommitPrologueV2, ConsensusCommitPrologueV3,
};
use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;

pub use crate::authority::authority_test_utils::init_state_with_ids;

/// Helper function to handle a transaction for testing without going through the network layer.
fn handle_transaction_for_test(
    authority: &AuthorityState,
    transaction: Transaction,
) -> SuiResult<()> {
    let epoch_store = authority.load_epoch_store_one_call_per_task();

    // Validity check (basic structural validation)
    transaction.validity_check(&epoch_store.tx_validity_check_context())?;

    // Signature verification
    let transaction = epoch_store
        .verify_transaction_require_no_aliases(transaction)?
        .into_tx();

    // Validate the transaction using MFP-style voting
    authority.handle_vote_transaction(&epoch_store, transaction)?;

    Ok(())
}

#[sim_test]
async fn test_handle_transfer_transaction_bad_signature() {
    do_transaction_test(
        |_| {},
        |mut_tx| {
            let (_unknown_address, unknown_key): (_, AccountKeyPair) = get_key_pair();
            let data = mut_tx.data_mut_for_testing();
            *data.tx_signatures_mut_for_testing() =
                vec![Signature::new_secure(data.intent_message(), &unknown_key).into()];
        },
        |err| {
            assert_matches!(err, SuiErrorKind::SignerSignatureAbsent { .. });
        },
    )
    .await;
}

#[sim_test]
async fn test_handle_transfer_transaction_no_signature() {
    do_transaction_test(
        |_| {},
        |tx| {
            *tx.data_mut_for_testing().tx_signatures_mut_for_testing() = vec![];
        },
        |err| {
            assert_matches!(
                err,
                SuiErrorKind::SignerSignatureNumberMismatch {
                    expected: 1,
                    actual: 0
                }
            );
        },
    )
    .await;
}

#[sim_test]
async fn test_handle_transfer_transaction_extra_signature() {
    do_transaction_test(
        |_| {},
        |tx| {
            let sigs = tx.data_mut_for_testing().tx_signatures_mut_for_testing();
            sigs.push(sigs[0].clone());
        },
        |err| {
            assert_matches!(
                err,
                SuiErrorKind::SignerSignatureNumberMismatch {
                    expected: 1,
                    actual: 2
                }
            );
        },
    )
    .await;
}

#[sim_test]
async fn test_empty_gas_data() {
    // Use a protocol config without relax_valid_during_for_owned_inputs to test legacy behavior
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_relax_valid_during_for_owned_inputs_for_testing(false);
        config
    });

    do_transaction_test_skip_cert_checks(
        |tx| {
            tx.gas_data_mut().payment = vec![];
            // Clear inputs so this is a stateless transaction (no owned inputs).
            // Address balance gas without ValidDuring requires replay protection from
            // owned inputs, so this should fail with MissingGasPayment.
            if let TransactionKind::ProgrammableTransaction(pt) = tx.kind_mut() {
                pt.inputs.clear();
                pt.commands.clear();
            }
        },
        |_| {},
        |err| {
            // Transaction with no gas payment and no owned inputs fails because
            // address balance gas requires ValidDuring for replay protection.
            // We preserve the existing behavior of returning MissingGasPayment in this
            // case to avoid unnecessarily changing behavior for clients, rather than
            // returning InvalidExpiration.
            assert_matches!(
                err,
                SuiErrorKind::UserInputError {
                    error: UserInputError::MissingGasPayment
                }
            );
        },
    )
    .await;
}

#[sim_test]
async fn test_duplicate_gas_data() {
    do_transaction_test_skip_cert_checks(
        |tx| {
            let gas_data = tx.gas_data_mut();
            let new_gas = gas_data.payment[0];
            gas_data.payment.push(new_gas);
        },
        |_| {},
        |err| {
            assert_matches!(
                err,
                SuiErrorKind::UserInputError {
                    error: UserInputError::MutableObjectUsedMoreThanOnce { .. }
                }
            );
        },
    )
    .await;
}

#[sim_test]
async fn test_gas_wrong_owner_matches_sender() {
    do_transaction_test(
        |tx| {
            let gas_data = tx.gas_data_mut();
            let (new_addr, _): (_, AccountKeyPair) = get_key_pair();
            gas_data.owner = new_addr;
            *tx.sender_mut_for_testing() = new_addr;
        },
        |_| {},
        |err| {
            assert_matches!(err, SuiErrorKind::SignerSignatureAbsent { .. });
        },
    )
    .await;
}

#[sim_test]
async fn test_gas_wrong_owner() {
    do_transaction_test(
        |tx| {
            let gas_data = tx.gas_data_mut();
            let (new_addr, _): (_, AccountKeyPair) = get_key_pair();
            gas_data.owner = new_addr;
        },
        |_| {},
        |err| {
            assert_matches!(
                err,
                SuiErrorKind::SignerSignatureNumberMismatch {
                    expected: 2,
                    actual: 1
                }
            );
        },
    )
    .await;
}

#[sim_test]
async fn test_user_sends_genesis_transaction() {
    test_user_sends_system_transaction_impl(TransactionKind::Genesis(GenesisTransaction {
        objects: vec![],
    }))
    .await;
}

#[sim_test]
async fn test_user_sends_consensus_commit_prologue() {
    test_user_sends_system_transaction_impl(TransactionKind::ConsensusCommitPrologue(
        ConsensusCommitPrologue {
            epoch: 0,
            round: 0,
            commit_timestamp_ms: 42,
        },
    ))
    .await;
}

#[sim_test]
async fn test_user_sends_consensus_commit_prologue_v2() {
    test_user_sends_system_transaction_impl(TransactionKind::ConsensusCommitPrologueV2(
        ConsensusCommitPrologueV2 {
            epoch: 0,
            round: 0,
            commit_timestamp_ms: 42,
            consensus_commit_digest: ConsensusCommitDigest::default(),
        },
    ))
    .await;
}

#[sim_test]
async fn test_user_sends_consensus_commit_prologue_v3() {
    test_user_sends_system_transaction_impl(TransactionKind::ConsensusCommitPrologueV3(
        ConsensusCommitPrologueV3 {
            epoch: 0,
            round: 0,
            sub_dag_index: None,
            commit_timestamp_ms: 42,
            consensus_commit_digest: ConsensusCommitDigest::default(),
            consensus_determined_version_assignments:
                ConsensusDeterminedVersionAssignments::empty_for_testing(),
        },
    ))
    .await;
}

#[sim_test]
async fn test_user_sends_change_epoch_transaction() {
    test_user_sends_system_transaction_impl(TransactionKind::ChangeEpoch(ChangeEpoch {
        epoch: 0,
        protocol_version: ProtocolVersion::MIN,
        storage_charge: 0,
        computation_charge: 0,
        storage_rebate: 0,
        non_refundable_storage_fee: 0,
        epoch_start_timestamp_ms: 0,
        system_packages: vec![],
    }))
    .await;
}

#[sim_test]
async fn test_user_sends_end_of_epoch_transaction() {
    test_user_sends_system_transaction_impl(TransactionKind::EndOfEpochTransaction(vec![])).await;
}

async fn test_user_sends_system_transaction_impl(transaction_kind: TransactionKind) {
    do_transaction_test_skip_cert_checks(
        |tx| {
            *tx.kind_mut() = transaction_kind.clone();
        },
        |_| {},
        |err| {
            assert_matches!(
                err,
                SuiErrorKind::UserInputError {
                    error: UserInputError::Unsupported { .. }
                }
            );
        },
    )
    .await;
}

#[sim_test]
async fn test_sender_is_not_consensus_v2_owner() {
    telemetry_subscribers::init_for_testing();

    let (sender1, sender_key1): (_, AccountKeyPair) = get_key_pair();
    let (sender2, sender_key2): (_, AccountKeyPair) = get_key_pair();
    let start_version = SequenceNumber::new();
    let err_check = |err: &SuiErrorKind| {
        assert_matches!(
            err,
            SuiErrorKind::UserInputError {
                error: UserInputError::IncorrectUserSignature { .. }
            }
        );
    };
    do_transaction_test_impl(
        &[(sender1, sender_key1), (sender2, sender_key2)],
        Object::with_id_owner_version_for_testing(
            ObjectID::random(),
            start_version.next(),
            Owner::ConsensusAddressOwner {
                start_version,
                owner: sender1,
            },
        ),
        |_| {},
        |_| {},
        1,
        1,
        err_check,
    )
    .await
}

pub fn init_transfer_transaction(
    pre_sign_mutations: impl Fn(&mut TransactionData),
    sender: SuiAddress,
    secret: &AccountKeyPair,
    recipient: SuiAddress,
    full_object_ref: FullObjectRef,
    gas_object_ref: ObjectRef,
    gas_budget: u64,
    gas_price: u64,
) -> Transaction {
    let mut data = TransactionData::new_transfer(
        recipient,
        full_object_ref,
        sender,
        gas_object_ref,
        gas_budget,
        gas_price,
    );
    pre_sign_mutations(&mut data);
    to_sender_signed_transaction(data, secret)
}

pub fn init_move_call_transaction(
    pre_sign_mutations: impl Fn(&mut TransactionData),
    sender: SuiAddress,
    secret: &AccountKeyPair,
    full_object_ref: FullObjectRef,
    gas_object_ref: ObjectRef,
    gas_budget: u64,
    gas_price: u64,
) -> Transaction {
    let call_arg = CallArg::Object(match full_object_ref.0 {
        FullObjectID::Fastpath(_) => ObjectArg::ImmOrOwnedObject((
            full_object_ref.0.id(),
            full_object_ref.1,
            full_object_ref.2,
        )),
        FullObjectID::Consensus((id, initial_shared_version)) => ObjectArg::SharedObject {
            id,
            initial_shared_version,
            mutability: SharedObjectMutability::Mutable,
        },
    });
    let mut data = TransactionData::new_move_call(
        sender,
        SUI_SYSTEM_PACKAGE_ID,
        SUI_SYSTEM_MODULE_NAME.into(),
        ident_str!("request_add_validator").to_owned(),
        vec![],
        gas_object_ref,
        vec![CallArg::SUI_SYSTEM_MUT, call_arg],
        gas_budget,
        gas_price,
    )
    .unwrap();
    pre_sign_mutations(&mut data);
    to_sender_signed_transaction(data, secret)
}

async fn do_transaction_test_skip_cert_checks(
    pre_sign_mutations: impl Fn(&mut TransactionData),
    post_sign_mutations: impl Fn(&mut Transaction),
    err_check: impl Fn(&SuiErrorKind),
) {
    let (sender1, sender_key1): (_, AccountKeyPair) = get_key_pair();
    let (sender2, sender_key2): (_, AccountKeyPair) = get_key_pair();
    do_transaction_test_impl(
        &[(sender1, sender_key1), (sender2, sender_key2)],
        Object::with_id_owner_for_testing(ObjectID::random(), sender1),
        pre_sign_mutations,
        post_sign_mutations,
        0,
        1,
        err_check,
    )
    .await
}

async fn do_transaction_test(
    pre_sign_mutations: impl Fn(&mut TransactionData),
    post_sign_mutations: impl Fn(&mut Transaction),
    err_check: impl Fn(&SuiErrorKind),
) {
    let (sender1, sender_key1): (_, AccountKeyPair) = get_key_pair();
    let (sender2, sender_key2): (_, AccountKeyPair) = get_key_pair();
    do_transaction_test_impl(
        &[(sender1, sender_key1), (sender2, sender_key2)],
        Object::with_id_owner_for_testing(ObjectID::random(), sender1),
        pre_sign_mutations,
        post_sign_mutations,
        0,
        1,
        err_check,
    )
    .await
}

async fn do_transaction_test_impl(
    senders: &[(SuiAddress, AccountKeyPair)],
    input_object: Object,
    pre_sign_mutations: impl Fn(&mut TransactionData),
    post_sign_mutations: impl Fn(&mut Transaction),
    transfer_sender: usize,
    move_call_sender: usize,
    err_check: impl Fn(&SuiErrorKind),
) {
    telemetry_subscribers::init_for_testing();

    let recipient = dbg_addr(2);
    let input_object_id = input_object.id();
    let mut gas_object_ids = Vec::new();
    let init_state_input: Vec<_> = senders
        .iter()
        .map(|(sender, _)| {
            let object_id = ObjectID::random();
            gas_object_ids.push(object_id);
            (*sender, object_id)
        })
        .collect();
    let authority_state = init_state_with_ids(init_state_input).await;
    authority_state.insert_genesis_object(input_object);
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&input_object_id).unwrap();
    let mut gas_objects = Vec::new();
    for id in gas_object_ids {
        gas_objects.push(authority_state.get_object(&id).unwrap());
    }

    // Execute the test with two transactions, one transfer and one move call.
    // The move call contains access to a shared object.
    // We test both txs and expect the same error.
    let mut transfer_transaction = init_transfer_transaction(
        &pre_sign_mutations,
        senders[transfer_sender].0,
        &senders[transfer_sender].1,
        recipient,
        object.compute_full_object_reference(),
        gas_objects[transfer_sender].compute_object_reference(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    let mut move_call_transaction = init_move_call_transaction(
        &pre_sign_mutations,
        senders[move_call_sender].0,
        &senders[move_call_sender].1,
        object.compute_full_object_reference(),
        gas_objects[move_call_sender].compute_object_reference(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    post_sign_mutations(&mut transfer_transaction);
    post_sign_mutations(&mut move_call_transaction);

    let transactions = vec![transfer_transaction, move_call_transaction];
    for transaction in transactions {
        let err = handle_transaction_for_test(&authority_state, transaction).unwrap_err();
        err_check(err.as_inner());
    }

    check_locks(authority_state.clone(), vec![input_object_id]).await;
}

#[sim_test]
async fn test_zklogin_transfer_with_bad_ephemeral_sig() {
    do_zklogin_transaction_test(
        1,
        |_| {},
        |tx| {
            let data = tx.data_mut_for_testing();
            let intent_message = data.intent_message().clone();
            let sigs = data.tx_signatures_mut_for_testing();
            let GenericSignature::ZkLoginAuthenticator(zklogin) = sigs.get_mut(0).unwrap() else {
                panic!();
            };

            let (_unknown_address, unknown_key): (_, AccountKeyPair) = get_key_pair();
            let sig = Signature::new_secure(&intent_message, &unknown_key);
            *zklogin.user_signature_mut_for_testing() = sig;
        },
    )
    .await;
}
#[sim_test]
async fn test_zklogin_transfer_with_large_address_seed() {
    telemetry_subscribers::init_for_testing();
    let (
        object_ids,
        gas_object_ids,
        authority_state,
        _epoch_store,
        _,
        _,
        _server,
        _client,
        _senders,
        _multisig_pk,
    ) = setup_zklogin_network(|_| {}).await;

    let ephemeral_key = Ed25519KeyPair::generate(&mut StdRng::from_seed([3; 32]));

    let large_address_seed =
        num_bigint::BigInt::from_bytes_be(num_bigint::Sign::Plus, &[1; 33]).to_string();
    let zklogin = ZkLoginInputs::from_json("{\"proofPoints\":{\"a\":[\"7351610957585487046328875967050889651854514987235893782501043846344306437586\",\"15901581830174345085102528605366245320934422564305327249129736514949843983391\",\"1\"],\"b\":[[\"8511334686125322419369086121569737536249817670014553268281989325333085952301\",\"4879445774811020644521006463993914729416121646921376735430388611804034116132\"],[\"17435652898871739253945717312312680537810513841582909477368887889905134847157\",\"14885460127400879557124294989610467103783286587437961743305395373299049315863\"],[\"1\",\"0\"]],\"c\":[\"18935582624804960299209074901817240117999581542763303721451852621662183299378\",\"5367019427921492326304024952457820199970536888356564030410757345854117465786\",\"1\"]},\"issBase64Details\":{\"value\":\"wiaXNzIjoiaHR0cHM6Ly9pZC50d2l0Y2gudHYvb2F1dGgyIiw\",\"indexMod4\":2},\"headerBase64\":\"eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6IjEifQ\"}", &large_address_seed).unwrap();
    let sender = SuiAddress::generate(StdRng::from_seed([3; 32]));
    let recipient = dbg_addr(2);

    let tx = init_zklogin_transfer(
        &authority_state,
        object_ids[2],
        gas_object_ids[2],
        recipient,
        sender,
        |_| {},
        &ephemeral_key,
        &zklogin,
    )
    .await;

    assert!(handle_transaction_for_test(&authority_state, tx).is_err());
}

#[sim_test]
async fn zklogin_test_caching_scenarios() {
    if sui_simulator::has_mainnet_protocol_config_override() {
        return;
    }

    telemetry_subscribers::init_for_testing();
    let (
        object_ids,
        gas_object_ids,
        authority_state,
        epoch_store,
        transfer_transaction,
        _metrics,
        _server,
        _client,
        senders,
        multisig_pk,
    ) = setup_zklogin_network(|_| {}).await;

    // case 1: a valid zklogin txn verifies ok, cache misses bc its a fresh zklogin inputs.
    let res = handle_transaction_for_test(&authority_state, transfer_transaction);
    assert!(res.is_ok(), "{}", res.unwrap_err());

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        1
    );

    let (skp, _eph_pk, zklogin) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];
    let ephemeral_key = match skp {
        SuiKeyPair::Ed25519(kp) => kp,
        _ => panic!(),
    };
    let sender = senders[0];
    let recipient = dbg_addr(2);

    // case 2: use a different ephemeral key for a valid ephemeral pk + sig, but pk does
    // not match the zklogin inputs, cache misses and txn fails.
    let mut txn = init_zklogin_transfer(
        &authority_state,
        object_ids[2],
        gas_object_ids[2],
        recipient,
        sender,
        |_| {},
        ephemeral_key,
        zklogin,
    )
    .await;

    let intent_message = txn.clone().data().intent_message().clone();
    match &mut txn.data_mut_for_testing().tx_signatures_mut_for_testing()[0] {
        GenericSignature::ZkLoginAuthenticator(zklogin) => {
            let (_unknown_address, unknown_key): (_, AccountKeyPair) = get_key_pair();
            // replace the ephemeral signature with a bogus one
            *zklogin.user_signature_mut_for_testing() =
                Signature::new_secure(&intent_message, &unknown_key);
        }
        _ => panic!(),
    }

    assert!(matches!(
        handle_transaction_for_test(&authority_state, txn.clone())
            .unwrap_err()
            .into_inner(),
        SuiErrorKind::InvalidSignature { .. }
    ));

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        2
    );
    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_hits
            .get(),
        0
    );

    // case 3: use the same proof and same ephemeral key for a different txn
    // cache hits, also txn verifies.
    let txn3 = init_zklogin_transfer(
        &authority_state,
        object_ids[3],
        gas_object_ids[3],
        recipient,
        sender,
        |_| {},
        ephemeral_key,
        zklogin,
    )
    .await;

    assert!(handle_transaction_for_test(&authority_state, txn3).is_ok());

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_hits
            .get(),
        1
    );

    // case 4: create a multisig txn where the zklogin signature inside is already cached
    // from the first call for the single zklogin txn. cache hits and txn verifies.
    let sender_2 = senders[1];
    let multisig_txn = sign_with_zklogin_inside_multisig(
        &authority_state,
        object_ids[11],
        gas_object_ids[11],
        recipient,
        sender_2,
        |_| {},
        ephemeral_key,
        zklogin,
        2,
        multisig_pk.clone(),
    )
    .await;
    assert!(handle_transaction_for_test(&authority_state, multisig_txn).is_ok());

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_hits
            .get(),
        2
    );
    // case 5: use the same proof and modify ephemeral sig bytes but keep the ephemeral pk and flag as same,
    // it fails earlier at the ephemeral sig verify check, txn fails, did not miss or hit cache.
    let intent_message = txn.data().intent_message().clone();
    match &mut txn.data_mut_for_testing().tx_signatures_mut_for_testing()[0] {
        GenericSignature::ZkLoginAuthenticator(zklogin) => {
            let (_unknown_address, unknown_key): (_, AccountKeyPair) = get_key_pair();
            let correct_sig = Signature::new_secure(&intent_message, ephemeral_key);
            let unknown_sig = Signature::new_secure(&intent_message, &unknown_key);

            // create a mutated sig with the correct flag and pk bytes, but wrong signature bytes
            let mut mutated_bytes = vec![correct_sig.scheme().flag()];
            mutated_bytes.extend_from_slice(unknown_sig.signature_bytes());
            mutated_bytes.extend_from_slice(correct_sig.public_key_bytes());
            let mutated_sig = Signature::from_bytes(&mutated_bytes).unwrap();
            *zklogin.user_signature_mut_for_testing() = mutated_sig;
        }
        _ => panic!(),
    }

    assert!(matches!(
        handle_transaction_for_test(&authority_state, txn.clone())
            .unwrap_err()
            .into_inner(),
        SuiErrorKind::InvalidSignature { .. }
    ));

    // cache hits unchanged
    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_hits
            .get(),
        2
    );

    // cache misses unchanged
    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        2
    );

    // case 6: use the same proof and modify max_epoch, cache misses and txn fails.
    let mut transfer_transaction3 = init_zklogin_transfer(
        &authority_state,
        object_ids[4],
        gas_object_ids[4],
        recipient,
        sender,
        |_| {},
        ephemeral_key,
        zklogin,
    )
    .await;
    match &mut transfer_transaction3
        .data_mut_for_testing()
        .tx_signatures_mut_for_testing()[0]
    {
        GenericSignature::ZkLoginAuthenticator(zklogin) => {
            *zklogin.max_epoch_mut_for_testing() += 1; // modify max epoch
        }
        _ => panic!(),
    }
    assert!(matches!(
        handle_transaction_for_test(&authority_state, transfer_transaction3.clone())
            .unwrap_err()
            .into_inner(),
        SuiErrorKind::InvalidSignature { .. }
    ));

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        3
    );

    // case 7: create a multisig txn with zklogin inside where the max epoch is changed,
    // cache misses and txn fails.
    let multisig_txn = sign_with_zklogin_inside_multisig(
        &authority_state,
        object_ids[11],
        gas_object_ids[11],
        recipient,
        sender_2,
        |_| {},
        ephemeral_key,
        zklogin,
        3, // modified from 2 to 3
        multisig_pk.clone(),
    )
    .await;
    assert!(matches!(
        handle_transaction_for_test(&authority_state, multisig_txn.clone())
            .unwrap_err()
            .into_inner(),
        SuiErrorKind::InvalidSignature { .. }
    ));

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        4
    );

    // case 8: use the same proof and modify zklogin_inputs.address_seed, cache misses and txn fails.
    // use test_vectors[1] but with modified address_seed to create a bad zklogin inputs, and derive sender.
    let zklogin_json_string =
        &get_one_zklogin_inputs("../sui-types/src/unit_tests/zklogin_test_vectors.json");
    let bad_zklogin_inputs = ZkLoginInputs::from_json(zklogin_json_string, "111").unwrap();
    let sender = SuiAddress::try_from_unpadded(&bad_zklogin_inputs).unwrap();

    let mut txn4 = init_zklogin_transfer(
        &authority_state,
        object_ids[5],
        gas_object_ids[5],
        recipient,
        sender,
        |_| {},
        ephemeral_key,
        zklogin,
    )
    .await;
    match &mut txn4.data_mut_for_testing().tx_signatures_mut_for_testing()[0] {
        GenericSignature::ZkLoginAuthenticator(zklogin) => {
            *zklogin.zk_login_inputs_mut_for_testing() = bad_zklogin_inputs;
        }
        _ => panic!(),
    }

    assert!(matches!(
        handle_transaction_for_test(&authority_state, txn4.clone())
            .unwrap_err()
            .into_inner(),
        SuiErrorKind::InvalidSignature { .. }
    ));

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        5
    );
}

#[sim_test]
async fn mldsa65_test_caching_scenarios() {
    telemetry_subscribers::init_for_testing();

    let mut key = vec![sui_types::crypto::SignatureScheme::MLDSA65.flag()];
    key.extend([7; 32]);
    let sender_key = SuiKeyPair::from_bytes(&key).unwrap();
    let sender = SuiAddress::from(&sender_key.public());
    let gas_object_id = ObjectID::random();
    let authority_state = init_state_with_ids(vec![(sender, gas_object_id)]).await;
    let object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
    let object_ref = object.compute_full_object_reference();
    authority_state.insert_genesis_object(object);
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();

    let tx = to_sender_signed_transaction(
        TransactionData::new_transfer(
            dbg_addr(2),
            object_ref,
            sender,
            gas_object.compute_object_reference(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
            rgp,
        ),
        &sender_key,
    );

    let epoch_store = authority_state.load_epoch_store_one_call_per_task();
    let verifier = &epoch_store.signature_verifier;
    let hits_and_misses = || {
        (
            verifier.metrics.signed_data_cache_hits.get(),
            verifier.metrics.signed_data_cache_misses.get(),
        )
    };

    // case 1: a valid ML-DSA-65 txn verifies ok, cache misses bc the signed data is fresh.
    let res = handle_transaction_for_test(&authority_state, tx.clone());
    assert!(res.is_ok(), "{}", res.unwrap_err());
    assert_eq!(hits_and_misses(), (0, 1));

    // case 2: the same signed data is served from the cache.
    verifier.verify_tx_require_no_aliases(tx.data()).unwrap();
    assert_eq!(hits_and_misses(), (1, 1));

    // case 3: the same txn data with one signature byte flipped. The cache key covers the
    // signature, so the cached result does not apply; verification fails and the failure
    // is not cached.
    let mut tampered = tx.clone();
    let sigs = tampered
        .data_mut_for_testing()
        .tx_signatures_mut_for_testing();
    let mut bytes = sigs[0].as_ref().to_vec();
    bytes[100] ^= 0x01;
    sigs[0] = GenericSignature::from_bytes(&bytes).unwrap();
    for attempt in 1..=2 {
        assert_matches!(
            verifier
                .verify_tx_require_no_aliases(tampered.data())
                .unwrap_err()
                .into_inner(),
            SuiErrorKind::InvalidSignature { .. }
        );
        assert_eq!(hits_and_misses(), (1, 1 + attempt));
    }
}

async fn do_zklogin_transaction_test(
    _expected_sig_errors: u64,
    pre_sign_mutations: impl FnOnce(&mut TransactionData),
    post_sign_mutations: impl FnOnce(&mut Transaction),
) {
    let (
        object_ids,
        _gas_object_id,
        authority_state,
        epoch_store,
        mut transfer_transaction,
        _metrics,
        _server,
        _client,
        _senders,
        _multisig_pk,
    ) = setup_zklogin_network(pre_sign_mutations).await;

    post_sign_mutations(&mut transfer_transaction);

    assert!(handle_transaction_for_test(&authority_state, transfer_transaction).is_err());

    assert_eq!(
        epoch_store
            .signature_verifier
            .metrics
            .zklogin_inputs_cache_misses
            .get(),
        1
    );

    check_locks(authority_state, object_ids).await;
}

async fn check_locks(authority_state: Arc<AuthorityState>, object_ids: Vec<ObjectID>) {
    for object_id in object_ids {
        let object = authority_state.get_object(&object_id).unwrap();
        assert_eq!(
            authority_state
                .get_object_cache_reader()
                .get_lock(
                    object.compute_object_reference(),
                    &authority_state.epoch_store_for_testing()
                )
                .unwrap(),
            ObjectLockStatus::Initialized
        );
    }
}

async fn setup_zklogin_network(
    pre_sign_mutations: impl FnOnce(&mut TransactionData),
) -> (
    Vec<ObjectID>, // objects
    Vec<ObjectID>, // gas objects
    Arc<AuthorityState>,
    Guard<Arc<AuthorityPerEpochStore>>,
    sui_types::message_envelope::Envelope<SenderSignedData, sui_types::crypto::EmptySignInfo>,
    Arc<crate::authority_server::ValidatorServiceMetrics>,
    AuthorityServerHandle,
    NetworkAuthorityClient,
    Vec<SuiAddress>,
    MultiSigPublicKey,
) {
    let (skp, _eph_pk, zklogin) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];
    let ephemeral_key = match skp {
        SuiKeyPair::Ed25519(kp) => kp,
        _ => panic!(),
    };

    // a single zklogin address.
    let sender = SuiAddress::try_from_unpadded(zklogin).unwrap();

    // a 1-out-2 multisig address.
    let zklogin_pk = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(zklogin.get_iss(), zklogin.get_address_seed()).unwrap(),
    );
    let regular_pk = skp.public();
    let multisig_pk = MultiSigPublicKey::new(vec![zklogin_pk, regular_pk], vec![1, 1], 1).unwrap();
    let sender_2 = SuiAddress::from(&multisig_pk);

    let recipient = dbg_addr(2);
    let objects: Vec<_> = (0..20)
        .map(|i| match i < 10 {
            true => (sender, ObjectID::random()),
            false => (sender_2, ObjectID::random()),
        })
        .collect();
    let gas_objects: Vec<_> = (0..20)
        .map(|i| match i < 10 {
            true => (sender, ObjectID::random()),
            false => (sender_2, ObjectID::random()),
        })
        .collect();
    let object_ids: Vec<_> = objects.iter().map(|(_, id)| *id).collect();
    let gas_object_ids: Vec<_> = gas_objects.iter().map(|(_, id)| *id).collect();

    let authority_state =
        init_state_with_ids(objects.into_iter().chain(gas_objects).collect::<Vec<_>>()).await;

    let object_id = object_ids[0];
    let gas_object_id = gas_object_ids[0];
    let jwks = parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true).unwrap();
    let epoch_store = authority_state.epoch_store_for_testing();
    epoch_store.update_authenticator_state(&AuthenticatorStateUpdate {
        epoch: 0,
        round: 0,
        new_active_jwks: jwks
            .into_iter()
            .map(|(jwk_id, jwk)| ActiveJwk {
                jwk_id,
                jwk,
                epoch: 0,
            })
            .collect(),
        authenticator_obj_initial_shared_version: 1.into(),
    });

    let transfer_transaction = init_zklogin_transfer(
        &authority_state,
        object_id,
        gas_object_id,
        recipient,
        sender,
        pre_sign_mutations,
        ephemeral_key,
        zklogin,
    )
    .await;

    let server = AuthorityServer::new_for_test(authority_state.clone());
    let metrics = server.metrics.clone();

    let server_handle = server.spawn_for_test().await.unwrap();

    let client = NetworkAuthorityClient::connect(
        server_handle.address(),
        authority_state
            .config
            .network_key_pair()
            .public()
            .to_owned(),
    )
    .await
    .unwrap();
    (
        object_ids,
        gas_object_ids,
        authority_state,
        epoch_store,
        transfer_transaction,
        metrics,
        server_handle,
        client,
        vec![sender, sender_2],
        multisig_pk,
    )
}

async fn init_zklogin_transfer(
    authority_state: &Arc<AuthorityState>,
    object_id: ObjectID,
    gas_object_id: ObjectID,
    recipient: SuiAddress,
    sender: SuiAddress,
    pre_sign_mutations: impl FnOnce(&mut TransactionData),
    ephemeral_key: &Ed25519KeyPair,
    zklogin: &ZkLoginInputs,
) -> sui_types::message_envelope::Envelope<SenderSignedData, sui_types::crypto::EmptySignInfo> {
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let full_object_ref = object.compute_full_object_reference();
    let gas_object_ref = gas_object.compute_object_reference();
    let gas_budget = rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER;
    let mut data = TransactionData::new_transfer(
        recipient,
        full_object_ref,
        sender,
        gas_object_ref,
        gas_budget,
        rgp,
    );
    pre_sign_mutations(&mut data);
    let mut tx = to_sender_signed_transaction(data, ephemeral_key);
    let GenericSignature::Signature(signature) =
        tx.data_mut_for_testing().tx_signatures_mut_for_testing()[0].clone()
    else {
        panic!();
    };
    let authenticator = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        zklogin.clone(),
        2,
        signature,
    ));
    tx.data_mut_for_testing().tx_signatures_mut_for_testing()[0] = authenticator;
    tx
}

async fn sign_with_zklogin_inside_multisig(
    authority_state: &Arc<AuthorityState>,
    object_id: ObjectID,
    gas_object_id: ObjectID,
    recipient: SuiAddress,
    sender: SuiAddress,
    pre_sign_mutations: impl FnOnce(&mut TransactionData),
    ephemeral_key: &Ed25519KeyPair,
    zklogin: &ZkLoginInputs,
    max_epoch: u64,
    multisig_pk: MultiSigPublicKey,
) -> sui_types::message_envelope::Envelope<SenderSignedData, sui_types::crypto::EmptySignInfo> {
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let full_object_ref = object.compute_full_object_reference();
    let gas_object_ref = gas_object.compute_object_reference();
    let gas_budget = rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER;
    let mut data = TransactionData::new_transfer(
        recipient,
        full_object_ref,
        sender,
        gas_object_ref,
        gas_budget,
        rgp,
    );
    pre_sign_mutations(&mut data);
    let mut tx = to_sender_signed_transaction(data, ephemeral_key);
    let GenericSignature::Signature(signature) =
        tx.data_mut_for_testing().tx_signatures_mut_for_testing()[0].clone()
    else {
        panic!();
    };
    let multisig = MultiSig::combine(
        vec![GenericSignature::ZkLoginAuthenticator(
            ZkLoginAuthenticator::new(zklogin.clone(), max_epoch, signature),
        )],
        multisig_pk,
    )
    .unwrap();
    tx.data_mut_for_testing().tx_signatures_mut_for_testing()[0] =
        GenericSignature::MultiSig(multisig);
    tx
}

#[sim_test]
async fn zklogin_txn_fail_if_missing_jwk() {
    telemetry_subscribers::init_for_testing();

    // Initialize an authorty state with some objects under a zklogin address.
    let (skp, _eph_pk, zklogin) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];
    let ephemeral_key = match skp {
        SuiKeyPair::Ed25519(kp) => kp,
        _ => panic!(),
    };
    let sender = SuiAddress::try_from_unpadded(zklogin).unwrap();
    let recipient = dbg_addr(2);
    let objects: Vec<_> = (0..10).map(|_| (sender, ObjectID::random())).collect();
    let gas_objects: Vec<_> = (0..10).map(|_| (sender, ObjectID::random())).collect();
    let object_ids: Vec<_> = objects.iter().map(|(_, id)| *id).collect();
    let gas_object_ids: Vec<_> = gas_objects.iter().map(|(_, id)| *id).collect();
    let authority_state =
        init_state_with_ids(objects.into_iter().chain(gas_objects).collect::<Vec<_>>()).await;

    // Initialize an authenticator state with a Google JWK.
    let jwks = parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Google, true).unwrap();
    let epoch_store = authority_state.epoch_store_for_testing();
    epoch_store.update_authenticator_state(&AuthenticatorStateUpdate {
        epoch: 0,
        round: 0,
        new_active_jwks: jwks
            .into_iter()
            .map(|(jwk_id, jwk)| ActiveJwk {
                jwk_id,
                jwk,
                epoch: 0,
            })
            .collect(),
        authenticator_obj_initial_shared_version: 1.into(),
    });

    // Case 1: Submit a transaction with zklogin signature derived from a Twitch JWT should fail.
    let txn1 = init_zklogin_transfer(
        &authority_state,
        object_ids[2],
        gas_object_ids[2],
        recipient,
        sender,
        |_| {},
        ephemeral_key,
        zklogin,
    )
    .await;
    execute_transaction_assert_err(authority_state.clone(), txn1.clone(), object_ids.clone()).await;

    // Initialize an authenticator state with Twitch's kid as "nosuckkey".
    pub const BAD_JWK_BYTES: &[u8] = r#"{"keys":[{"alg":"RS256","e":"AQAB","kid":"nosuchkey","kty":"RSA","n":"6lq9MQ-q6hcxr7kOUp-tHlHtdcDsVLwVIw13iXUCvuDOeCi0VSuxCCUY6UmMjy53dX00ih2E4Y4UvlrmmurK0eG26b-HMNNAvCGsVXHU3RcRhVoHDaOwHwU72j7bpHn9XbP3Q3jebX6KIfNbei2MiR0Wyb8RZHE-aZhRYO8_-k9G2GycTpvc-2GBsP8VHLUKKfAs2B6sW3q3ymU6M0L-cFXkZ9fHkn9ejs-sqZPhMJxtBPBxoUIUQFTgv4VXTSv914f_YkNw-EjuwbgwXMvpyr06EyfImxHoxsZkFYB-qBYHtaMxTnFsZBr6fn8Ha2JqT1hoP7Z5r5wxDu3GQhKkHw","use":"sig"}]}"#.as_bytes();
    let jwks = parse_jwks(BAD_JWK_BYTES, &OIDCProvider::Twitch, true).unwrap();
    epoch_store.update_authenticator_state(&AuthenticatorStateUpdate {
        epoch: 0,
        round: 0,
        new_active_jwks: jwks
            .into_iter()
            .map(|(jwk_id, jwk)| ActiveJwk {
                jwk_id,
                jwk,
                epoch: 0,
            })
            .collect(),
        authenticator_obj_initial_shared_version: 1.into(),
    });

    // Case 2: Submit a transaction with zklogin signature derived from a Twitch JWT with kid "1" should fail.
    execute_transaction_assert_err(authority_state, txn1, object_ids).await;
}

#[sim_test]
async fn zk_multisig_test() {
    telemetry_subscribers::init_for_testing();

    // User generate a multisig account with no zklogin signer.
    let keys = sui_types::utils::keys();
    let pk1 = keys[0].public();
    let pk2 = keys[1].public();
    let pk3 = keys[2].public();
    let multisig_pk = MultiSigPublicKey::new(
        vec![pk1.clone(), pk2.clone(), pk3.clone()],
        vec![1, 1, 1],
        2,
    )
    .unwrap();
    let victim_addr = SuiAddress::from(&multisig_pk);

    let recipient = dbg_addr(2);
    let object_id = ObjectID::random();
    let gas_object_id = ObjectID::random();
    let authority_state =
        init_state_with_ids(vec![(victim_addr, object_id), (victim_addr, gas_object_id)]).await;

    let jwks = parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true).unwrap();
    let epoch_store = authority_state.epoch_store_for_testing();
    epoch_store.update_authenticator_state(&AuthenticatorStateUpdate {
        epoch: 0,
        round: 0,
        new_active_jwks: jwks
            .into_iter()
            .map(|(jwk_id, jwk)| ActiveJwk {
                jwk_id,
                jwk,
                epoch: 0,
            })
            .collect(),
        authenticator_obj_initial_shared_version: 1.into(),
    });

    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();

    let data = TransactionData::new_transfer(
        recipient,
        object.compute_full_object_reference(),
        victim_addr,
        gas_object.compute_object_reference(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // Step 1. construct 2 zklogin signatures
    let test_vectors =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1..];
    let mut zklogin_sigs = vec![];
    for (kp, _pk_zklogin, inputs) in test_vectors {
        let intent_message = IntentMessage::new(Intent::sui_transaction(), data.clone());
        let eph_sig = Signature::new_secure(&intent_message, kp);
        let zklogin_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
            inputs.clone(),
            2,
            eph_sig,
        ));
        zklogin_sigs.push(zklogin_sig);
    }

    // Step 2. Construct the fake multisig with the zklogin signatures.
    let multisig = MultiSig::insecure_new(
        vec![
            zklogin_sigs[0].clone().to_compressed().unwrap(),
            zklogin_sigs[1].clone().to_compressed().unwrap(),
        ], // zklogin sigs
        3,
        multisig_pk,
    );
    let generic_sig = GenericSignature::MultiSig(multisig);
    let transfer_transaction = Transaction::from_generic_sig_data(data, vec![generic_sig]);

    execute_transaction_assert_err(authority_state, transfer_transaction, vec![object_id]).await;
}

/// Builds a validator, and a function that builds a transfer from a 2-of-3 multisig over
/// `keys()` given the indices of the signing members and the bitmap.
async fn multisig_count_test_setup(
    protocol_config: ProtocolConfig,
) -> (Arc<AuthorityState>, impl Fn(&[usize], u16) -> Transaction) {
    let keys = sui_types::utils::keys();
    let multisig_pk = MultiSigPublicKey::new(
        keys.iter().map(|kp| kp.public()).collect(),
        vec![1, 1, 1],
        2,
    )
    .unwrap();
    let sender = SuiAddress::from(&multisig_pk);
    let object_id = ObjectID::random();
    let gas_object_id = ObjectID::random();
    let authority_state = TestAuthorityBuilder::new()
        .with_protocol_config(protocol_config)
        .build()
        .await;
    for id in [object_id, gas_object_id] {
        authority_state.insert_genesis_object(Object::with_id_owner_for_testing(id, sender));
    }
    let rgp = authority_state.reference_gas_price_for_testing().unwrap();
    let object = authority_state.get_object(&object_id).unwrap();
    let gas_object = authority_state.get_object(&gas_object_id).unwrap();
    let data = TransactionData::new_transfer(
        dbg_addr(2),
        object.compute_full_object_reference(),
        sender,
        gas_object.compute_object_reference(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );
    let intent_message = IntentMessage::new(Intent::sui_transaction(), data.clone());
    let sigs: Vec<_> = keys
        .iter()
        .map(|kp| {
            GenericSignature::from(Signature::new_secure(&intent_message, kp))
                .to_compressed()
                .unwrap()
        })
        .collect();
    let transaction = move |members: &[usize], bitmap| {
        Transaction::from_generic_sig_data(
            data.clone(),
            vec![GenericSignature::MultiSig(MultiSig::insecure_new(
                members.iter().map(|i| sigs[*i].clone()).collect(),
                bitmap,
                multisig_pk.clone(),
            ))],
        )
    };
    (authority_state, transaction)
}

#[sim_test]
async fn test_multisig_signature_count_must_match_bitmap() {
    let (authority_state, transaction) = multisig_count_test_setup(
        ProtocolConfig::get_for_version(ProtocolVersion::new(148), Chain::Mainnet),
    )
    .await;

    // The bitmap marks two members, and a third signature follows theirs.
    let err =
        handle_transaction_for_test(&authority_state, transaction(&[0, 1, 2], 0b011)).unwrap_err();
    assert!(
        err.to_string()
            .contains("Multisig signature count 3 does not match bitmap member count 2"),
        "{err}"
    );
    // The bitmap marks two members, and only one of them signed.
    let err = handle_transaction_for_test(&authority_state, transaction(&[0], 0b011)).unwrap_err();
    assert!(
        err.to_string()
            .contains("Multisig signature count 1 does not match bitmap member count 2"),
        "{err}"
    );

    handle_transaction_for_test(&authority_state, transaction(&[0, 1], 0b011)).unwrap();
}

/// Before the flag, verification pairs signatures with bitmap members as it always did, and
/// reports the mismatch through `debug_fatal`, which panics in tests.
// `debug_fatal` panics only when debug assertions are on.
#[cfg(debug_assertions)]
#[tokio::test]
#[should_panic(
    expected = "zip_debug_eq: second iterator shorter than first (created at crates/sui-types/src/multisig.rs"
)]
async fn test_multisig_signature_count_unchecked_before_protocol_version_148() {
    let (authority_state, transaction) = multisig_count_test_setup(
        ProtocolConfig::get_for_version(ProtocolVersion::new(147), Chain::Unknown),
    )
    .await;
    let _ = handle_transaction_for_test(&authority_state, transaction(&[0, 1, 2], 0b011));
}

async fn execute_transaction_assert_err(
    authority_state: Arc<AuthorityState>,
    txn: Transaction,
    object_ids: Vec<ObjectID>,
) {
    let err = handle_transaction_for_test(&authority_state, txn);

    assert!(dbg!(err).is_err());

    check_locks(authority_state.clone(), object_ids).await;
}
#[test]
fn sender_signed_data_serialized_intent() {
    let mut txn = SenderSignedData::new(
        TransactionData::new_transfer(
            SuiAddress::default(),
            FullObjectRef::from_fastpath_ref(random_object_ref()),
            SuiAddress::default(),
            random_object_ref(),
            0,
            0,
        ),
        vec![],
    );

    assert_eq!(txn.intent_message().intent, Intent::sui_transaction());

    // deser fails when intent is wrong
    let mut bytes = bcs::to_bytes(txn.inner()).unwrap();
    bytes[0] = 1; // set invalid intent
    let e = bcs::from_bytes::<SenderSignedTransaction>(&bytes).unwrap_err();
    assert!(e.to_string().contains("invalid Intent for Transaction"));

    // ser fails when intent is wrong
    txn.inner_mut().intent_message.intent.scope = IntentScope::TransactionEffects;
    let e = bcs::to_bytes(txn.inner()).unwrap_err();
    assert!(e.to_string().contains("invalid Intent for Transaction"));
}

#[test]
fn test_gas_payment_limit_check() {
    let mut protocol_config =
        ProtocolConfig::get_for_version(ProtocolVersion::max(), Chain::Unknown);
    protocol_config.set_correct_gas_payment_limit_check_for_testing(false);
    protocol_config.set_max_gas_payment_objects_for_testing(1);

    let recipient = dbg_addr(2);

    let (sender, _): (_, AccountKeyPair) = get_key_pair();
    let gas_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);
    let input_object = Object::with_id_owner_for_testing(ObjectID::random(), sender);

    let input_object_ref = input_object.compute_full_object_reference();

    // need to construct tx before authority, so we have to hardcode rgp
    let rgp = 1000;

    let data = TransactionData::new_transfer(
        recipient,
        input_object_ref,
        sender,
        gas_object.compute_object_reference(),
        rgp * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        rgp,
    );

    // 1 < 1 is false
    protocol_config.set_correct_gas_payment_limit_check_for_testing(false);
    protocol_config.set_max_gas_payment_objects_for_testing(1);
    assert!(
        data.validity_check(&TxValidityCheckContext::from_cfg_for_testing(
            &protocol_config
        ))
        .unwrap_err()
        .to_string()
        .contains("maximum number of gas payment objects")
    );

    // 1 < 2 is true
    protocol_config.set_correct_gas_payment_limit_check_for_testing(false);
    protocol_config.set_max_gas_payment_objects_for_testing(2);
    assert!(
        data.validity_check(&TxValidityCheckContext::from_cfg_for_testing(
            &protocol_config
        ))
        .is_ok()
    );

    // 1 <= 1 is true
    protocol_config.set_correct_gas_payment_limit_check_for_testing(true);
    protocol_config.set_max_gas_payment_objects_for_testing(1);
    assert!(
        data.validity_check(&TxValidityCheckContext::from_cfg_for_testing(
            &protocol_config
        ))
        .is_ok()
    );
}

#[sim_test]
async fn test_shared_object_v2_denied() {
    // Create test setup with sender and gas objects
    let (sender, keypair): (_, AccountKeyPair) = get_key_pair();
    let gas_objects = create_gas_objects(2, sender);

    // Create an authority
    let authority = TestAuthorityBuilder::new()
        .with_reference_gas_price(1000)
        .build()
        .await;

    // Insert genesis objects
    authority.insert_genesis_objects(&gas_objects);

    // Publish the object_basics package
    let (authority, package) = publish_object_basics(authority).await;

    // Create a shared object
    let shared_object = {
        let effects = call_move_(
            &authority,
            None,
            &gas_objects[0].id(),
            &sender,
            &keypair,
            &package.0,
            "object_basics",
            "share",
            vec![],
            vec![],
        )
        .await
        .unwrap();

        effects.status().unwrap();
        let shared_object_id = effects.created()[0].0.0;
        authority.get_object(&shared_object_id).unwrap()
    };

    let initial_shared_version = shared_object.version();

    // Create a NetworkAuthorityClient for testing
    let server = AuthorityServer::new_for_test(authority.clone());
    let server_handle = server.spawn_for_test().await.unwrap();
    let _client = NetworkAuthorityClient::connect(
        server_handle.address(),
        authority.config.network_key_pair().public().to_owned(),
    )
    .await
    .unwrap();

    // Test 1: Normal transaction with SharedObject should work
    {
        let mut builder = ProgrammableTransactionBuilder::new();
        builder
            .input(CallArg::Object(ObjectArg::SharedObject {
                id: shared_object.id(),
                initial_shared_version,
                mutability: SharedObjectMutability::Mutable,
            }))
            .unwrap();
        builder
            .input(CallArg::Pure(bcs::to_bytes(&42u64).unwrap()))
            .unwrap();
        builder.command(Command::move_call(
            package.0,
            Identifier::new("object_basics").unwrap(),
            Identifier::new("set_value").unwrap(),
            vec![],
            vec![Argument::Input(0), Argument::Input(1)],
        ));

        let rgp = authority.reference_gas_price_for_testing().unwrap();
        let data = TransactionData::new_programmable(
            sender,
            vec![gas_objects[1].compute_object_reference()],
            builder.finish(),
            rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
            rgp,
        );

        let transaction = to_sender_signed_transaction(data, &keypair);

        // This should succeed
        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let verified_tx = epoch_store
            .verify_transaction_require_no_aliases(transaction)
            .unwrap();
        let response = authority.handle_vote_transaction(&epoch_store, verified_tx.into_tx());

        assert!(
            response.is_ok(),
            "Normal shared object transaction should succeed"
        );
    }

    // Test 2: Transaction with NonExclusiveWrite should be rejected during validation
    {
        // Create a programmable transaction manually to bypass builder validation
        let pt = ProgrammableTransaction {
            inputs: vec![
                CallArg::Object(ObjectArg::SharedObject {
                    id: shared_object.id(),
                    initial_shared_version,
                    mutability: SharedObjectMutability::NonExclusiveWrite,
                }),
                CallArg::Pure(bcs::to_bytes(&42u64).unwrap()),
            ],
            commands: vec![Command::move_call(
                package.0,
                Identifier::new("object_basics").unwrap(),
                Identifier::new("set_value").unwrap(),
                vec![],
                vec![Argument::Input(0), Argument::Input(1)],
            )],
        };

        let rgp = authority.reference_gas_price_for_testing().unwrap();
        let data = TransactionData::new_programmable(
            sender,
            vec![gas_objects[1].compute_object_reference()],
            pt,
            rgp * TEST_ONLY_GAS_UNIT_FOR_OBJECT_BASICS,
            rgp,
        );

        let transaction = to_sender_signed_transaction(data, &keypair);

        // Try to verify the transaction - this should fail at validity check
        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = transaction.validity_check(&epoch_store.tx_validity_check_context());

        assert!(
            result.is_err(),
            "Transaction with NonExclusiveWrite should fail validity check"
        );

        if let Err(e) = result {
            // Check that the error is a UserInputError about SharedObject
            match e.as_inner() {
                SuiErrorKind::UserInputError { error } => match error {
                    UserInputError::Unsupported(msg) => {
                        assert!(
                            msg.contains("NonExclusiveWrite"),
                            "Expected error about NonExclusiveWrite, got: {}",
                            msg
                        );
                    }
                    _ => panic!("Expected UserInputError::Unsupported, got: {:?}", error),
                },
                _ => panic!("Expected SuiError::UserInputError, got: {:?}", e),
            }
        }
    }

    // Clean up
    drop(server_handle);
}

// ============================================================================
// Gasless transaction input validation tests
// ============================================================================

mod gasless_input_tests {
    use super::*;
    use move_core_types::account_address::AccountAddress;
    use move_core_types::language_storage::TypeTag;
    use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
    use sui_types::base_types::{ObjectDigest, SequenceNumber};
    use sui_types::digests::{ChainIdentifier, CheckpointDigest};
    use sui_types::passkey_authenticator::PasskeyAuthenticator;
    use sui_types::transaction::{
        FundsWithdrawalArg, GasData, ProgrammableMoveCall, TransactionDataV1, TransactionExpiration,
    };
    use sui_types::type_input::TypeInput;

    fn test_token() -> TypeTag {
        TypeTag::Struct(Box::new(move_core_types::language_storage::StructTag {
            address: AccountAddress::from_hex_literal("0xabc").unwrap(),
            module: Identifier::new("usdc").unwrap(),
            name: Identifier::new("USDC").unwrap(),
            type_params: vec![],
        }))
    }

    fn send_funds_call(type_arg: TypeTag) -> Command {
        Command::MoveCall(Box::new(ProgrammableMoveCall {
            package: SUI_FRAMEWORK_PACKAGE_ID,
            module: "balance".to_string(),
            function: "send_funds".to_string(),
            type_arguments: vec![TypeInput::from(type_arg)],
            arguments: vec![Argument::Input(0), Argument::Input(1)],
        }))
    }

    fn build_gasless_transaction(
        sender: SuiAddress,
        pt: ProgrammableTransaction,
        chain: ChainIdentifier,
    ) -> TransactionData {
        TransactionData::V1(TransactionDataV1 {
            kind: TransactionKind::ProgrammableTransaction(pt),
            sender,
            gas_data: GasData {
                payment: vec![],
                owner: sender,
                price: 0,
                budget: 0,
            },
            expiration: TransactionExpiration::ValidDuring {
                min_epoch: Some(0),
                max_epoch: Some(0),
                min_timestamp: None,
                max_timestamp: None,
                chain,
                nonce: 0,
            },
        })
    }

    fn build_pt_with_inputs(
        inputs: Vec<CallArg>,
        commands: Vec<Command>,
    ) -> ProgrammableTransaction {
        ProgrammableTransaction { inputs, commands }
    }

    async fn setup_gasless_authority(
        config_cb: impl Fn(&mut ProtocolConfig),
    ) -> (
        Arc<AuthorityState>,
        SuiAddress,
        AccountKeyPair,
        ChainIdentifier,
    ) {
        let (sender, keypair): (_, AccountKeyPair) = get_key_pair();
        let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
        config.enable_gasless_for_testing();
        config.set_gasless_allowed_token_types_for_testing(vec![(
            "0x0000000000000000000000000000000000000000000000000000000000000abc::usdc::USDC"
                .to_string(),
            0,
        )]);
        config_cb(&mut config);

        let authority = TestAuthorityBuilder::new()
            .with_protocol_config(config)
            .build()
            .await;
        let chain = authority.epoch_store_for_testing().get_chain_identifier();
        (authority, sender, keypair, chain)
    }

    #[sim_test]
    async fn test_gasless_unused_object_input_rejected() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|_| {}).await;

        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
            CallArg::Object(ObjectArg::ImmOrOwnedObject((
                ObjectID::ZERO,
                SequenceNumber::new(),
                ObjectDigest::MIN,
            ))),
        ];
        let pt = build_pt_with_inputs(inputs, vec![send_funds_call(test_token())]);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(result.is_err(), "Expected error for unused Object input");
        let err = result.unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("unused") || err_str.contains("Object"),
            "Expected error about unused Object, got: {err_str}"
        );
    }

    #[sim_test]
    async fn test_gasless_unused_funds_withdrawal_input_rejected() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|_| {}).await;

        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
            CallArg::FundsWithdrawal(FundsWithdrawalArg::balance_from_sender(100, test_token())),
        ];
        let pt = build_pt_with_inputs(inputs, vec![send_funds_call(test_token())]);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(
            result.is_err(),
            "Expected error for unused FundsWithdrawal input"
        );
        let err = result.unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("unused") || err_str.contains("FundsWithdrawal"),
            "Expected error about unused FundsWithdrawal, got: {err_str}"
        );
    }

    #[sim_test]
    async fn test_gasless_too_many_unused_pure_inputs_rejected() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|config| {
            config.set_gasless_max_unused_inputs_for_testing(1);
        })
        .await;

        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
            CallArg::Pure(bcs::to_bytes(&42u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&43u64).unwrap()),
        ];
        let pt = build_pt_with_inputs(inputs, vec![send_funds_call(test_token())]);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(
            result.is_err(),
            "Expected error for too many unused Pure inputs"
        );
        let err = result.unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("unused") && err_str.contains("Pure"),
            "Expected error about unused Pure inputs, got: {err_str}"
        );
    }

    #[sim_test]
    async fn test_gasless_pure_input_too_large_rejected() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|config| {
            config.set_gasless_max_pure_input_bytes_for_testing(10);
        })
        .await;

        let large_bytes = vec![0u8; 20];
        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
            CallArg::Pure(large_bytes),
        ];
        let pt = build_pt_with_inputs(inputs, vec![send_funds_call(test_token())]);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(result.is_err(), "Expected error for Pure input too large");
        let err = result.unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("bytes"),
            "Expected error about input size, got: {err_str}"
        );
    }

    #[sim_test]
    async fn test_gasless_unused_pure_inputs_within_limit_succeeds() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|config| {
            config.set_gasless_max_unused_inputs_for_testing(2);
        })
        .await;

        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
            CallArg::Pure(bcs::to_bytes(&42u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&43u64).unwrap()),
        ];
        let pt = build_pt_with_inputs(inputs, vec![send_funds_call(test_token())]);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(
            result.is_ok(),
            "Expected success with unused inputs within limit, got: {:?}",
            result
        );
    }

    #[sim_test]
    async fn test_gasless_tx_within_size_limit_succeeds() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|_| {}).await;

        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
        ];
        let pt = build_pt_with_inputs(inputs, vec![send_funds_call(test_token())]);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(
            result.is_ok(),
            "Small gasless tx should pass size check, got: {:?}",
            result
        );
    }

    fn small_gasless_pt() -> ProgrammableTransaction {
        let inputs = vec![
            CallArg::Pure(bcs::to_bytes(&100u64).unwrap()),
            CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()),
        ];
        build_pt_with_inputs(inputs, vec![send_funds_call(test_token())])
    }

    const GASLESS_DATA_ERROR: &str = "gasless transaction data size exceeded";
    const GASLESS_SIGNATURES_ERROR: &str = "gasless transaction signatures size exceeded";
    const GASLESS_COMBINED_ERROR: &str = "gasless transaction size exceeded";

    fn small_gasless_tx(num_signatures: usize) -> Transaction {
        let (sender, keypair): (_, AccountKeyPair) = get_key_pair();
        let chain = ChainIdentifier::from(CheckpointDigest::default());
        let mut tx_data = build_gasless_transaction(sender, small_gasless_pt(), chain);
        if num_signatures > 1 {
            tx_data.gas_data_mut().owner = dbg_addr(1);
        }
        let signature = to_sender_signed_transaction(tx_data.clone(), &keypair)
            .data()
            .tx_signatures()[0]
            .clone();
        Transaction::from_generic_sig_data(tx_data, vec![signature; num_signatures])
    }

    fn padded_passkey_signature(tx_data: &TransactionData, padding: usize) -> GenericSignature {
        let keypair = SuiKeyPair::Secp256r1(get_key_pair().1);
        let message = IntentMessage::new(Intent::sui_transaction(), tx_data.clone());
        let client_data_json = format!(
            r#"{{"type":"webauthn.get","challenge":"{}","origin":"{}"}}"#,
            "A".repeat(43),
            "a".repeat(padding),
        );
        GenericSignature::PasskeyAuthenticator(
            PasskeyAuthenticator::new_for_testing(
                vec![],
                client_data_json,
                Signature::new_secure(&message, &keypair),
            )
            .unwrap(),
        )
    }

    /// `None` for the signatures limit selects the combined limit of earlier protocol versions.
    fn check_gasless_size(
        tx: &Transaction,
        tx_limit: u64,
        signatures_limit: Option<u64>,
    ) -> Result<(), String> {
        let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
        config.enable_gasless_for_testing();
        config.set_gasless_allowed_token_types_for_testing(vec![(
            test_token().to_canonical_string(true),
            0,
        )]);
        config.set_gasless_max_tx_size_bytes_for_testing(tx_limit);
        match signatures_limit {
            Some(limit) => config.set_gasless_max_signatures_size_bytes_for_testing(limit),
            None => config.disable_gasless_max_signatures_size_bytes_for_testing(),
        }
        tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(&config))
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    #[track_caller]
    fn assert_size_error(result: Result<(), String>, expected: &str) {
        let err = result.unwrap_err();
        assert!(err.contains(expected), "expected {expected:?}, got: {err}");
    }

    // The sponsored case has two signatures, which share the signatures limit.
    #[test]
    fn test_gasless_data_and_signatures_limits() {
        for num_signatures in [1, 2] {
            let tx = small_gasless_tx(num_signatures);
            let data = bcs::serialized_size(tx.data().transaction_data()).unwrap() as u64;
            let signatures = bcs::serialized_size(tx.data().tx_signatures()).unwrap() as u64;

            check_gasless_size(&tx, data, Some(signatures)).unwrap();
            assert_size_error(
                check_gasless_size(&tx, data - 1, Some(signatures)),
                GASLESS_DATA_ERROR,
            );
            assert_size_error(
                check_gasless_size(&tx, data, Some(signatures - 1)),
                GASLESS_SIGNATURES_ERROR,
            );
        }
    }

    #[test]
    fn test_gasless_combined_limit_without_signatures_limit() {
        let tx = small_gasless_tx(1);
        let total = tx.data().serialized_size().unwrap() as u64;

        check_gasless_size(&tx, total, None).unwrap();
        assert_size_error(
            check_gasless_size(&tx, total - 1, None),
            GASLESS_COMBINED_ERROR,
        );
    }

    #[test]
    fn test_padded_passkey_signature_rejected_only_if_gasless() {
        const LIMIT: u64 = 16 * 1024;
        let chain = ChainIdentifier::from(CheckpointDigest::default());
        let mut tx_data = build_gasless_transaction(dbg_addr(1), small_gasless_pt(), chain);

        let signature = padded_passkey_signature(&tx_data, LIMIT as usize);
        let tx = Transaction::from_generic_sig_data(tx_data.clone(), vec![signature]);
        assert_size_error(
            check_gasless_size(&tx, LIMIT, Some(LIMIT)),
            GASLESS_SIGNATURES_ERROR,
        );

        tx_data.gas_data_mut().price = 1000;
        tx_data.gas_data_mut().budget = 10_000_000;
        let signature = padded_passkey_signature(&tx_data, LIMIT as usize);
        let tx = Transaction::from_generic_sig_data(tx_data, vec![signature]);
        check_gasless_size(&tx, LIMIT, Some(LIMIT)).unwrap();
    }

    #[sim_test]
    async fn test_gasless_tx_exceeding_size_limit_rejected() {
        let (authority, sender, keypair, chain) = setup_gasless_authority(|_| {}).await;

        // Build a valid gasless tx whose data exceeds the limit: ~120 send_funds calls
        // (each ~150 bytes serialized) push it past 16 KiB.
        let num_sends = 120;
        let token = test_token();
        let mut inputs: Vec<CallArg> = Vec::new();
        let mut commands: Vec<Command> = Vec::new();

        for i in 0..num_sends {
            let amount_idx = (i * 2) as u16;
            let recipient_idx = (i * 2 + 1) as u16;
            inputs.push(CallArg::Pure(bcs::to_bytes(&100u64).unwrap()));
            inputs.push(CallArg::Pure(bcs::to_bytes(&SuiAddress::ZERO).unwrap()));
            commands.push(Command::MoveCall(Box::new(ProgrammableMoveCall {
                package: SUI_FRAMEWORK_PACKAGE_ID,
                module: "balance".to_string(),
                function: "send_funds".to_string(),
                type_arguments: vec![TypeInput::from(token.clone())],
                arguments: vec![Argument::Input(amount_idx), Argument::Input(recipient_idx)],
            })));
        }

        let pt = build_pt_with_inputs(inputs, commands);
        let tx_data = build_gasless_transaction(sender, pt, chain);
        let tx = to_sender_signed_transaction(tx_data, &keypair);

        let epoch_store = authority.load_epoch_store_one_call_per_task();
        let result = tx.validity_check(&epoch_store.tx_validity_check_context());

        assert!(result.is_err(), "Oversized gasless tx should be rejected");
        let err_str = result.unwrap_err().to_string();
        assert!(
            err_str.contains("gasless transaction data size exceeded"),
            "Expected gasless size limit error, got: {err_str}"
        );
    }
}
