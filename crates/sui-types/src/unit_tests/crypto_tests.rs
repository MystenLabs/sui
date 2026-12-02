// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::crypto::bcs_signable_test::Foo;
use crate::signature::GenericSignature;
use proptest::collection;
use proptest::prelude::*;

#[test]
fn serde_keypair() {
    let skp = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])));
    let encoded = skp.encode().unwrap();
    assert_eq!(
        encoded,
        "suiprivkey1qzdlfxn2qa2lj5uprl8pyhexs02sg2wrhdy7qaq50cqgnffw4c2477kg9h3"
    );
    let decoded = SuiKeyPair::decode(&encoded).unwrap();
    assert_eq!(skp, decoded);
}

#[test]
fn serde_pubkey() {
    let skp = SuiKeyPair::Ed25519(get_key_pair().1);
    let ser = serde_json::to_string(&skp.public()).unwrap();
    assert_eq!(
        ser,
        format!(
            "{{\"Ed25519\":\"{}\"}}",
            Base64::encode(skp.public().as_ref())
        )
    );
}

#[test]
fn serde_round_trip_authority_quorum_sign_info() {
    let info = AuthorityQuorumSignInfo::<true> {
        epoch: 0,
        signature: Default::default(),
        signers_map: RoaringBitmap::new(),
    };
    let ser = serde_json::to_string(&info).unwrap();
    println!("{}", ser);
    let schema = schemars::schema_for!(AuthorityQuorumSignInfo<true>);
    println!("{}", serde_json::to_string_pretty(&schema).unwrap());

    let bytes = bcs::to_bytes(&info).unwrap();
    let info2: AuthorityQuorumSignInfo<true> = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(info.signature.sig, info2.signature.sig);
}

#[test]
fn public_key_equality() {
    let ed_kp1: SuiKeyPair = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed_kp2: SuiKeyPair = SuiKeyPair::Ed25519(get_key_pair().1);
    let k1_kp1: SuiKeyPair = SuiKeyPair::Secp256k1(get_key_pair().1);
    let k1_kp2: SuiKeyPair = SuiKeyPair::Secp256k1(get_key_pair().1);

    let ed_pk1 = ed_kp1.public();
    let ed_pk2 = ed_kp2.public();
    let k1_pk1 = k1_kp1.public();
    let k1_pk2 = k1_kp2.public();

    // reflexivity
    assert_eq!(ed_pk1, ed_pk1);
    assert_eq!(ed_pk2, ed_pk2);
    assert_eq!(k1_pk1, k1_pk1);
    assert_eq!(k1_pk2, k1_pk2);

    // different scheme
    assert_ne!(ed_pk1, k1_pk1);
    assert_ne!(ed_pk1, k1_pk2);
    assert_ne!(ed_pk2, k1_pk1);
    assert_ne!(ed_pk2, k1_pk2);

    // different key
    assert_ne!(ed_pk1, ed_pk2);
    assert_ne!(k1_pk1, k1_pk2);
}

#[test]
fn test_proof_of_possession() {
    let address =
        SuiAddress::from_str("0x1a4623343cd42be47d67314fce0ad042f3c82685544bc91d8c11d24e74ba7357")
            .unwrap();
    let kp: AuthorityKeyPair = get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1;
    let pop = generate_proof_of_possession(&kp, address);
    let mut msg = vec![];
    msg.extend_from_slice(kp.public().as_bytes());
    msg.extend_from_slice(address.as_ref());
    println!("Address: {:?}", address);
    println!("Pubkey: {:?}", Hex::encode(kp.public().as_bytes()));
    println!("Proof of possession: {:?}", Hex::encode(&pop));
    assert!(verify_proof_of_possession(&pop, kp.public(), address).is_ok());

    // Result from: target/debug/sui validator serialize-payload-pop --account-address 0x1a4623343cd42be47d67314fce0ad042f3c82685544bc91d8c11d24e74ba7357 --protocol-public-key 99f25ef61f8032b914636460982c5cc6f134ef1ddae76657f2cbfec1ebfc8d097374080df6fcf0dcb8bc4b0d8e0af5d80ebbff2b4c599f54f42d6312dfc314276078c1cc347ebbbec5198be258513f386b930d02c2749a803e2330955ebd1a10
    let msg = Base64::decode("BQAAgAGZ8l72H4AyuRRjZGCYLFzG8TTvHdrnZlfyy/7B6/yNCXN0CA32/PDcuLxLDY4K9dgOu/8rTFmfVPQtYxLfwxQnYHjBzDR+u77FGYviWFE/OGuTDQLCdJqAPiMwlV69GhAaRiM0PNQr5H1nMU/OCtBC88gmhVRLyR2MEdJOdLpzVwAAAAAAAAAA").unwrap();
    let sig = kp.sign(&msg);
    assert!(verify_proof_of_possession(&sig, kp.public(), address).is_ok());
}

proptest! {
    // Check those functions do not panic
    #[test]
    fn test_get_key_pair_from_bytes(
        bytes in collection::vec(any::<u8>(), 0..1024)
    ){
        let _key_pair = get_key_pair_from_bytes::<AuthorityKeyPair>(&bytes);
        let _key_pair = get_key_pair_from_bytes::<NetworkKeyPair>(&bytes);
        let _key_pair = get_key_pair_from_bytes::<AccountKeyPair>(&bytes);
    }

    #[test]
    fn test_from_signable_bytes(
        bytes in collection::vec(any::<u8>(), 0..1024)
    ){
        let _foo = Foo::from_signable_bytes(&bytes);
    }

    #[test]
    fn test_authority_pk_bytes(
        bytes in collection::vec(any::<u8>(), 0..1024)
    ){
        let _apkb = AuthorityPublicKeyBytes::from_bytes(&bytes);
        let _suisig = Ed25519SuiSignature::from_bytes(&bytes);
        let _suisig = Secp256k1SuiSignature::from_bytes(&bytes);
        let _pk = PublicKey::try_from_bytes(SignatureScheme::BLS12381, &bytes);
        let _pk = PublicKey::try_from_bytes(SignatureScheme::ED25519, &bytes);
        let _pk = PublicKey::try_from_bytes(SignatureScheme::Secp256k1, &bytes);
        let _sig = Signature::from_bytes(&bytes);
    }

    #[test]
    fn test_deserialize_keypair(
        bytes in collection::vec(any::<u8>(), 0..1024)
    ){
        let _skp: Result<SuiKeyPair, _> = bcs::from_bytes(&bytes);
        let _pk: Result<PublicKey, _> = bcs::from_bytes(&bytes);
    }


}

// Same seed as the pq-sigs-ts "digest-msg" interop vector; only the golden
// test needs it, everything else uses a fresh random keypair.
const MLDSA65_TEST_SEED: [u8; 32] = [2; 32];
const MLDSA65_TEST_ADDRESS: &str =
    "0xa44576e02f83a9e1bddac6fd742a77931d1689d9a61122eb3125dee425f6dd36";

fn mldsa65_random_keypair() -> SuiKeyPair {
    SuiKeyPair::MLDSA65(MLDSA65KeyPair::generate(&mut rand::thread_rng()))
}

#[test]
fn mldsa65_address_golden() {
    // Pins blake2b256(flag || pk) end to end.
    let kp = SuiKeyPair::MLDSA65(MLDSA65KeyPair::from_bytes(&MLDSA65_TEST_SEED).unwrap());
    let address: SuiAddress = (&kp.public()).into();
    assert_eq!(address.to_string(), MLDSA65_TEST_ADDRESS);
}

#[test]
fn mldsa65_keystore_blob_roundtrip() {
    let kp = mldsa65_random_keypair();
    let blob = kp.to_bytes();
    // flag || 32-byte seed
    assert_eq!(blob.len(), 33);
    assert_eq!(blob[0], SignatureScheme::MLDSA65.flag());
    let decoded = SuiKeyPair::from_bytes(&blob).unwrap();
    assert_eq!(kp.public(), decoded.public());
    assert_eq!(blob, decoded.to_bytes());

    let encoded = kp.encode().unwrap();
    let decoded = SuiKeyPair::decode(&encoded).unwrap();
    assert_eq!(kp.public(), decoded.public());
}

#[test]
fn mldsa65_blob_wrong_lengths_rejected() {
    // The 4,032-byte expanded key must never be accepted as a keystore blob.
    for len in [0usize, 31, 33, 4032] {
        let mut blob = vec![SignatureScheme::MLDSA65.flag()];
        blob.extend(std::iter::repeat_n(0u8, len));
        assert!(
            SuiKeyPair::from_bytes(&blob).is_err(),
            "flag || {len} bytes must be rejected"
        );
    }
    assert!(SuiKeyPair::from_bytes(&[]).is_err());
    let mut blob = mldsa65_random_keypair().to_bytes();
    blob.push(0);
    assert!(SuiKeyPair::from_bytes(&blob).is_err());
}

#[test]
fn mldsa65_envelope_roundtrip() {
    let kp = mldsa65_random_keypair();
    // Signing is hedged, so only the roundtrip can be pinned.
    let sig = kp.sign(b"mldsa envelope roundtrip");
    assert_eq!(sig.scheme().flag(), SignatureScheme::MLDSA65.flag());
    // flag || sig(3,309) || pk(1,952)
    let bytes = sig.as_ref().to_vec();
    assert_eq!(bytes.len(), 5262);
    let parsed = Signature::from_bytes(&bytes).unwrap();
    assert_eq!(parsed, sig);
    assert_eq!(parsed.as_ref(), &bytes[..]);
}

#[test]
fn mldsa65_verify_secure_intent_message() {
    let kp = mldsa65_random_keypair();
    let address: SuiAddress = (&kp.public()).into();
    let msg = IntentMessage::new(Intent::sui_transaction(), Foo("mldsa65".to_string()));
    let sig = Signature::new_secure(&msg, &kp);
    assert!(
        sig.verify_secure(&msg, address, SignatureScheme::MLDSA65)
            .is_ok()
    );
    assert!(
        sig.verify_secure(&msg, SuiAddress::ZERO, SignatureScheme::MLDSA65)
            .is_err()
    );
}

#[test]
fn mldsa65_standalone_gated_by_verify_params() {
    use crate::signature::VerifyParams;
    use crate::signature_verification::VerifiedDigestCache;
    use std::sync::Arc;

    let kp = mldsa65_random_keypair();
    let address: SuiAddress = (&kp.public()).into();
    let msg = IntentMessage::new(Intent::sui_transaction(), Foo("mldsa65".to_string()));
    let sig = GenericSignature::Signature(Signature::new_secure(&msg, &kp));
    let verify = |params: &VerifyParams| {
        sig.verify_authenticator(
            &msg,
            address,
            0,
            params,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
    };

    // Flag off, as on a network without `mldsa65_auth`: rejected before the verifier runs.
    let err = verify(&VerifyParams::default().with_mldsa65_in_multisig(false)).unwrap_err();
    assert!(
        err.to_string()
            .contains("ML-DSA-65 signatures not supported"),
        "{err}"
    );
    assert!(verify(&VerifyParams::default()).is_ok());

    // Classical schemes are untouched by the gate.
    let ed = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed_address: SuiAddress = (&ed.public()).into();
    let ed_sig = GenericSignature::Signature(Signature::new_secure(&msg, &ed));
    assert!(
        ed_sig
            .verify_authenticator(
                &msg,
                ed_address,
                0,
                &VerifyParams::default(),
                Arc::new(VerifiedDigestCache::new_empty()),
            )
            .is_ok()
    );
}

#[test]
fn mldsa65_parses_as_generic_signature() {
    // Network acceptance is decided separately, by the `mldsa65_auth` gate in
    // `check_user_signature_protocol_compatibility`.
    let kp = mldsa65_random_keypair();
    let sig = kp.sign(b"message");
    let generic = GenericSignature::from_bytes(sig.as_ref()).unwrap();
    assert!(matches!(generic, GenericSignature::Signature(_)));
    assert_eq!(generic.as_ref(), sig.as_ref());

    // Truncated or over-long envelopes still fail to parse.
    assert!(GenericSignature::from_bytes(&sig.as_ref()[..sig.as_ref().len() - 1]).is_err());
    let mut long = sig.as_ref().to_vec();
    long.push(0);
    assert!(GenericSignature::from_bytes(&long).is_err());
}

#[test]
fn mldsa65_public_key_decode() {
    let kp = mldsa65_random_keypair();
    let pk = kp.public();
    let encoded = pk.encode_base64();
    let decoded = PublicKey::decode_base64(&encoded).unwrap();
    assert_eq!(pk, decoded);
    let mut bytes = vec![SignatureScheme::MLDSA65.flag()];
    bytes.extend_from_slice(&pk.as_ref()[..1951]);
    assert!(PublicKey::decode_base64(&Base64::encode(&bytes)).is_err());
    assert!(PublicKey::try_from_bytes(SignatureScheme::MLDSA65, &pk.as_ref()[..1951]).is_err());
}

#[test]
fn mldsa65_zklogin_ephemeral_rejected() {
    // verify_claims must reject an ML-DSA ephemeral key explicitly.
    use crate::signature::{AuthenticatorTrait, VerifyParams};
    use crate::signature_verification::VerifiedDigestCache;
    use crate::zk_login_authenticator::ZkLoginAuthenticator;
    use crate::zk_login_util::get_zklogin_inputs;
    use std::sync::Arc;

    let kp = mldsa65_random_keypair();
    let msg = IntentMessage::new(Intent::sui_transaction(), Foo("zklogin".to_string()));
    let eph_sig = Signature::new_secure(&msg, &kp);
    let inputs = get_zklogin_inputs();
    let author: SuiAddress = SuiAddress::try_from_unpadded(&inputs).unwrap();
    let authenticator = ZkLoginAuthenticator::new(inputs, 10, eph_sig);
    let generic = GenericSignature::ZkLoginAuthenticator(authenticator);

    let parsed = GenericSignature::from_bytes(generic.as_ref()).unwrap();
    let GenericSignature::ZkLoginAuthenticator(parsed_auth) = parsed else {
        panic!("expected zklogin authenticator");
    };
    let res = parsed_auth
        .verify_claims(
            &msg,
            author,
            &VerifyParams::default(),
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner());
    assert!(
        matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
            if error.contains("zkLogin ephemeral signature scheme not supported"))
    );
}

#[test]
fn zklogin_compact_secp256r1_ephemeral_key_gated_by_protocol_config() {
    use crate::signature::{AuthenticatorTrait, VerifyParams};
    use crate::signature_verification::VerifiedDigestCache;
    use crate::zk_login_authenticator::ZkLoginAuthenticator;
    use crate::zk_login_util::get_zklogin_inputs;
    use fastcrypto::secp256r1::{Secp256r1KeyPair, Secp256r1PublicKey};
    use std::sync::Arc;

    // Find a key whose SEC1 compact encoding 0x05 || x decodes to the key itself. Each attempt
    // succeeds with probability 1/2.
    let mut rng = StdRng::from_seed([0; 32]);
    let (kp, compact) = (0..64)
        .find_map(|_| {
            let kp = Secp256r1KeyPair::generate(&mut rng);
            let mut compact = kp.public().as_bytes().to_vec();
            compact[0] = 0x05;
            (Secp256r1PublicKey::from_bytes(&compact).unwrap() == *kp.public())
                .then(|| (SuiKeyPair::Secp256r1(kp), compact))
        })
        .expect("no key with a valid compact encoding found");

    // An ephemeral signature that carries the compact encoding of its public key.
    let msg = IntentMessage::new(Intent::sui_transaction(), Foo("zklogin".to_string()));
    let mut sig_bytes = Signature::new_secure(&msg, &kp).as_ref().to_vec();
    let pk_start = sig_bytes.len() - compact.len();
    sig_bytes[pk_start..].copy_from_slice(&compact);
    let eph_sig = Signature::from_bytes(&sig_bytes).unwrap();

    let inputs = get_zklogin_inputs();
    let author = SuiAddress::try_from_unpadded(&inputs).unwrap();
    let authenticator = ZkLoginAuthenticator::new(inputs, 10, eph_sig);
    let verify = |params: &VerifyParams| match authenticator
        .verify_claims(
            &msg,
            author,
            params,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner())
    {
        Err(crate::error::SuiErrorKind::InvalidSignature { error }) => {
            error.contains("compact encoding")
        }
        _ => false,
    };

    // The test proof does not bind this ephemeral key, so verification fails in both cases. Only
    // the strict check fails with the compact encoding error.
    assert!(!verify(&VerifyParams::default()));
    assert!(verify(
        &VerifyParams::default().with_secp256r1_strict_public_keys(true)
    ));
}

#[test]
fn mldsa65_bcs_variant_index_pinned() {
    // The BCS tag is consensus-critical (serialized inside MultiSig committees).
    let kp = mldsa65_random_keypair();
    assert_eq!(bcs::to_bytes(&kp.public()).unwrap()[0], 5);
}

#[test]
fn mldsa65_fixed_signature_verifies_and_pins_bcs() {
    use crate::signature::VerifyParams;
    use crate::signature_verification::VerifiedDigestCache;
    use std::sync::Arc;

    // Signing here is hedged, so the signature comes from a file. @noble/post-quantum 0.6.1
    // produced it from MLDSA65_TEST_SEED with rnd = [0x42; 32], over the Blake2b-256 digest
    // of the intent message below.
    let sig = Hex::decode(include_str!("mldsa65_signature.hex").trim()).unwrap();
    assert_eq!(sig.len(), 3309);
    let pk = SuiKeyPair::MLDSA65(MLDSA65KeyPair::from_bytes(&MLDSA65_TEST_SEED).unwrap()).public();
    let address: SuiAddress = (&pk).into();
    assert_eq!(address.to_string(), MLDSA65_TEST_ADDRESS);

    let envelope = [&[0x07][..], &sig, pk.as_ref()].concat();
    let generic = GenericSignature::from_bytes(&envelope).unwrap();
    let msg = IntentMessage::new(Intent::sui_transaction(), Foo("mldsa65".to_string()));
    generic
        .verify_authenticator(
            &msg,
            address,
            0,
            &VerifyParams::default(),
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .unwrap();

    // A standalone signature is one byte string: ULEB128(5262), then flag || sig || pk.
    assert_eq!(
        bcs::to_bytes(&generic).unwrap(),
        [&[0x8e, 0x29][..], &envelope].concat()
    );
    // A multisig member is the enum tag, then the bytes with no length prefix.
    assert_eq!(
        bcs::to_bytes(&pk).unwrap(),
        [&[5][..], pk.as_ref()].concat()
    );
    assert_eq!(
        bcs::to_bytes(&generic.to_compressed().unwrap()).unwrap(),
        [&[5][..], &sig].concat()
    );
}
