// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::RpcStatusExt;
use fastcrypto::ed25519::Ed25519KeyPair;
use fastcrypto::traits::KeyPair;
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use fastcrypto_zkp::bn254::zk_login::ZkLoginInputs;
use rand::SeedableRng;
use rand::rngs::StdRng;
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
use sui_keys::keystore::AccountKeystore;
use sui_macros::sim_test;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::proto::google::rpc::BadRequest;
use sui_rpc::proto::sui::rpc::v2::ActiveJwk;
use sui_rpc::proto::sui::rpc::v2::Bcs;
use sui_rpc::proto::sui::rpc::v2::UserSignature;
use sui_rpc::proto::sui::rpc::v2::VerifySignatureRequest;
use sui_rpc::proto::sui::rpc::v2::VerifySignatureResponse;
use sui_rpc::proto::sui::rpc::v2::signature_verification_service_client::SignatureVerificationServiceClient;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::address_alias::get_address_alias_state_obj_initial_shared_version;
use sui_types::base_types::{ObjectDigest, ObjectID, SequenceNumber, SuiAddress};
use sui_types::crypto::{PublicKey, Signature, SuiKeyPair, get_key_pair};
use sui_types::effects::{TransactionEffects, TransactionEffectsAPI};
use sui_types::multisig::{MultiSig, MultiSigPublicKey};
use sui_types::object::Owner;
use sui_types::signature::GenericSignature;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::transaction::{CallArg, ObjectArg, SharedObjectMutability, TransactionData};
use sui_types::utils::{
    PINNED_PROOF_ADDRESS_SEED, PINNED_V1_JWK_ID_JSON, PINNED_V1_PROOF_JSON,
    load_zklogin_v2_test_vector,
};
use sui_types::zk_login_authenticator::{ZkLoginAuthenticator, ZkLoginWithEnclave};
use sui_types::{SUI_ADDRESS_ALIAS_STATE_OBJECT_ID, SUI_FRAMEWORK_PACKAGE_ID};
use test_cluster::{TestCluster, TestClusterBuilder};
use tonic::transport::Channel;

#[sim_test]
async fn test_verify_signature_zklogin() -> Result<(), anyhow::Error> {
    if sui_simulator::has_mainnet_protocol_config_override() {
        return Ok(());
    }

    // The pinned V2 test vector uses max_epoch = 10 at epoch 0.
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_zklogin_v2_max_epoch_upper_bound_delta_for_testing(Some(10));
        config
    });

    verify_signature_zklogin().await
}

#[sim_test]
async fn test_verify_signature_zklogin_with_v2_disabled() -> Result<(), anyhow::Error> {
    if sui_simulator::has_mainnet_protocol_config_override() {
        return Ok(());
    }

    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_zklogin_v2_auth_for_testing(false);
        config.set_zklogin_v2_max_epoch_upper_bound_delta_for_testing(Some(10));
        config
    });

    verify_signature_zklogin().await
}

#[sim_test]
async fn test_verify_signature_mldsa65() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let mut client = SignatureVerificationServiceClient::connect(test_cluster.rpc_url().to_owned())
        .await
        .unwrap();

    let kp = SuiKeyPair::MLDSA65(MLDSA65KeyPair::generate(&mut rand::thread_rng()));
    let address = SuiAddress::from(&kp.public());
    let personal_message = PersonalMessage {
        message: b"hello".to_vec(),
    };
    let intent_msg = IntentMessage::new(Intent::personal_message(), personal_message.clone());
    let signature = GenericSignature::Signature(Signature::new_secure(&intent_msg, &kp));

    let verify = |message: Vec<u8>, signature: &GenericSignature, address: Option<SuiAddress>| {
        let mut request = VerifySignatureRequest::default();
        request.message = Some(Bcs::from(message));
        request.signature = Some({
            let mut proto = UserSignature::default();
            proto.bcs = Some(Bcs::from(signature.as_ref().to_owned()));
            proto
        });
        request.address = address.map(|a| a.to_string());
        request
    };
    let message = bcs::to_bytes(&personal_message).unwrap();

    let response = client
        .verify_signature(verify(message.clone(), &signature, Some(address)))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.is_valid, Some(true), "{:?}", response.reason);

    let other_message = PersonalMessage {
        message: b"other".to_vec(),
    };
    let response = client
        .verify_signature(verify(
            bcs::to_bytes(&other_message).unwrap(),
            &signature,
            None,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.is_valid, Some(false));
    assert!(response.reason.is_some());

    // A hybrid committee: both members sign, the ML-DSA member verifies too.
    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let multisig_pk =
        MultiSigPublicKey::new(vec![kp.public(), ed_kp.public()], vec![1, 1], 2).unwrap();
    let multisig_address = SuiAddress::from(&multisig_pk);
    let ed_signature: GenericSignature = Signature::new_secure(&intent_msg, &ed_kp).into();
    let multisig = GenericSignature::MultiSig(
        MultiSig::combine(
            vec![signature.clone(), ed_signature.clone()],
            multisig_pk.clone(),
        )
        .unwrap(),
    );
    let other_intent = IntentMessage::new(Intent::personal_message(), other_message);
    let wrong_mldsa_signature = Signature::new_secure(&other_intent, &kp).into();
    let invalid_multisig = GenericSignature::MultiSig(
        MultiSig::combine(
            vec![wrong_mldsa_signature, ed_signature.clone()],
            multisig_pk.clone(),
        )
        .unwrap(),
    );
    let partial_multisig = GenericSignature::MultiSig(
        MultiSig::combine(vec![ed_signature.clone()], multisig_pk).unwrap(),
    );
    let other_committee =
        MultiSigPublicKey::new(vec![kp.public(), ed_kp.public()], vec![1, 1], 1).unwrap();
    let other_committee_address = SuiAddress::from(&other_committee);
    let other_multisig = GenericSignature::MultiSig(
        MultiSig::combine(vec![ed_signature.clone()], other_committee).unwrap(),
    );
    for (signature, address) in [
        (&multisig, multisig_address),
        (&other_multisig, other_committee_address),
    ] {
        let response = client
            .verify_signature(verify(message.clone(), signature, Some(address)))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.is_valid, Some(true), "{response:?}");
    }

    let owner = test_cluster.get_address_0();
    let aliases = enable_address_aliases(&test_cluster, owner).await;
    let authorized_checks = [
        (&signature, true),
        (&multisig, true),
        (&invalid_multisig, false),
        (&partial_multisig, false),
        (&other_multisig, false),
        (&ed_signature, false),
    ];
    let revoked_checks = [(&signature, false), (&multisig, false)];
    for (authorized, checks) in [
        (
            vec![owner, address, multisig_address],
            authorized_checks.as_slice(),
        ),
        (vec![owner], revoked_checks.as_slice()),
    ] {
        let effects = call_address_alias(
            &test_cluster,
            owner,
            "replace_all",
            aliases,
            vec![CallArg::Pure(bcs::to_bytes(&authorized).unwrap())],
        )
        .await;
        assert!(effects.status().is_ok(), "{:?}", effects.status());
        for &(signature, expected_validity) in checks {
            let response =
                verify_with_aliases(&mut client, &message, signature, Some(owner), Some(true))
                    .await
                    .unwrap();
            assert_eq!(
                (response.is_valid, response.address_aliases_checked),
                (Some(expected_validity), Some(true)),
                "{response:?}",
            );
        }
    }
}

#[sim_test]
async fn test_verify_signature_secp384r1() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let mut client = SignatureVerificationServiceClient::connect(test_cluster.rpc_url().to_owned())
        .await
        .unwrap();

    let kp = SuiKeyPair::Secp384r1(get_key_pair().1);
    let address = SuiAddress::from(&kp.public());
    let personal_message = PersonalMessage {
        message: b"hello".to_vec(),
    };
    let intent_msg = IntentMessage::new(Intent::personal_message(), personal_message.clone());
    let signature = GenericSignature::Signature(Signature::new_secure(&intent_msg, &kp));
    let message = bcs::to_bytes(&personal_message).unwrap();

    let other_message = PersonalMessage {
        message: b"other".to_vec(),
    };
    let other_intent = IntentMessage::new(Intent::personal_message(), other_message.clone());

    // A committee of a secp384r1 member and an ed25519 member, both of which must sign.
    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let multisig_pk =
        MultiSigPublicKey::new(vec![kp.public(), ed_kp.public()], vec![1, 1], 2).unwrap();
    let multisig_address = SuiAddress::from(&multisig_pk);
    let ed_signature: GenericSignature = Signature::new_secure(&intent_msg, &ed_kp).into();
    let multisig = GenericSignature::MultiSig(
        MultiSig::combine(
            vec![signature.clone(), ed_signature.clone()],
            multisig_pk.clone(),
        )
        .unwrap(),
    );
    let invalid_multisig = GenericSignature::MultiSig(
        MultiSig::combine(
            vec![
                Signature::new_secure(&other_intent, &kp).into(),
                ed_signature,
            ],
            multisig_pk,
        )
        .unwrap(),
    );

    let other_address = SuiAddress::from(&SuiKeyPair::Secp384r1(get_key_pair().1).public());
    let other_message = bcs::to_bytes(&other_message).unwrap();
    for (message, signature, address, expected_validity) in [
        (&message, &signature, address, true),
        (&other_message, &signature, address, false),
        (&message, &signature, other_address, false),
        (&message, &multisig, multisig_address, true),
        (&message, &invalid_multisig, multisig_address, false),
    ] {
        let mut request = VerifySignatureRequest::default();
        request.message = Some(Bcs::from(message.clone()));
        request.signature = Some({
            let mut proto = UserSignature::default();
            proto.bcs = Some(Bcs::from(signature.as_ref().to_owned()));
            proto
        });
        request.address = Some(address.to_string());
        let response = client.verify_signature(request).await.unwrap().into_inner();
        assert_eq!(
            response.is_valid,
            Some(expected_validity),
            "{:?}",
            response.reason
        );
    }
}

fn pinned_jwk(jwk: fastcrypto_zkp::bn254::zk_login::JWK) -> ActiveJwk {
    sui_types::authenticator_state::ActiveJwk {
        jwk_id: serde_json::from_str(PINNED_V1_JWK_ID_JSON).unwrap(),
        jwk,
        epoch: 0,
    }
    .into()
}

fn guardian_request(message: Bcs, signature: &GenericSignature) -> VerifySignatureRequest {
    let mut request = VerifySignatureRequest::default();
    request.message = Some(message);
    request.signature =
        Some(UserSignature::default().with_bcs(Bcs::from(signature.as_ref().to_vec())));
    request.address = Some(SuiAddress::try_from(signature).unwrap().to_string());
    request.jwks = vec![pinned_jwk(load_zklogin_v2_test_vector().3)];
    request
}

#[sim_test]
async fn test_verify_guardian_signature() -> anyhow::Result<()> {
    use sui_types::utils::{TestZkLoginGuardian, guardian_test_objects, make_transaction_data};

    if sui_simulator::has_mainnet_protocol_config_override() {
        return Ok(());
    }
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_zklogin_v2_max_epoch_upper_bound_delta_for_testing(Some(10));
        config
    });
    let guardian = TestZkLoginGuardian::new(7);
    let mut snapshot = guardian.snapshot();
    // A future scheme in an unrelated slot must not affect the referenced key.
    snapshot.active_enclave_public_keys[0] = Some(vec![0xff]);
    let cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .with_objects(guardian_test_objects(
            &snapshot.active_enclave_public_keys,
            1,
        ))
        .build()
        .await;
    let mut client =
        SignatureVerificationServiceClient::connect(cluster.rpc_url().to_owned()).await?;
    let tx = make_transaction_data(SuiAddress::from(&guardian.user_pk));
    let personal = PersonalMessage {
        message: b"guardian".to_vec(),
    };
    let personal_signature =
        guardian.sign_intent(&IntentMessage::new(Intent::personal_message(), &personal));
    let committee = MultiSigPublicKey::new(vec![guardian.user_pk.clone()], vec![1], 1)?;
    for (message, signature) in [
        (
            Bcs::from(bcs::to_bytes(&tx)?).with_name("TransactionData"),
            guardian.sign(&tx),
        ),
        (
            Bcs::from(bcs::to_bytes(&personal)?).with_name("PersonalMessage"),
            personal_signature,
        ),
    ] {
        let multi = MultiSig::combine(vec![signature.clone()], committee.clone())?;
        for sig in [signature, GenericSignature::MultiSig(multi)] {
            let response = client
                .verify_signature(guardian_request(message.clone(), &sig))
                .await?
                .into_inner();
            assert_eq!(response.is_valid, Some(true), "{response:?}");
            assert_eq!(response.reason, None);
        }
    }

    let signature = guardian.sign(&tx);
    let invalid = MultiSig::insecure_new(vec![signature.to_compressed()?], 0, committee);
    let mut request = guardian_request(
        Bcs::from(bcs::to_bytes(&tx)?).with_name("TransactionData"),
        &signature,
    );
    request.address = None;
    request.signature =
        Some(UserSignature::default().with_bcs(Bcs::from(invalid.as_ref().to_vec())));
    let response = client.verify_signature(request).await?.into_inner();
    assert_eq!(response.is_valid, Some(false));
    assert!(response.reason().contains("bitmap"), "{response:?}");
    Ok(())
}

#[sim_test]
async fn test_verify_guardian_signature_invalid_registry() -> anyhow::Result<()> {
    use sui_types::utils::{TestZkLoginGuardian, guardian_test_objects, make_transaction_data};

    if sui_simulator::has_mainnet_protocol_config_override() {
        return Ok(());
    }
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_zklogin_v2_max_epoch_upper_bound_delta_for_testing(Some(10));
        config
    });
    let guardian = TestZkLoginGuardian::new(7);
    let tx = make_transaction_data(SuiAddress::from(&guardian.user_pk));
    let request = guardian_request(
        Bcs::from(bcs::to_bytes(&tx)?).with_name("TransactionData"),
        &guardian.sign(&tx),
    );
    for (case, registry) in [
        ("missing", None),
        ("inactive", Some(None)),
        ("rotated", Some(Some(TestZkLoginGuardian::new(8).key))),
    ] {
        let mut builder = TestClusterBuilder::new().with_num_validators(1);
        if let Some(key) = registry {
            let mut snapshot = guardian.snapshot();
            snapshot.active_enclave_public_keys[guardian.index as usize] = key;
            builder = builder.with_objects(guardian_test_objects(
                &snapshot.active_enclave_public_keys,
                1,
            ));
        }
        let cluster = builder.build().await;
        let mut client =
            SignatureVerificationServiceClient::connect(cluster.rpc_url().to_owned()).await?;
        let response = client.verify_signature(request.clone()).await?.into_inner();
        assert_eq!(response.is_valid, Some(false), "{case}: {response:?}");
        assert!(!response.reason().is_empty(), "{case}: {response:?}");
    }
    Ok(())
}

async fn verify_signature_zklogin() -> Result<(), anyhow::Error> {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .with_epoch_duration_ms(10000)
        .with_default_jwks()
        .build()
        .await;
    test_cluster.wait_for_epoch(Some(1)).await;
    test_cluster.wait_for_authenticator_state_update().await;

    let mut client = SignatureVerificationServiceClient::connect(test_cluster.rpc_url().to_owned())
        .await
        .unwrap();

    // Construct a valid zkLogin transaction data, signature.
    let (kp, pk_zklogin, inputs) = &sui_types::utils::load_test_vectors(
        "../sui-types/src/unit_tests/zklogin_test_vectors.json",
    )[1];

    let zklogin_addr = (pk_zklogin).into();
    let rgp = test_cluster.get_reference_gas_price().await;
    let gas = test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), zklogin_addr)
        .await;

    let tx_data = TestTransactionBuilder::new(zklogin_addr, gas, rgp)
        .transfer_sui(None, SuiAddress::ZERO)
        .build();
    let msg = IntentMessage::new(Intent::sui_transaction(), tx_data.clone());
    let eph_sig = Signature::new_secure(&msg, kp);
    let generic_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        eph_sig.clone(),
    ));

    // construct all parameters for the query
    let message = Bcs::from(bcs::to_bytes(&tx_data).unwrap());
    let signature = Bcs::from(generic_sig.as_ref().to_owned());

    let response = client
        .verify_signature({
            let mut request = VerifySignatureRequest::default();
            request.message = Some(message.clone());
            request.signature = Some({
                let mut message = UserSignature::default();
                message.bcs = Some(signature.clone());
                message
            });
            request
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.is_valid, Some(true));
    assert_eq!(response.reason, None);

    // address checks pass
    let response = client
        .verify_signature({
            let mut request = VerifySignatureRequest::default();
            request.message = Some(message.clone());
            request.signature = Some({
                let mut message = UserSignature::default();
                message.bcs = Some(signature.clone());
                message
            });
            request.address = Some(zklogin_addr.to_string());
            request
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.is_valid, Some(true));
    assert_eq!(response.reason, None);

    // Both members of a 2-of-2 committee must verify, including the zkLogin member.
    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let multisig_pk =
        MultiSigPublicKey::new(vec![pk_zklogin.clone(), ed_kp.public()], vec![1, 1], 2)?;
    let multisig_address = SuiAddress::from(&multisig_pk);
    let ed_signature = GenericSignature::from(Signature::new_secure(&msg, &ed_kp));
    let multisig = MultiSig::combine(vec![generic_sig.clone(), ed_signature], multisig_pk)?;
    let multisig_request = VerifySignatureRequest::default()
        .with_message(message.clone())
        .with_signature(UserSignature::default().with_bcs(multisig.as_ref().to_vec()))
        .with_address(multisig_address.to_string());
    let response = client
        .verify_signature(multisig_request)
        .await?
        .into_inner();
    assert_eq!(response.is_valid, Some(true), "{response:?}");
    assert_eq!(response.reason, None);

    // SDK deserialization accepts a zero threshold, but native multisig validation rejects it.
    let invalid_multisig = MultiSig::insecure_new(
        multisig.get_sigs().to_vec(),
        multisig.get_bitmap(),
        MultiSigPublicKey::insecure_new(multisig.get_pk().pubkeys().clone(), 0),
    );
    let response = client
        .verify_signature(
            VerifySignatureRequest::default()
                .with_message(message.clone())
                .with_signature(
                    UserSignature::default().with_bcs(invalid_multisig.as_ref().to_vec()),
                ),
        )
        .await?
        .into_inner();
    assert_eq!(response.is_valid, Some(false));
    assert!(response.reason.is_some());

    // address checks fail
    let wrong_address = SuiAddress::random_for_testing_only();
    let response = client
        .verify_signature({
            let mut request = VerifySignatureRequest::default();
            request.message = Some(message.clone());
            request.signature = Some({
                let mut message = UserSignature::default();
                message.bcs = Some(signature.clone());
                message
            });
            request.address = Some(wrong_address.to_string());
            request
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.is_valid, Some(false));
    assert_eq!(
        response.reason,
        Some(format!(
            "provided address `{}` does not match derived address `{}`",
            wrong_address, zklogin_addr
        ))
    );

    // Use the same signature but a different message so force verification failure
    let response = client
        .verify_signature({
            let mut message = VerifySignatureRequest::default();
            message.message = Some(Bcs::from(bcs::to_bytes("some personal message").unwrap()));
            message.signature = Some({
                let mut message = UserSignature::default();
                message.bcs = Some(signature);
                message
            });
            message
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(response.is_valid, Some(false));
    assert!(response.reason.is_some());

    // Verify zklogin signatures carrying the pinned v1 and v2 circuit proofs, with the
    // matching test-issuer JWKs supplied in the request. Both proofs should verify regardless
    // of the network's circuit activation rules.
    let (v2_signer, v2_key, v2_inputs, v2_jwk) = load_zklogin_v2_test_vector();
    let jwks = vec![pinned_jwk(v2_jwk)];

    let sign_transaction = |address, signer: &SuiKeyPair| -> anyhow::Result<_> {
        let gas_ref = (ObjectID::random(), 1.into(), ObjectDigest::random());
        let tx_data = TransactionData::new_transfer_sui(
            SuiAddress::ZERO,
            address,
            Some(1),
            gas_ref,
            5_000_000,
            1000,
        );
        let msg = IntentMessage::new(Intent::sui_transaction(), &tx_data);
        let mut message = Bcs::from(bcs::to_bytes(&tx_data)?);
        message.name = Some("TransactionData".to_string());
        Ok((message, Signature::new_secure(&msg, signer)))
    };

    // The pinned v1 proof uses ephemeral key seed [0; 32] and max_epoch 10.
    let v1_inputs = ZkLoginInputs::from_json(PINNED_V1_PROOF_JSON, PINNED_PROOF_ADDRESS_SEED)?;
    let v1_signer = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])));
    let v1_address = SuiAddress::from(&PublicKey::from_zklogin_inputs(&v1_inputs)?);
    let (v1_message, v1_eph_sig) = sign_transaction(v1_address, &v1_signer)?;
    let v1_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        v1_inputs, 10, v1_eph_sig,
    ));

    let v2_address = SuiAddress::from(&v2_key);
    let (v2_message, v2_eph_sig) = sign_transaction(v2_address, &v2_signer)?;
    let v2_sig = GenericSignature::from(ZkLoginWithEnclave::new(v2_inputs, v2_eph_sig)?);

    for (message, generic_sig, address) in [
        (v1_message, v1_sig, v1_address),
        (v2_message, v2_sig, v2_address),
    ] {
        let signature = {
            let mut signature = UserSignature::default();
            signature.bcs = Some(Bcs::from(generic_sig.as_ref().to_owned()));
            signature
        };

        let response = client
            .verify_signature({
                let mut request = VerifySignatureRequest::default();
                request.message = Some(message);
                request.signature = Some(signature.clone());
                request.address = Some(address.to_string());
                request.jwks = jwks.clone();
                request
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.reason, None);
        assert_eq!(response.is_valid, Some(true));

        // The same signature over a different message must not verify.
        let response = client
            .verify_signature({
                let mut request = VerifySignatureRequest::default();
                request.message = Some(Bcs::from(bcs::to_bytes("some personal message")?));
                request.signature = Some(signature);
                request.jwks = jwks.clone();
                request
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.is_valid, Some(false));
        assert!(response.reason.is_some());
    }

    let owner = test_cluster.get_address_0();
    let aliases = enable_address_aliases(&test_cluster, owner).await;
    let effects = call_address_alias(
        &test_cluster,
        owner,
        "replace_all",
        aliases,
        vec![CallArg::Pure(bcs::to_bytes(&vec![
            owner,
            zklogin_addr,
            multisig_address,
        ])?)],
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());

    let personal_message = PersonalMessage {
        message: b"hello".to_vec(),
    };
    let personal_bytes = bcs::to_bytes(&personal_message)?;
    let personal_intent = IntentMessage::new(Intent::personal_message(), personal_message);
    let personal_signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&personal_intent, kp),
    ));

    let personal_ed_signature = Signature::new_secure(&personal_intent, &ed_kp).into();
    let personal_multisig = GenericSignature::MultiSig(MultiSig::combine(
        vec![personal_signature.clone(), personal_ed_signature],
        multisig.get_pk().clone(),
    )?);

    for (target_epoch, expired) in [(2, false), (3, true)] {
        let epoch = test_cluster.wait_for_epoch(Some(target_epoch)).await;
        assert_eq!(epoch.epoch(), target_epoch);
        for signature in [&personal_signature, &personal_multisig] {
            let response = verify_with_aliases(
                &mut client,
                &personal_bytes,
                signature,
                Some(owner),
                Some(true),
            )
            .await?;
            assert_eq!(
                (response.is_valid, response.address_aliases_checked),
                (Some(!expired), Some(true)),
                "{response:?}",
            );
            if expired {
                assert!(
                    response.reason().contains("ZKLogin expired at epoch 2"),
                    "{response:?}",
                );
            }
        }
    }

    let future_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        u64::MAX,
        eph_sig,
    ));
    for (signature, address, reason) in [
        (generic_sig, zklogin_addr, "ZKLogin expired at epoch 2"),
        (future_sig, zklogin_addr, "ZKLogin max epoch too large"),
        (
            GenericSignature::MultiSig(multisig),
            multisig_address,
            "ZKLogin expired at epoch 2",
        ),
    ] {
        let response = client
            .verify_signature(
                VerifySignatureRequest::default()
                    .with_message(message.clone())
                    .with_signature(UserSignature::default().with_bcs(signature.as_ref().to_vec()))
                    .with_address(address.to_string()),
            )
            .await?
            .into_inner();
        assert_eq!(response.is_valid, Some(false));
        assert!(response.reason().contains(reason), "{response:?}");
    }

    Ok(())
}

async fn verify_with_aliases(
    client: &mut SignatureVerificationServiceClient<Channel>,
    message: &[u8],
    signature: &GenericSignature,
    address: Option<SuiAddress>,
    check_address_aliases: Option<bool>,
) -> Result<VerifySignatureResponse, tonic::Status> {
    let mut request = VerifySignatureRequest::default();
    request.message = Some(Bcs::from(message.to_vec()).with_name("PersonalMessage"));
    request.signature = Some({
        let mut proto = UserSignature::default();
        proto.bcs = Some(Bcs::from(signature.as_ref().to_owned()));
        proto
    });
    request.address = address.map(|a| a.to_string());
    request.check_address_aliases = check_address_aliases;
    client
        .verify_signature(request)
        .await
        .map(tonic::Response::into_inner)
}

async fn call_address_alias(
    test_cluster: &TestCluster,
    sender: SuiAddress,
    function: &'static str,
    object: (ObjectID, SequenceNumber),
    args: Vec<CallArg>,
) -> TransactionEffects {
    let mut call_args = vec![CallArg::Object(ObjectArg::SharedObject {
        id: object.0,
        initial_shared_version: object.1,
        mutability: SharedObjectMutability::Mutable,
    })];
    call_args.extend(args);

    let tx_data = test_cluster
        .test_transaction_builder_with_sender(sender)
        .await
        .move_call(
            SUI_FRAMEWORK_PACKAGE_ID,
            "address_alias",
            function,
            call_args,
        )
        .build();
    test_cluster
        .sign_and_execute_transaction(&tx_data)
        .await
        .effects
}

async fn enable_address_aliases(
    test_cluster: &TestCluster,
    owner: SuiAddress,
) -> (ObjectID, SequenceNumber) {
    let alias_state_version = test_cluster.fullnode_handle.sui_node.with(|node| {
        get_address_alias_state_obj_initial_shared_version(node.state().get_object_store().as_ref())
            .unwrap()
            .expect("address alias state object should exist")
    });
    let effects = call_address_alias(
        test_cluster,
        owner,
        "enable",
        (SUI_ADDRESS_ALIAS_STATE_OBJECT_ID, alias_state_version),
        vec![],
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    let ((aliases_id, aliases_version, _), _) = effects
        .created()
        .into_iter()
        .find(|(_, owner)| matches!(owner, Owner::ConsensusAddressOwner { .. }))
        .expect("AddressAliases object should be created");
    (aliases_id, aliases_version)
}

#[sim_test]
async fn test_verify_signature_address_aliases() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let mut client = SignatureVerificationServiceClient::connect(test_cluster.rpc_url().to_owned())
        .await
        .unwrap();

    let addresses = test_cluster.get_addresses();
    let (owner, delegate) = (addresses[0], addresses[1]);
    let keystore = &test_cluster.wallet.config.keystore;
    let owner_kp = keystore.export(&owner).unwrap();
    let delegate_kp = keystore.export(&delegate).unwrap();

    let personal_message = PersonalMessage {
        message: b"hello".to_vec(),
    };
    let personal_bytes = bcs::to_bytes(&personal_message).unwrap();
    let personal_intent = IntentMessage::new(Intent::personal_message(), personal_message);
    let owner_sig: GenericSignature = Signature::new_secure(&personal_intent, owner_kp).into();
    let delegate_sig: GenericSignature =
        Signature::new_secure(&personal_intent, delegate_kp).into();

    for message_type in ["PersonalMessage", "TransactionData"] {
        let status = client
            .verify_signature(
                VerifySignatureRequest::default()
                    .with_message(Bcs::from(Vec::new()).with_name(message_type))
                    .with_signature(UserSignature::default().with_bcs(owner_sig.as_ref().to_vec())),
            )
            .await
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        let bad_request = status
            .rpc_status()
            .details
            .iter()
            .find_map(|detail| detail.to_msg::<BadRequest>().ok())
            .expect("expected BadRequest details");
        assert_eq!(bad_request.field_violations.len(), 1);
        assert_eq!(bad_request.field_violations[0].field, "message");
    }

    // Checking aliases requires an address.
    let status = verify_with_aliases(&mut client, &personal_bytes, &owner_sig, None, Some(true))
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");

    // Without an alias configuration, the address is its own sole alias.
    for (signature, is_valid) in [(&owner_sig, true), (&delegate_sig, false)] {
        let r = verify_with_aliases(
            &mut client,
            &personal_bytes,
            signature,
            Some(owner),
            Some(true),
        )
        .await
        .unwrap();
        assert_eq!(
            (r.is_valid, r.address_aliases_checked),
            (Some(is_valid), Some(true)),
            "{:?}",
            r.reason
        );
    }

    let aliases = enable_address_aliases(&test_cluster, owner).await;
    call_address_alias(
        &test_cluster,
        owner,
        "add",
        aliases,
        vec![CallArg::Pure(bcs::to_bytes(&delegate).unwrap())],
    )
    .await;

    // The delegate can now sign for the owner, but only when aliases are checked.
    for (check_address_aliases, expected) in [
        (Some(true), (Some(true), Some(true))),
        (Some(false), (Some(false), None)),
        (None, (Some(false), None)),
    ] {
        let r = verify_with_aliases(
            &mut client,
            &personal_bytes,
            &delegate_sig,
            Some(owner),
            check_address_aliases,
        )
        .await
        .unwrap();
        assert_eq!(
            (r.is_valid, r.address_aliases_checked),
            expected,
            "{:?}",
            r.reason
        );
    }

    // A delegate can authorize another signer for its own address only.
    let (subdelegate, subdelegate_kp): (SuiAddress, Ed25519KeyPair) = get_key_pair();
    let subdelegate_sig = Signature::new_secure(&personal_intent, &subdelegate_kp).into();
    let delegate_aliases = enable_address_aliases(&test_cluster, delegate).await;
    let effects = call_address_alias(
        &test_cluster,
        delegate,
        "add",
        delegate_aliases,
        vec![CallArg::Pure(bcs::to_bytes(&subdelegate).unwrap())],
    )
    .await;
    assert!(effects.status().is_ok(), "{:?}", effects.status());
    for (address, is_valid) in [(delegate, true), (owner, false)] {
        let response = verify_with_aliases(
            &mut client,
            &personal_bytes,
            &subdelegate_sig,
            Some(address),
            Some(true),
        )
        .await
        .unwrap();
        assert_eq!(
            (response.is_valid, response.address_aliases_checked),
            (Some(is_valid), Some(true)),
            "{response:?}",
        );
    }

    // An alias match doesn't skip verifying the signature itself.
    let other_message = bcs::to_bytes(&PersonalMessage {
        message: b"other".to_vec(),
    })
    .unwrap();
    let r = verify_with_aliases(
        &mut client,
        &other_message,
        &delegate_sig,
        Some(owner),
        Some(true),
    )
    .await
    .unwrap();
    assert_eq!(
        (r.is_valid, r.address_aliases_checked),
        (Some(false), Some(true))
    );

    // Once the owner removes itself, its own key only works without the alias check.
    call_address_alias(
        &test_cluster,
        owner,
        "remove",
        aliases,
        vec![CallArg::Pure(bcs::to_bytes(&owner).unwrap())],
    )
    .await;

    for (signature, check_address_aliases, is_valid) in [
        (&owner_sig, Some(true), false),
        (&owner_sig, None, true),
        (&delegate_sig, Some(true), true),
    ] {
        let r = verify_with_aliases(
            &mut client,
            &personal_bytes,
            signature,
            Some(owner),
            check_address_aliases,
        )
        .await
        .unwrap();
        assert_eq!(r.is_valid, Some(is_valid), "{:?}", r.reason);
    }
}
