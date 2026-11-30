// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;
use std::sync::Arc;

use crate::crypto::{PublicKey, Signature, SignatureScheme, SuiKeyPair, ZkLoginPublicIdentifier};
use crate::multisig::MultiSig;
use crate::multisig::MultiSigPublicKey;
use crate::signature::VerifyParams;
use crate::signature_verification::VerifiedDigestCache;
use crate::utils::{
    PINNED_PROOF_ADDRESS_SEED, PINNED_V1_PROOF_JSON, PINNED_V2_JWK_ID_JSON,
    load_zklogin_v2_test_vector, pinned_jwks,
};
use crate::utils::{SHORT_ADDRESS_SEED, load_test_vectors};
use crate::utils::{get_zklogin_user_address, make_zklogin_tx, sign_zklogin_personal_msg};
use crate::zk_login_authenticator::ZkLoginAuthenticator;
use crate::zk_login_authenticator::{ZkLoginAuthenticatorV2, ZkLoginCircuitMode};
use crate::{
    base_types::SuiAddress, signature::GenericSignature, zk_login_util::DEFAULT_JWK_BYTES,
};
use fastcrypto::ed25519::Ed25519KeyPair;
use fastcrypto::encoding::{Base64, Encoding};
use fastcrypto::traits::{KeyPair, ToFromBytes};

use fastcrypto_zkp::bn254::zk_login::{
    JWK, JwkId, OIDCProvider, VersionedZkLoginInputs, ZkLoginInputs, parse_jwks,
};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use fastcrypto_zkp::zk_login_utils::Bn254FrElement;
use rand::{SeedableRng, rngs::StdRng};
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};

#[test]
fn test_serde_zk_login_signature() {
    // consistency test with typescript: sdk/typescript/test/unit/zklogin/signature.test.ts
    let (user_address, _tx, authenticator) = make_zklogin_tx(get_zklogin_user_address(), false);
    let serialized = authenticator.as_ref();
    assert_eq!(serialized, &Base64::decode("BQNNMTczMTgwODkxMjU5NTI0MjE3MzYzNDIyNjM3MTc5MzI3MTk0Mzc3MTc4NDQyODI0MTAxODc5NTc5ODQ3NTE5Mzk5NDI4OTgyNTEyNTBNMTEzNzM5NjY2NDU0NjkxMjI1ODIwNzQwODIyOTU5ODUzODgyNTg4NDA2ODE2MTgyNjg1OTM5NzY2OTczMjU4OTIyODA5MTU2ODEyMDcBMQMCTDU5Mzk4NzExNDczNDg4MzQ5OTczNjE3MjAxMjIyMzg5ODAxNzcxNTIzMDMyNzQzMTEwNDcyNDk5MDU5NDIzODQ5MTU3Njg2OTA4OTVMNDUzMzU2ODI3MTEzNDc4NTI3ODczMTIzNDU3MDM2MTQ4MjY1MTk5Njc0MDc5MTg4ODI4NTg2NDk2Njg4NDAzMjcxNzA0OTgxMTcwOAJNMTA1NjQzODcyODUwNzE1NTU0Njk3NTM5OTA2NjE0MTA4NDAxMTg2MzU5MjU0NjY1OTcwMzcwMTgwNTg3NzAwNDEzNDc1MTg0NjEzNjhNMTI1OTczMjM1NDcyNzc1NzkxNDQ2OTg0OTYzNzIyNDI2MTUzNjgwODU4MDEzMTMzNDMxNTU3MzU1MTEzMzAwMDM4ODQ3Njc5NTc4NTQCATEBMANNMTU3OTE1ODk0NzI1NTY4MjYyNjMyMzE2NDQ3Mjg4NzMzMzc2MjkwMTUyNjk5ODQ2OTk0MDQwNzM2MjM2MDMzNTI1Mzc2Nzg4MTMxNzFMNDU0Nzg2NjQ5OTI0ODg4MTQ0OTY3NjE2MTE1ODAyNDc0ODA2MDQ4NTM3MzI1MDAyOTQyMzkwNDExMzAxNzQyMjUzOTAzNzE2MjUyNwExMXdpYVhOeklqb2lhSFIwY0hNNkx5OXBaQzUwZDJsMFkyZ3VkSFl2YjJGMWRHZ3lJaXcCMmV5SmhiR2NpT2lKU1V6STFOaUlzSW5SNWNDSTZJa3BYVkNJc0ltdHBaQ0k2SWpFaWZRTTIwNzk0Nzg4NTU5NjIwNjY5NTk2MjA2NDU3MDIyOTY2MTc2OTg2Njg4NzI3ODc2MTI4MjIzNjI4MTEzOTE2MzgwOTI3NTAyNzM3OTExCgAAAAAAAABhAG6Bf8BLuaIEgvF8Lx2jVoRWKKRIlaLlEJxgvqwq5nDX+rvzJxYAUFd7KeQBd9upNx+CHpmINkfgj26jcHbbqAy5xu4WMO8+cRFEpkjbBruyKE9ydM++5T/87lA8waSSAA==").unwrap());
    let deserialized = GenericSignature::from_bytes(serialized).unwrap();
    assert_eq!(deserialized, authenticator);

    let GenericSignature::ZkLoginAuthenticator(original) = &authenticator else {
        panic!("expected a v1 zkLogin authenticator");
    };
    let decoded: ZkLoginAuthenticator = bcs::from_bytes(&serialized[1..]).unwrap();
    assert_eq!(decoded.get_iss(), original.get_iss());
    assert_eq!(decoded.inputs.get_kid(), original.inputs.get_kid());

    let addr: SuiAddress = (&authenticator).try_into().unwrap();
    assert_eq!(addr, user_address);
}

#[test]
fn test_serde_zk_public_identifier() {
    let (_, _, inputs) = &load_test_vectors("./src/unit_tests/zklogin_test_vectors.json")[0];
    let modified_inputs =
        ZkLoginInputs::from_json(&serde_json::to_string(&inputs).unwrap(), SHORT_ADDRESS_SEED)
            .unwrap();

    let mut bytes = Vec::new();
    let binding = OIDCProvider::Twitch.get_config();
    let iss_bytes = binding.iss.as_bytes();
    bytes.extend([iss_bytes.len() as u8]);
    bytes.extend(iss_bytes);
    // length here is 31 bytes and left unpadded.
    let address_seed = Bn254FrElement::from_str(SHORT_ADDRESS_SEED).unwrap();
    bytes.extend(address_seed.unpadded());

    let pk1 = PublicKey::ZkLogin(ZkLoginPublicIdentifier(bytes));
    assert_eq!(
        pk1.scheme().flag(),
        SignatureScheme::ZkLoginAuthenticator.flag()
    );
    let serialized = bcs::to_bytes(&pk1).unwrap();
    let deserialized: PublicKey = bcs::from_bytes(&serialized).unwrap();
    assert_eq!(deserialized, pk1);
    assert_eq!(
        SuiAddress::try_from_unpadded(&modified_inputs).unwrap(),
        SuiAddress::from(&pk1)
    );

    let pk2 = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(
            &binding.iss,
            &Bn254FrElement::from_str(SHORT_ADDRESS_SEED).unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(
        pk2.scheme().flag(),
        SignatureScheme::ZkLoginAuthenticator.flag()
    );
    let serialized2 = bcs::to_bytes(&pk2).unwrap();
    let deserialized2: PublicKey = bcs::from_bytes(&serialized2).unwrap();
    assert_eq!(deserialized2, pk2);
    assert_eq!(
        SuiAddress::try_from_padded(&modified_inputs).unwrap(),
        SuiAddress::from(&pk2)
    );

    assert_eq!(serialized.len() + 1, serialized2.len());
}

fn multisig(signatures: &[GenericSignature]) -> (SuiAddress, GenericSignature) {
    let keys = signatures
        .iter()
        .map(|signature| signature.to_public_key().unwrap())
        .collect();
    let committee =
        MultiSigPublicKey::new(keys, vec![1; signatures.len()], signatures.len() as u16).unwrap();
    let address = SuiAddress::from(&committee);
    let multisig = MultiSig::combine(signatures.to_vec(), committee).unwrap();
    (address, multisig.into())
}

fn verify_params(jwks: imbl::HashMap<JwkId, JWK>, mode: ZkLoginCircuitMode) -> VerifyParams {
    VerifyParams::new(
        jwks,
        vec![],
        ZkLoginEnv::Test,
        mode,
        true,
        true,
        true,
        Some(30),
        true,
        true,
    )
}

/// Checks each zkLogin version as a standalone signature and in a single-member multisig.
///
/// | Case | Circuit mode | zkLogin version | Standalone signature | Single-member multisig |
/// | --- | --- | --- | --- | --- |
/// | 1 | `0` (v1 only) | v1 | Pass | Pass |
/// | 2 | `0` (v1 only) | v2 | Reject | Reject |
/// | 3 | `1` (v1 and v2) | v1 | Pass | Pass |
/// | 4 | `1` (v1 and v2) | v2 | Pass | Pass |
#[test]
fn zklogin_sign_personal_message_v1_v2_scenarios() {
    let message = PersonalMessage {
        message: b"hello world".to_vec(),
    };
    let (v1_address, v1) = sign_zklogin_personal_msg(message.clone());
    let intent = IntentMessage::new(Intent::personal_message(), message);
    let (signer, public_key, inputs, jwk, max_epoch) = load_zklogin_v2_test_vector();
    let v2_address = SuiAddress::from(&public_key);
    let v2 = GenericSignature::from(
        ZkLoginAuthenticatorV2::new(inputs, max_epoch, Signature::new_secure(&intent, &signer))
            .unwrap(),
    );

    let mut jwks = pinned_jwks();
    jwks.extend(parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true).unwrap());
    jwks.insert(serde_json::from_str(PINNED_V2_JWK_ID_JSON).unwrap(), jwk);
    let mut params = verify_params(jwks, ZkLoginCircuitMode::V1Only);

    for (mode, version, address, signature, should_pass) in [
        // 1. Mode 0 accepts a v1 signature.
        (0, "v1", v1_address, &v1, true),
        // 2. Mode 0 rejects a v2 signature.
        (0, "v2", v2_address, &v2, false),
        // 3. Mode 1 accepts a v1 signature.
        (1, "v1", v1_address, &v1, true),
        // 4. Mode 1 accepts a v2 signature.
        (1, "v2", v2_address, &v2, true),
    ] {
        params.zklogin_circuit_mode = mode.into();
        let (multisig_address, multisig) = multisig(std::slice::from_ref(signature));

        for (kind, address, signature, mode_0_v2_error) in [
            (
                "standalone",
                address,
                signature,
                "zkLogin v2 is not enabled",
            ),
            (
                "multisig",
                multisig_address,
                &multisig,
                "zkLogin v2 member not supported inside multisig",
            ),
        ] {
            let result = signature.verify_authenticator(
                &intent,
                address,
                0,
                &params,
                Arc::new(VerifiedDigestCache::new_empty()),
            );
            assert_eq!(
                result.is_ok(),
                should_pass,
                "mode {mode}, {version} {kind}: {result:?}",
            );
            if let Err(error) = result {
                assert!(error.to_string().contains(mode_0_v2_error), "{error}");
            }
        }
    }
}

#[test]
fn zklogin_multisig_member_combinations() {
    let message = PersonalMessage {
        message: b"zkLogin multisig".to_vec(),
    };
    let (_, v1) = sign_zklogin_personal_msg(message.clone());
    let intent = IntentMessage::new(Intent::personal_message(), message);
    let (signer, _, inputs, jwk, max_epoch) = load_zklogin_v2_test_vector();
    let v2 = GenericSignature::from(
        ZkLoginAuthenticatorV2::new(inputs, max_epoch, Signature::new_secure(&intent, &signer))
            .unwrap(),
    );

    let second_v1_inputs =
        ZkLoginInputs::from_json(PINNED_V1_PROOF_JSON, PINNED_PROOF_ADDRESS_SEED).unwrap();
    let v1_signer = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])));
    let second_v1 = GenericSignature::from(ZkLoginAuthenticator::new(
        second_v1_inputs,
        10,
        Signature::new_secure(&intent, &v1_signer),
    ));

    // This proof uses the dev-v2 prover, an independent identity, and the [1; 32] test key.
    let second_v2_inputs = VersionedZkLoginInputs::V2(
        serde_json::from_str(include_str!("zklogin_v2_second_proof.json")).unwrap(),
    );
    let second_signer = SuiKeyPair::Ed25519(Ed25519KeyPair::from_bytes(&[1; 32]).unwrap());
    let second_v2 = GenericSignature::from(
        ZkLoginAuthenticatorV2::new(
            second_v2_inputs,
            10,
            Signature::new_secure(&intent, &second_signer),
        )
        .unwrap(),
    );
    let ed25519 = GenericSignature::Signature(Signature::new_secure(&intent, &second_signer));

    let mut jwks = pinned_jwks();
    jwks.extend(parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true).unwrap());
    jwks.insert(serde_json::from_str(PINNED_V2_JWK_ID_JSON).unwrap(), jwk);
    let mut params = verify_params(jwks, ZkLoginCircuitMode::Both);

    for (members, contains_v2) in [
        (vec![v1.clone(), v2.clone(), ed25519], true),
        (vec![v1, second_v1], false),
        (vec![v2, second_v2], true),
    ] {
        let (address, signature) = multisig(&members);
        let cache = Arc::new(VerifiedDigestCache::new_empty());
        params.zklogin_circuit_mode = ZkLoginCircuitMode::Both;
        signature
            .verify_authenticator(&intent, address, 0, &params, cache.clone())
            .unwrap();

        params.zklogin_circuit_mode = ZkLoginCircuitMode::V1Only;
        let result = signature.verify_authenticator(&intent, address, 0, &params, cache);
        if contains_v2 {
            let error = result.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("zkLogin v2 member not supported inside multisig"),
                "{error}",
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn zklogin_v2_epoch_limits() {
    let intent = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage { message: vec![] },
    );
    let (signer, public_key, inputs, jwk, max_epoch) = load_zklogin_v2_test_vector();
    let signature = GenericSignature::from(
        ZkLoginAuthenticatorV2::new(inputs, max_epoch, Signature::new_secure(&intent, &signer))
            .unwrap(),
    );
    let (multisig_address, multisig) = multisig(std::slice::from_ref(&signature));
    let params = VerifyParams {
        zklogin_max_epoch_upper_bound_delta: Some(1),
        ..verify_params(
            [(serde_json::from_str(PINNED_V2_JWK_ID_JSON).unwrap(), jwk)]
                .into_iter()
                .collect(),
            ZkLoginCircuitMode::Both,
        )
    };

    for (address, signature) in [
        (SuiAddress::from(&public_key), signature),
        (multisig_address, multisig),
    ] {
        let cache = Arc::new(VerifiedDigestCache::new_empty());
        for epoch in [max_epoch - 1, max_epoch] {
            signature
                .verify_authenticator(&intent, address, epoch, &params, cache.clone())
                .unwrap();
        }
        for (epoch, expected_error) in [
            (max_epoch - 2, "ZKLogin max epoch too large"),
            (max_epoch + 1, "ZKLogin expired"),
        ] {
            let error = signature
                .verify_authenticator(&intent, address, epoch, &params, cache.clone())
                .unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
        }
    }
}
