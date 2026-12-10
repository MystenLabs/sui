// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::sync::Arc;

use super::to_signing_message;
use crate::crypto::DefaultHash;
use crate::error::SuiErrorKind;
use crate::multisig::{MultiSig, MultiSigPublicKey};
use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
use crate::passkey_authenticator::{PasskeyAuthenticator, RawPasskeyAuthenticator};
use crate::signature::{AuthenticatorTrait, VerifyParams};
use crate::{
    base_types::{ObjectID, SuiAddress, dbg_addr},
    crypto::{PublicKey, Signature, SignatureScheme},
    error::SuiError,
    object::Object,
    signature::GenericSignature,
    signature_verification::VerifiedDigestCache,
    transaction::{TEST_ONLY_GAS_UNIT_FOR_TRANSFER, TransactionData},
    utils::{get_zklogin_user_address, keys, make_zklogin_tx},
};
use fastcrypto::encoding::Base64;
use fastcrypto::encoding::Encoding;
use fastcrypto::hash::HashFunction;
use fastcrypto::rsa::{Base64UrlUnpadded, Encoding as _};
use fastcrypto::secp256r1::Secp256r1PublicKey;
use fastcrypto::traits::ToFromBytes;
use p256::pkcs8::DecodePublicKey;
use passkey_authenticator::{Authenticator, UserCheck, UserValidationMethod};
use passkey_client::Client;
use passkey_types::{
    Bytes, Passkey,
    ctap2::{Aaguid, Ctap2Error},
    rand::random_vec,
    webauthn::{
        AttestationConveyancePreference, CredentialCreationOptions, CredentialRequestOptions,
        PublicKeyCredentialCreationOptions, PublicKeyCredentialParameters,
        PublicKeyCredentialRequestOptions, PublicKeyCredentialRpEntity, PublicKeyCredentialType,
        PublicKeyCredentialUserEntity, UserVerificationRequirement,
    },
};
use shared_crypto::intent::{Intent, IntentMessage};
use std::str::FromStr;
use url::Url;

/// Helper struct to initialize passkey client.
pub struct MyUserValidationMethod {}
#[async_trait::async_trait]
impl UserValidationMethod for MyUserValidationMethod {
    type PasskeyItem = Passkey;

    async fn check_user<'a>(
        &self,
        _credential: Option<&'a Passkey>,
        presence: bool,
        verification: bool,
    ) -> Result<UserCheck, Ctap2Error> {
        Ok(UserCheck {
            presence,
            verification,
        })
    }

    fn is_verification_enabled(&self) -> Option<bool> {
        Some(true)
    }

    fn is_presence_enabled(&self) -> bool {
        true
    }
}

/// Response with fields from passkey authentication.
#[derive(Debug)]
pub struct PasskeyResponse<T> {
    user_sig_bytes: Vec<u8>,
    authenticator_data: Vec<u8>,
    client_data_json: String,
    intent_msg: IntentMessage<T>,
    sender: SuiAddress,
}

/// Create a new passkey credential, derives its address
/// and request a signature from passkey for a test transaction.
async fn create_credential_and_sign_test_tx(
    origin: &Url,
    request: CredentialCreationOptions,
) -> PasskeyResponse<TransactionData> {
    create_credential_and_sign_test_tx_with_encoding(origin, request, false)
        .await
        .unwrap()
}

/// This function works like [create_credential_and_sign_test_tx]. If `compact` is set, the public key is in the SEC1
/// compact encoding `0x05 || x`. Returns `None` if that encoding decodes to the negated key, which
/// happens for about half of all keys.
async fn create_credential_and_sign_test_tx_with_encoding(
    origin: &Url,
    request: CredentialCreationOptions,
    compact: bool,
) -> Option<PasskeyResponse<TransactionData>> {
    // Set up authenticator and client.
    let my_aaguid = Aaguid::new_empty();
    let user_validation_method = MyUserValidationMethod {};
    let store: Option<Passkey> = None;
    let my_authenticator = Authenticator::new(my_aaguid, store, user_validation_method);
    let mut my_client = Client::new(my_authenticator);

    // Create credential with the request option.
    let my_webauthn_credential = my_client.register(origin, request, None).await.unwrap();
    let verifying_key = p256::ecdsa::VerifyingKey::from_public_key_der(
        my_webauthn_credential
            .response
            .public_key
            .unwrap()
            .as_slice(),
    )
    .unwrap();

    // Derive its compressed pubkey from DER format.
    let encoded_point = verifying_key.to_encoded_point(false);
    let x = encoded_point.x();
    let y = encoded_point.y();
    let prefix = if y.unwrap()[31] % 2 == 0 { 0x02 } else { 0x03 };
    let mut pk_bytes = vec![prefix];
    pk_bytes.extend_from_slice(x.unwrap());
    if compact {
        let canonical = Secp256r1PublicKey::from_bytes(&pk_bytes).unwrap();
        pk_bytes[0] = 0x05;
        if Secp256r1PublicKey::from_bytes(&pk_bytes).unwrap() != canonical {
            return None;
        }
    }
    let pk = PublicKey::try_from_bytes(SignatureScheme::PasskeyAuthenticator, &pk_bytes).unwrap();

    // Derives its sui address and make a test transaction with it as sender.
    let sender = SuiAddress::from(&pk);
    let recipient = dbg_addr(2);
    let object_id = ObjectID::ZERO;
    let object = Object::immutable_with_id_for_testing(object_id);
    let gas_price = 1000;
    let tx_data = TransactionData::new_transfer_sui(
        recipient,
        sender,
        None,
        object.compute_object_reference(),
        gas_price * TEST_ONLY_GAS_UNIT_FOR_TRANSFER,
        gas_price,
    );
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), tx_data);

    // Compute the challenge as blake2b_hash(intent_msg(tx)). This is the challenge for the passkey to sign.
    let passkey_digest = to_signing_message(&intent_msg);

    // Send the challenge to the passkey to sign with the rp_id.
    let credential_request = CredentialRequestOptions {
        public_key: PublicKeyCredentialRequestOptions {
            challenge: Bytes::from(passkey_digest.to_vec()),
            timeout: None,
            rp_id: Some(String::from(origin.domain().unwrap())),
            allow_credentials: None,
            user_verification: UserVerificationRequirement::default(),
            attestation: Default::default(),
            attestation_formats: None,
            extensions: None,
            hints: None,
        },
    };

    let authenticated_cred = my_client
        .authenticate(origin, credential_request, None)
        .await
        .unwrap();

    // Parse the response, gets the signature from der format and normalize it to lower s.
    let sig_bytes_der = authenticated_cred.response.signature.as_slice();
    let sig = p256::ecdsa::Signature::from_der(sig_bytes_der).unwrap();
    let sig_bytes = sig.normalize_s().unwrap_or(sig).to_bytes();

    // Parse authenticator_data and client_data_json from response.
    let authenticator_data = authenticated_cred.response.authenticator_data.as_slice();
    let client_data_json = authenticated_cred.response.client_data_json.as_slice();

    // Prepare flag || sig || pk.
    let mut user_sig_bytes = vec![SignatureScheme::Secp256r1.flag()];
    user_sig_bytes.extend_from_slice(&sig_bytes);
    user_sig_bytes.extend_from_slice(&pk_bytes);

    Some(PasskeyResponse {
        user_sig_bytes,
        authenticator_data: authenticator_data.to_vec(),
        client_data_json: String::from_utf8_lossy(client_data_json).to_string(),
        intent_msg,
        sender,
    })
}

fn make_credential_creation_option(origin: &Url) -> CredentialCreationOptions {
    let challenge_bytes_from_rp: Bytes = random_vec(32).into();
    let user_entity = PublicKeyCredentialUserEntity {
        id: random_vec(32).into(),
        display_name: "Johnny Passkey".into(),
        name: "jpasskey@example.org".into(),
    };
    CredentialCreationOptions {
        public_key: PublicKeyCredentialCreationOptions {
            rp: PublicKeyCredentialRpEntity {
                id: None, // Leaving the ID as None means use the effective domain
                name: origin.domain().unwrap().into(),
            },
            user: user_entity,
            challenge: challenge_bytes_from_rp,
            pub_key_cred_params: vec![PublicKeyCredentialParameters {
                ty: PublicKeyCredentialType::PublicKey,
                alg: coset::iana::Algorithm::ES256,
            }],
            timeout: None,
            exclude_credentials: None,
            authenticator_selection: None,
            hints: None,
            attestation: AttestationConveyancePreference::None,
            attestation_formats: None,
            extensions: None,
        },
    }
}

#[tokio::test]
async fn test_passkey_serde() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;

    let raw = RawPasskeyAuthenticator {
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
        authenticator_data: response.authenticator_data,
        client_data_json: response.client_data_json,
    };
    let passkey: PasskeyAuthenticator = raw.try_into().unwrap();
    let serialized = bcs::to_bytes(&passkey).unwrap();

    // deser back to passkey authenticator is the same
    let deserialized: PasskeyAuthenticator = bcs::from_bytes(&serialized).unwrap();
    assert_eq!(passkey, deserialized);

    // serde round trip for generic signature is the same
    let signature = GenericSignature::PasskeyAuthenticator(passkey);
    let serialized_str = serde_json::to_string(&signature).unwrap();
    let deserialized: GenericSignature = serde_json::from_str(&serialized_str).unwrap();
    assert_eq!(deserialized.as_ref(), signature.as_ref());
}

#[tokio::test]
async fn test_passkey_authenticator() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;

    let sig = GenericSignature::PasskeyAuthenticator(
        PasskeyAuthenticator::new_for_testing(
            response.authenticator_data,
            response.client_data_json,
            Signature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap(),
    );

    let res = sig.verify_authenticator(
        &response.intent_msg,
        response.sender,
        0,
        &Default::default(),
        Arc::new(VerifiedDigestCache::new_empty()),
    );
    assert!(res.is_ok());
}

#[tokio::test]
async fn test_passkey_in_multisig_gated_by_verify_params() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;

    let passkey = PasskeyAuthenticator::new_for_testing(
        response.authenticator_data,
        response.client_data_json,
        Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    )
    .unwrap();
    let multisig_pk = MultiSigPublicKey::new(vec![passkey.get_pk().unwrap()], vec![1], 1).unwrap();
    let multisig_address = SuiAddress::from(&multisig_pk);
    let sig = GenericSignature::MultiSig(
        MultiSig::combine(
            vec![GenericSignature::PasskeyAuthenticator(passkey)],
            multisig_pk,
        )
        .unwrap(),
    );
    let verify = |params: &VerifyParams| {
        sig.verify_authenticator(
            &response.intent_msg,
            multisig_address,
            0,
            params,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
    };

    // The default accepts a passkey member. With the flag off it is rejected.
    assert!(verify(&VerifyParams::default()).is_ok());
    let off = VerifyParams {
        accept_passkey_in_multisig: false,
        ..Default::default()
    };
    let err = verify(&off).unwrap_err();
    assert!(
        err.to_string()
            .contains("Passkey sig not supported inside multisig"),
        "{err}"
    );
}

#[tokio::test]
async fn test_passkey_fails_invalid_json() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let client_data_json_missing_type = r#"{"challenge":"9-fH7nX8Nb1JvUynz77mv1kXOkGkg1msZb2qhvZssGI","origin":"http://localhost:5173","crossOrigin":false}"#;
    let raw = RawPasskeyAuthenticator {
        authenticator_data: response.authenticator_data.clone(),
        client_data_json: client_data_json_missing_type.to_string(),
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    };
    let res: Result<PasskeyAuthenticator, SuiError> = raw.try_into();
    let err = res.unwrap_err();
    assert_eq!(
        err,
        SuiErrorKind::InvalidSignature {
            error: "Invalid client data json".to_string()
        }
    );
    const CORRECT_LEN: usize = DefaultHash::OUTPUT_SIZE;
    let client_data_json_too_short = format!(
        r#"{{"type":"webauthn.get", "challenge":"{}","origin":"http://localhost:5173","crossOrigin":false, "unknown": "unknown"}}"#,
        Base64UrlUnpadded::encode_string(&[0; CORRECT_LEN - 1])
    );
    let raw = RawPasskeyAuthenticator {
        authenticator_data: response.authenticator_data.clone(),
        client_data_json: client_data_json_too_short,
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    };
    let res: Result<PasskeyAuthenticator, SuiError> = raw.try_into();
    assert!(res.is_err());

    let client_data_json_too_long = format!(
        r#"{{"type":"webauthn.get", "challenge":"{}","origin":"http://localhost:5173","crossOrigin":false, "unknown": "unknown"}}"#,
        Base64UrlUnpadded::encode_string(&[0; CORRECT_LEN + 1])
    );
    let raw_2 = RawPasskeyAuthenticator {
        authenticator_data: response.authenticator_data.clone(),
        client_data_json: client_data_json_too_long,
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    };
    let res_2: Result<PasskeyAuthenticator, SuiError> = raw_2.try_into();
    assert!(res_2.is_err());

    let client_data_json_correct = format!(
        r#"{{"type":"webauthn.get", "challenge":"{}","origin":"http://localhost:5173","crossOrigin":false, "unknown": "unknown"}}"#,
        Base64UrlUnpadded::encode_string(&[0; CORRECT_LEN])
    );
    let raw_3 = RawPasskeyAuthenticator {
        authenticator_data: response.authenticator_data.clone(),
        client_data_json: client_data_json_correct.clone(),
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    };
    let res_3: Result<PasskeyAuthenticator, SuiError> = raw_3.try_into();
    assert!(res_3.is_ok());
}

#[tokio::test]
async fn test_passkey_fails_invalid_challenge() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let fake_client_data_json = r#"{"type":"webauthn.get","challenge":"wrong_base64_encoding","origin":"http://localhost:5173","crossOrigin":false}"#;
    let raw = RawPasskeyAuthenticator {
        authenticator_data: response.authenticator_data,
        client_data_json: fake_client_data_json.to_string(),
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    };
    let res: Result<PasskeyAuthenticator, SuiError> = raw.try_into();
    let err = res.unwrap_err();
    assert_eq!(
        err,
        SuiErrorKind::InvalidSignature {
            error: "Invalid encoded challenge".to_string()
        }
    );
}

#[tokio::test]
async fn test_passkey_fails_wrong_client_data_type() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let fake_client_data_json = r#"{"type":"webauthn.create","challenge":"9-fH7nX8Nb1JvUynz77mv1kXOkGkg1msZb2qhvZssGI","origin":"http://localhost:5173","crossOrigin":false}"#;
    let raw = RawPasskeyAuthenticator {
        authenticator_data: response.authenticator_data,
        client_data_json: fake_client_data_json.to_string(),
        user_signature: Signature::from_bytes(&response.user_sig_bytes).unwrap(),
    };
    let res: Result<PasskeyAuthenticator, SuiError> = raw.try_into();
    let err = res.unwrap_err();
    assert_eq!(
        err,
        SuiErrorKind::InvalidSignature {
            error: "Invalid client data type".to_string()
        }
    );
}

#[tokio::test]
async fn test_real_passkey_output() {
    // response from a real passkey authenticator created in iCloud, from typescript client: https://passkey-example.vercel.app/ (repo: https://github.com/MystenLabs/passkey-example)
    let address =
        SuiAddress::from_str("0x9c0c00e929f08431583dad0e9409b5afb20cdbae0043fa5577f2577dbe88a0db")
            .unwrap();
    let sig = GenericSignature::from_bytes(&Base64::decode("BiUL6eJ3+l0jTWmL4buH5lE8Vxe1+ge6xSU0oczBPpmt+h0AAAAAkwF7InR5cGUiOiJ3ZWJhdXRobi5nZXQiLCJjaGFsbGVuZ2UiOiJ5TzEtb3VBczFBRUsyOWd0X1dJTGM4ZndDdlFjMkhEQmEwX2dTU3RpU1FzIiwib3JpZ2luIjoiaHR0cHM6Ly9wYXNza2V5LWV4YW1wbGUudmVyY2VsLmFwcCIsImNyb3NzT3JpZ2luIjpmYWxzZX1iAu0JsgVDVgBZQJhsl9MUZmUfUkNTh1qCg0zNWFrXfTx3NKuakm8Wqaa3qnfo+s9K2KvfYp8jT8BazhK7bi9YSmsCATpOyeWH387SdhY7+172wODmilJnXx5QcaUnR+3QlEM=").unwrap()).unwrap();
    let tx_data: TransactionData = bcs::from_bytes(&Base64::decode("AAAAAJwMAOkp8IQxWD2tDpQJta+yDNuuAEP6VXfyV32+iKDbARrKzR59iiRcEIbBEBlB283cnWUBeUeKCiMa3UKM6NURNRHQFAAAAAAgVLos3IwH9g4OHDSWiKyUZCvixybPtnDQIeML1f+ErGOcDADpKfCEMVg9rQ6UCbWvsgzbrgBD+lV38ld9voig2+gDAAAAAAAAgIQeAAAAAAAA").unwrap()).unwrap();
    let res = sig.verify_authenticator(
        &IntentMessage::new(Intent::sui_transaction(), tx_data),
        address,
        0,
        &Default::default(),
        Arc::new(VerifiedDigestCache::new_empty()),
    );
    assert!(res.is_ok());
}

#[tokio::test]
async fn test_passkey_compact_public_key_gated_by_protocol_config() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let lenient = VerifyParams {
        accept_passkey_in_multisig: true,
        ..Default::default()
    };
    let strict = lenient.clone().with_secp256r1_strict_public_keys(true);

    // A passkey whose public key is in the compact encoding, standalone and in a multisig.
    // Each attempt succeeds with probability 1/2.
    let mut compact = None;
    for _ in 0..64 {
        let request = make_credential_creation_option(&origin);
        compact = create_credential_and_sign_test_tx_with_encoding(&origin, request, true).await;
        if compact.is_some() {
            break;
        }
    }
    let compact = compact.expect("no key with a valid compact encoding found");
    // A passkey whose public key is in the compressed encoding.
    let request = make_credential_creation_option(&origin);
    let canonical = create_credential_and_sign_test_tx(&origin, request).await;

    let to_passkey = |response: &PasskeyResponse<TransactionData>| {
        PasskeyAuthenticator::new_for_testing(
            response.authenticator_data.clone(),
            response.client_data_json.clone(),
            Signature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap()
    };
    let compact_passkey = to_passkey(&compact);
    let canonical_passkey = to_passkey(&canonical);

    let member = compact_passkey.get_pk().unwrap();
    let multisig_pk = MultiSigPublicKey::new(vec![member], vec![1], 1).unwrap();
    let multisig = MultiSig::combine(
        vec![GenericSignature::PasskeyAuthenticator(
            compact_passkey.clone(),
        )],
        multisig_pk.clone(),
    )
    .unwrap();

    let verify = |params: &VerifyParams| {
        let new_cache = || Arc::new(VerifiedDigestCache::new_empty());
        (
            canonical_passkey
                .verify_claims(&canonical.intent_msg, canonical.sender, params, new_cache())
                .is_ok(),
            compact_passkey
                .verify_claims(&compact.intent_msg, compact.sender, params, new_cache())
                .is_ok(),
            multisig
                .verify_claims(
                    &compact.intent_msg,
                    SuiAddress::from(&multisig_pk),
                    params,
                    new_cache(),
                )
                .is_ok(),
        )
    };
    assert_eq!(verify(&lenient), (true, true, true));
    assert_eq!(verify(&strict), (true, false, false));

    let err = compact_passkey
        .verify_claims(
            &compact.intent_msg,
            compact.sender,
            &strict,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .unwrap_err();
    assert!(
        matches!(err.into_inner(), SuiErrorKind::InvalidSignature { error } if error.contains("compact encoding"))
    );
}

#[tokio::test]
async fn test_denied_schemes_include_nested_schemes() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let passkey = GenericSignature::PasskeyAuthenticator(
        PasskeyAuthenticator::new_for_testing(
            response.authenticator_data,
            response.client_data_json,
            Signature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap(),
    );
    // The ephemeral key is ed25519.
    let (_, _, zklogin) = make_zklogin_tx(get_zklogin_user_address(), false);
    let secp256k1: GenericSignature =
        Signature::new_secure(&response.intent_msg, &keys()[1]).into();

    let passkey_schemes = BTreeSet::from([
        SignatureScheme::PasskeyAuthenticator,
        SignatureScheme::Secp256r1,
    ]);
    let zklogin_schemes = BTreeSet::from([
        SignatureScheme::ZkLoginAuthenticator,
        SignatureScheme::ED25519,
    ]);
    let deny_all = |_| true;
    assert_eq!(passkey.denied_schemes(deny_all).unwrap(), passkey_schemes);
    assert_eq!(zklogin.denied_schemes(deny_all).unwrap(), zklogin_schemes);

    // Denying every scheme except MultiSig reports the schemes of the members.
    let deny_members = |s| s != SignatureScheme::MultiSig;

    for (member, member_schemes) in [
        (passkey, passkey_schemes),
        (zklogin, zklogin_schemes),
        (
            secp256k1.clone(),
            BTreeSet::from([SignatureScheme::Secp256k1]),
        ),
    ] {
        let pk = MultiSigPublicKey::new(vec![member.to_public_key().unwrap()], vec![1], 1).unwrap();
        let multisig = GenericSignature::MultiSig(MultiSig::combine(vec![member], pk).unwrap());
        assert_eq!(
            multisig.denied_schemes(deny_members).unwrap(),
            member_schemes
        );
    }

    let pk = MultiSigPublicKeyLegacy::new(vec![secp256k1.to_public_key().unwrap()], vec![1], 1);
    let legacy = MultiSigLegacy::combine(vec![secp256k1], pk.unwrap()).unwrap();
    assert_eq!(
        GenericSignature::MultiSigLegacy(legacy)
            .denied_schemes(deny_members)
            .unwrap(),
        BTreeSet::from([SignatureScheme::Secp256k1])
    );
}

#[tokio::test]
async fn test_multisig_denied_schemes_with_nested_members() {
    let origin = Url::parse("https://www.sui.io").unwrap();
    let request = make_credential_creation_option(&origin);
    let response = create_credential_and_sign_test_tx(&origin, request).await;
    let passkey = GenericSignature::PasskeyAuthenticator(
        PasskeyAuthenticator::new_for_testing(
            response.authenticator_data,
            response.client_data_json,
            Signature::from_bytes(&response.user_sig_bytes).unwrap(),
        )
        .unwrap(),
    );
    // The ephemeral key is ed25519.
    let (_, _, zklogin) = make_zklogin_tx(get_zklogin_user_address(), false);
    let secp256k1: GenericSignature =
        Signature::new_secure(&response.intent_msg, &keys()[1]).into();

    // Each nested member is paired with a secp256k1 member in a 1-of-2 multisig.
    for (member, member_denied) in [
        (
            passkey,
            [
                SignatureScheme::Secp256r1,
                SignatureScheme::PasskeyAuthenticator,
            ],
        ),
        (
            zklogin,
            [
                SignatureScheme::ED25519,
                SignatureScheme::ZkLoginAuthenticator,
            ],
        ),
    ] {
        let pk = MultiSigPublicKey::new(
            vec![
                member.to_public_key().unwrap(),
                secp256k1.to_public_key().unwrap(),
            ],
            vec![1, 1],
            1,
        )
        .unwrap();
        let both = GenericSignature::MultiSig(
            MultiSig::combine(vec![member.clone(), secp256k1.clone()], pk.clone()).unwrap(),
        );
        let alone = GenericSignature::MultiSig(MultiSig::combine(vec![member], pk).unwrap());
        for scheme in member_denied {
            let is_denied = |s| s == scheme;
            assert!(both.denied_schemes(is_denied).unwrap().is_empty());
            assert_eq!(
                alone.denied_schemes(is_denied).unwrap(),
                BTreeSet::from([scheme])
            );
        }
    }
}
