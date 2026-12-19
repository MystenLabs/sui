// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;
use std::sync::Arc;

use crate::base_types::SequenceNumber;
use crate::crypto::{
    DefaultHash, PublicKey, Signature, SignatureScheme, SuiKeyPair, ZkLoginPublicIdentifier,
};
use crate::multisig::MultiSig;
use crate::multisig::MultiSigPublicKey;
use crate::signature::{AuthenticatorTrait, VerifyParams};
use crate::signature_verification::VerifiedDigestCache;
use crate::transaction::{TransactionClaim::ZkLoginGuardianStateVersion, TransactionWithClaims};
use crate::utils::{
    PINNED_PROOF_ADDRESS_SEED, PINNED_V1_JWK_ID_JSON, PINNED_V1_PROOF_JSON,
    load_zklogin_v2_test_vector,
};
use crate::utils::{SHORT_ADDRESS_SEED, load_test_vectors};
use crate::utils::{get_zklogin_user_address, make_zklogin_tx, sign_zklogin_personal_msg};
use crate::zk_login_authenticator::ZkLoginAuthenticator;
use crate::zk_login_authenticator::ZkLoginWithEnclave;
use crate::zklogin_guardian::GuardianSnapshot;
use crate::{
    base_types::SuiAddress, signature::GenericSignature, zk_login_util::DEFAULT_JWK_BYTES,
};
use fastcrypto::ed25519::Ed25519KeyPair;
use fastcrypto::encoding::{Base64, Encoding};
use fastcrypto::hash::HashFunction;
use fastcrypto::secp384r1::{Secp384r1KeyPair, Secp384r1Signature};
use fastcrypto::traits::{KeyPair, Signer, ToFromBytes};
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use fastcrypto_zkp::bn254::zk_login::{JWK, JwkId, OIDCProvider, ZkLoginInputs, parse_jwks};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use fastcrypto_zkp::zk_login_utils::Bn254FrElement;
use rand::{SeedableRng, rngs::StdRng};
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
use sui_sdk_types::{ZkLoginEnclaveSignature, ZkLoginGuardianStatement, ZkLoginSecondSignature};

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

fn sign_zklogin_v2(
    intent: &IntentMessage<PersonalMessage>,
) -> (SuiAddress, GenericSignature, JWK, u64) {
    let (signer, public_key, inputs, jwk, max_epoch) = load_zklogin_v2_test_vector();
    let signature = Signature::new_secure(intent, &signer);
    let authenticator = ZkLoginWithEnclave::new(inputs, max_epoch, signature).unwrap();
    (
        SuiAddress::from(&public_key),
        authenticator.into(),
        jwk,
        max_epoch,
    )
}

fn verify_params(v2_jwk: JWK, enabled: bool) -> VerifyParams {
    let mut jwks: imbl::HashMap<_, _> = parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true)
        .unwrap()
        .into_iter()
        .collect();
    jwks.insert(
        serde_json::from_str::<JwkId>(PINNED_V1_JWK_ID_JSON).unwrap(),
        v2_jwk,
    );
    VerifyParams::new(
        jwks,
        vec![],
        ZkLoginEnv::Test,
        enabled,
        true,
        true,
        true,
        Some(30),
        true,
        true,
    )
}

/// Checks each zkLogin version as a standalone signature and in a single-member multisig.
#[test]
fn zklogin_sign_personal_message_v1_v2_scenarios() {
    let message = PersonalMessage {
        message: b"hello world".to_vec(),
    };
    let (v1_address, v1) = sign_zklogin_personal_msg(message.clone());
    let intent = IntentMessage::new(Intent::personal_message(), message);
    let (v2_address, v2, jwk, _) = sign_zklogin_v2(&intent);
    let mut params = verify_params(jwk, false);

    for (enabled, version, address, signature, should_pass) in [
        (false, "v1", v1_address, &v1, true),
        (false, "v2", v2_address, &v2, false),
        (true, "v1", v1_address, &v1, true),
        (true, "v2", v2_address, &v2, true),
    ] {
        params.zklogin_v2_auth = enabled;
        let (multisig_address, multisig) = multisig(std::slice::from_ref(signature));

        for (kind, address, signature, disabled_error) in [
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
                "V2 enabled {enabled}, {version} {kind}: {result:?}",
            );
            if let Err(error) = result {
                assert!(error.to_string().contains(disabled_error), "{error}");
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
    let (_, v2, jwk, _) = sign_zklogin_v2(&intent);

    let second_v1_inputs =
        ZkLoginInputs::from_json(PINNED_V1_PROOF_JSON, PINNED_PROOF_ADDRESS_SEED).unwrap();
    let v1_signer = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])));
    let second_v1 = GenericSignature::from(ZkLoginAuthenticator::new(
        second_v1_inputs,
        10,
        Signature::new_secure(&intent, &v1_signer),
    ));

    let second_signer = SuiKeyPair::Ed25519(Ed25519KeyPair::from_bytes(&[1; 32]).unwrap());
    let ed25519 = GenericSignature::Signature(Signature::new_secure(&intent, &second_signer));

    let mut params = verify_params(jwk, true);

    for (members, contains_v2) in [
        (vec![v1.clone(), v2.clone(), ed25519], true),
        (vec![v1, second_v1], false),
        (
            vec![
                v2,
                GenericSignature::Signature(Signature::new_secure(&intent, &v1_signer)),
            ],
            true,
        ),
    ] {
        let (address, signature) = multisig(&members);
        let cache = Arc::new(VerifiedDigestCache::new_empty());
        params.zklogin_v2_auth = true;
        signature
            .verify_authenticator(&intent, address, 0, &params, cache.clone())
            .unwrap();

        params.zklogin_v2_auth = false;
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
    let (kp, _, v1_inputs) = &load_test_vectors("src/unit_tests/zklogin_test_vectors.json")[1];
    let v1_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        v1_inputs.clone(),
        10,
        Signature::new_secure(&intent, kp),
    ));
    let (address, signature, jwk, max_epoch) = sign_zklogin_v2(&intent);
    assert_eq!(max_epoch, 10);
    let (multisig_address, multisig) = multisig(std::slice::from_ref(&signature));
    let params = VerifyParams {
        zklogin_v2_max_epoch_upper_bound_delta: Some(1),
        ..verify_params(jwk, true)
    };

    for (address, signature) in [(&address, &signature), (&multisig_address, &multisig)] {
        let cache = Arc::new(VerifiedDigestCache::new_empty());
        for epoch in [max_epoch - 1, max_epoch] {
            signature
                .verify_authenticator(&intent, *address, epoch, &params, cache.clone())
                .unwrap();
        }
        for (epoch, expected_error) in [
            (max_epoch - 2, "ZKLogin max epoch too large"),
            (max_epoch + 1, "ZKLogin expired"),
        ] {
            let error = signature
                .verify_authenticator(&intent, *address, epoch, &params, cache.clone())
                .unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
        }
    }

    // V1 and V2 enforce separate max_epoch upper-bound deltas (e.g. V1=30 vs V2=7).
    assert!(
        v1_sig
            .verify_user_authenticator_epoch(0, Some(30), Some(7))
            .is_ok()
    );
    let err = signature
        .verify_user_authenticator_epoch(0, Some(30), Some(7))
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("ZKLogin max epoch too large 10, current epoch 0, max accepted: 7"),
        "unexpected error: {err}"
    );
    assert!(
        signature
            .verify_user_authenticator_epoch(3, Some(30), Some(7))
            .is_ok()
    );
}

#[test]
fn zklogin_guardian_rotation_and_proof_cache() {
    let intent = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage { message: vec![42] },
    );
    let (user, plain, inputs, jwk, epoch) = load_zklogin_v2_test_vector();
    let user_sig = Signature::new_secure(&intent, &user);
    let p384_guardian = Secp384r1KeyPair::generate(&mut StdRng::from_seed([7; 32]));
    let mut p384_key = vec![SignatureScheme::Secp384r1.flag()];
    p384_key.extend_from_slice(p384_guardian.public().as_ref());
    let mldsa_guardian = MLDSA65KeyPair::generate(&mut StdRng::from_seed([9; 32]));
    let mut mldsa_key = vec![SignatureScheme::MLDSA65.flag()];
    mldsa_key.extend_from_slice(mldsa_guardian.public().as_ref());
    let hash = DefaultHash::digest(
        Base64::decode("ALnG7hYw7z5xEUSmSNsGu7IoT3J0z77lP/zuUDzBpJIA").unwrap(),
    )
    .digest;
    let modulus = jwk.decode_modulus_v2().unwrap();
    let statement = ZkLoginGuardianStatement {
        eph_pk_hash: hash,
        max_epoch: epoch,
        address_seed: *inputs.address_seed_sha256(),
        iss: "https://oauth.sui.io",
        modulus: &modulus,
    }
    .to_bytes()
    .unwrap();
    let p384_sig: Secp384r1Signature = p384_guardian.sign(&statement);
    let p384_sdk_sig = sui_sdk_types::Secp384r1Signature::from_bytes(p384_sig.as_ref()).unwrap();
    let signed = |enclave| {
        GenericSignature::from(
            ZkLoginWithEnclave::with_second_signature(
                inputs.clone(),
                epoch,
                user_sig.clone(),
                ZkLoginSecondSignature::EnokiEnclave(enclave),
            )
            .unwrap(),
        )
    };
    let auth = signed(ZkLoginEnclaveSignature::IndexedP384 {
        key_index: 7,
        sig: p384_sdk_sig,
    });
    let address = SuiAddress::try_from(&auth).unwrap();
    assert_ne!(address, SuiAddress::from(&plain));
    let (multi_address, multi) = multisig(std::slice::from_ref(&auth));
    let cache = Arc::new(VerifiedDigestCache::new_empty());
    let mut params = verify_params(jwk, true);
    let verify = |signature: &GenericSignature, address, params: &VerifyParams| {
        signature.verify_authenticator(&intent, address, 0, params, cache.clone())
    };
    assert!(verify(&auth, address, &params).is_err());
    params.guardian = Some(GuardianSnapshot {
        version: SequenceNumber::from_u64(1),
        active_enclave_public_keys: vec![
            None,
            None,
            None,
            None,
            None,
            None,
            Some(mldsa_key.clone()),
            Some(p384_key.clone()),
        ],
    });
    for (signature, author) in [(&auth, address), (&multi, multi_address)] {
        assert!(signature.uses_guardian().unwrap());
        verify(signature, author, &params).unwrap();
        let sdk = sui_sdk_types::UserSignature::from_bytes(signature.as_ref()).unwrap();
        assert_eq!(sdk.to_bytes(), signature.as_ref());
        assert_eq!(sdk.derive_address().inner(), &author.to_inner());
    }
    let mut tampered: [u8; 96] = p384_sdk_sig.as_bytes().try_into().unwrap();
    tampered[0] ^= 1;
    // Empty/out-of-bounds slots, wrong scheme in slot 6, zero sig, and 1-bit tampered sig must fail.
    for (key_index, sig) in [
        (0, p384_sdk_sig),
        (6, p384_sdk_sig),
        (8, p384_sdk_sig),
        (u8::MAX, p384_sdk_sig),
        (7, sui_sdk_types::Secp384r1Signature::new([0; 96])),
        (7, sui_sdk_types::Secp384r1Signature::new(tampered)),
    ] {
        assert!(
            verify(
                &signed(ZkLoginEnclaveSignature::IndexedP384 { key_index, sig }),
                address,
                &params,
            )
            .is_err()
        );
    }
    // Guardian-signed V2 authenticator must not verify against the non-guardian address.
    assert!(verify(&auth, SuiAddress::from(&plain), &params).is_err());
    for replacement in [None, Some(mldsa_key)] {
        params.guardian.as_mut().unwrap().active_enclave_public_keys[7] = replacement;
        assert!(verify(&auth, address, &params).is_err());
        assert!(verify(&multi, multi_address, &params).is_err());
    }
}

#[test]
fn zklogin_v2_rejects_invalid_ephemeral_scheme_provider_and_jwk() {
    let intent = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage { message: vec![7] },
    );
    let (address, signature, jwk, max_epoch) = sign_zklogin_v2(&intent);
    let cache = Arc::new(VerifiedDigestCache::new_empty());

    // Unsupported OIDC provider must be rejected.
    let mut unsupported_provider = verify_params(jwk.clone(), true);
    unsupported_provider.supported_providers = [OIDCProvider::Google].into_iter().collect();
    assert!(
        signature
            .verify_authenticator(
                &intent,
                address,
                max_epoch,
                &unsupported_provider,
                cache.clone()
            )
            .is_err()
    );

    // Missing JWK must be rejected.
    let mut missing_jwk = verify_params(jwk.clone(), true);
    missing_jwk.oidc_provider_jwks.clear();
    assert!(
        signature
            .verify_authenticator(&intent, address, max_epoch, &missing_jwk, cache.clone())
            .is_err()
    );

    // Secp384r1 and MLDSA65 ephemeral keys are gated by protocol config flags on V2.
    let (_, _, inputs, _, epoch) = load_zklogin_v2_test_vector();
    let p384_kp =
        SuiKeyPair::Secp384r1(Secp384r1KeyPair::generate(&mut StdRng::from_seed([5; 32])));
    let mldsa_kp = SuiKeyPair::MLDSA65(MLDSA65KeyPair::generate(&mut StdRng::from_seed([6; 32])));
    for (kp, enable_flag) in [
        (
            p384_kp,
            (|p: &mut VerifyParams| p.accept_secp384r1 = true) as fn(&mut VerifyParams),
        ),
        (mldsa_kp, |p: &mut VerifyParams| {
            p.accept_mldsa65_in_multisig = true
        }),
    ] {
        let eph_sig = GenericSignature::from(
            ZkLoginWithEnclave::new(inputs.clone(), epoch, Signature::new_secure(&intent, &kp))
                .unwrap(),
        );
        let mut params = verify_params(jwk.clone(), true);
        let err = eph_sig
            .verify_authenticator(&intent, address, epoch, &params, cache.clone())
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("zkLogin ephemeral signature scheme not supported"),
            "{err}"
        );
        // Once enabled in VerifyParams, the ephemeral signature check passes and reaches proof verification.
        enable_flag(&mut params);
        let err = eph_sig
            .verify_authenticator(&intent, address, epoch, &params, cache.clone())
            .unwrap_err();
        assert!(
            err.to_string().contains("Groth16 proof verify failed"),
            "{err}"
        );
    }
}

#[test]
fn guardian_claim_and_transaction_cache_versions() {
    let v1 = SequenceNumber::from_u64(1);
    let v2 = SequenceNumber::from_u64(2);
    assert_eq!(
        TransactionWithClaims::new((), vec![])
            .guardian_version()
            .unwrap(),
        None
    );
    assert_eq!(
        TransactionWithClaims::new((), vec![ZkLoginGuardianStateVersion(v1)])
            .guardian_version()
            .unwrap(),
        Some(v1)
    );
    assert!(
        TransactionWithClaims::new(
            (),
            vec![
                ZkLoginGuardianStateVersion(v1),
                ZkLoginGuardianStateVersion(v2),
            ],
        )
        .guardian_version()
        .is_err()
    );
    let (_, tx, _) = make_zklogin_tx(get_zklogin_user_address(), false);
    let digest = |version| {
        tx.data()
            .full_message_digest_with_verification_versions(&[], version)
    };
    assert_ne!(digest(None), digest(Some(v1)));
    assert_ne!(digest(Some(v1)), digest(Some(v2)));
}
