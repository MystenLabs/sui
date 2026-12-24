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

// OpenSSL 4.1.0 derived the public key from the private scalar 0x01..0x30 and signed the
// Blake2b-256 digest of `secp384r1_test_message`, which it hashed with SHA-384. OpenSSL accepts
// the signature with s and with n - s.
const SECP384R1_TEST_PRIVKEY: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f30";
const SECP384R1_TEST_PUBKEY: &str = "03c76f2283dda95cd49b0ed9e733d2904474e37216f124e13d2c9ab4cf01021c49ad9cabb3d0b97499aef2f0ab313fa028";
const SECP384R1_TEST_UNCOMPRESSED_PUBKEY: &str = "04c76f2283dda95cd49b0ed9e733d2904474e37216f124e13d2c9ab4cf01021c49ad9cabb3d0b97499aef2f0ab313fa02826bc1f83451b5c8962a75caff73588d4400a6296436154fb343c393e91048a6c7bcbadc83cd8a5f26feae883156f92a1";
const SECP384R1_TEST_DIGEST: &str =
    "f890f3fd04bcb51117a8af945f49648455a5370af0c6cfe241f9296e88eae8ff";
const SECP384R1_TEST_LOW_S_SIGNATURE: &str = "5b53cb70b3957131ca6b96939e752857820f5962030b25f7ab9f0212207be39973792dfc82619e63196347fb8ab336a762b1101498b0e06eab730fac284bf7ddeaf9d6a32fa4505b4ea95d5d9db65d3ab38a0f0372394408b80b7db3a83c9bfd";
const SECP384R1_TEST_HIGH_S_SIGNATURE: &str = "5b53cb70b3957131ca6b96939e752857820f5962030b25f7ab9f0212207be39973792dfc82619e63196347fb8ab336a79d4eefeb674f1f91548cf053d7b408221506295cd05bafa478b9f0245680d0a4a48ffeaed677637234e09bb724888d76";
const SECP384R1_TEST_ADDRESS: &str =
    "0x1f96401f0b4d7129fba9e18567c228b098650f219383b2b07ca8c28b5cf6b21f";

fn secp384r1_random_keypair() -> SuiKeyPair {
    SuiKeyPair::Secp384r1(Secp384r1KeyPair::generate(&mut rand::thread_rng()))
}

fn secp384r1_test_keypair() -> SuiKeyPair {
    SuiKeyPair::Secp384r1(
        Secp384r1KeyPair::from_bytes(&Hex::decode(SECP384R1_TEST_PRIVKEY).unwrap()).unwrap(),
    )
}

fn secp384r1_test_message() -> IntentMessage<Foo> {
    IntentMessage::new(Intent::sui_transaction(), Foo("p384".to_string()))
}

fn secp384r1_verify(
    sig: &GenericSignature,
    address: SuiAddress,
    params: &crate::signature::VerifyParams,
) -> SuiResult {
    sig.verify_authenticator(
        &secp384r1_test_message(),
        address,
        0,
        params,
        std::sync::Arc::new(crate::signature_verification::VerifiedDigestCache::new_empty()),
    )
}

#[test]
fn secp384r1_interop_vector_verifies() {
    use crate::signature::VerifyParams;

    let kp = secp384r1_test_keypair();
    let pk = kp.public();
    assert_eq!(pk.as_ref(), Hex::decode(SECP384R1_TEST_PUBKEY).unwrap());
    let address: SuiAddress = (&pk).into();
    assert_eq!(address.to_string(), SECP384R1_TEST_ADDRESS);

    // The vector signs this digest, so the intent message must serialize as the vector assumes.
    let mut hasher = DefaultHash::default();
    bcs::serialize_into(&mut hasher, &secp384r1_test_message()).unwrap();
    assert_eq!(
        hasher.finalize().digest.to_vec(),
        Hex::decode(SECP384R1_TEST_DIGEST).unwrap()
    );

    let envelope = |sig: &str| {
        [
            &[0x09][..],
            &Hex::decode(sig).unwrap(),
            &Hex::decode(SECP384R1_TEST_PUBKEY).unwrap(),
        ]
        .concat()
    };
    let low_s = GenericSignature::from_bytes(&envelope(SECP384R1_TEST_LOW_S_SIGNATURE)).unwrap();
    secp384r1_verify(&low_s, address, &VerifyParams::default()).unwrap();

    // Sui rejects the n - s form, so each signature has one encoding.
    let high_s = GenericSignature::from_bytes(&envelope(SECP384R1_TEST_HIGH_S_SIGNATURE)).unwrap();
    assert!(secp384r1_verify(&high_s, address, &VerifyParams::default()).is_err());
}

#[test]
fn secp384r1_keystore_blob_roundtrip() {
    let kp = secp384r1_random_keypair();
    let blob = kp.to_bytes();
    // flag || 48-byte private scalar
    assert_eq!(blob.len(), 49);
    assert_eq!(blob[0], SignatureScheme::Secp384r1.flag());
    let decoded = SuiKeyPair::from_bytes(&blob).unwrap();
    assert_eq!(kp.public(), decoded.public());
    assert_eq!(blob, decoded.to_bytes());

    let encoded = kp.encode().unwrap();
    let decoded = SuiKeyPair::decode(&encoded).unwrap();
    assert_eq!(kp.public(), decoded.public());
}

#[test]
fn secp384r1_blob_invalid_scalars_rejected() {
    let blob = |scalar: Vec<u8>| [vec![SignatureScheme::Secp384r1.flag()], scalar].concat();
    for len in [0usize, 32, 47, 49] {
        assert!(
            SuiKeyPair::from_bytes(&blob(vec![1; len])).is_err(),
            "flag || {len} bytes must be rejected"
        );
    }
    // Zero and scalars not below the group order are not private keys.
    assert!(SuiKeyPair::from_bytes(&blob(vec![0; 48])).is_err());
    assert!(SuiKeyPair::from_bytes(&blob(vec![0xff; 48])).is_err());
}

#[test]
fn secp384r1_envelope_roundtrip() {
    let kp = secp384r1_random_keypair();
    let sig = kp.sign(b"secp384r1 envelope roundtrip");
    assert_eq!(sig.scheme(), SignatureScheme::Secp384r1);
    // flag || sig(96) || pk(49)
    let bytes = sig.as_ref().to_vec();
    assert_eq!(bytes.len(), 146);
    let parsed = Signature::from_bytes(&bytes).unwrap();
    assert_eq!(parsed, sig);

    let generic = GenericSignature::from_bytes(&bytes).unwrap();
    assert_eq!(generic.as_ref(), &bytes[..]);

    assert!(GenericSignature::from_bytes(&bytes[..145]).is_err());
    let mut long = bytes.clone();
    long.push(0);
    assert!(GenericSignature::from_bytes(&long).is_err());
}

#[test]
fn secp384r1_public_key_encodings() {
    let pk = secp384r1_test_keypair().public();
    let decoded = PublicKey::decode_base64(&pk.encode_base64()).unwrap();
    assert_eq!(pk, decoded);
    assert_eq!(
        PublicKey::try_from_bytes(SignatureScheme::Secp384r1, pk.as_ref()).unwrap(),
        pk
    );

    // Only the compressed encoding is accepted, so each key has one address.
    let uncompressed = Hex::decode(SECP384R1_TEST_UNCOMPRESSED_PUBKEY).unwrap();
    assert!(PublicKey::try_from_bytes(SignatureScheme::Secp384r1, &uncompressed).is_err());
    let mut flagged = vec![SignatureScheme::Secp384r1.flag()];
    flagged.extend_from_slice(&uncompressed);
    assert!(PublicKey::decode_base64(&Base64::encode(&flagged)).is_err());

    // The SEC1 compact encoding 0x05 || x has the same length as the compressed one.
    let mut compact = vec![0x05];
    compact.extend_from_slice(&pk.as_ref()[1..]);
    assert!(PublicKey::try_from_bytes(SignatureScheme::Secp384r1, &compact).is_err());

    // x = 0 is on P-384, and x = p reduces to it modulo p. The decoder must reject
    // x = p, or the point with x = 0 would have two encodings.
    let mut x_zero = vec![0x02];
    x_zero.extend_from_slice(&[0u8; 48]);
    assert!(PublicKey::try_from_bytes(SignatureScheme::Secp384r1, &x_zero).is_ok());
    let x_unreduced = Hex::decode(
        "02fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
    )
    .unwrap();
    assert!(PublicKey::try_from_bytes(SignatureScheme::Secp384r1, &x_unreduced).is_err());
    assert!(PublicKey::try_from_bytes(SignatureScheme::Secp384r1, &pk.as_ref()[..48]).is_err());
}

#[test]
fn secp384r1_verify_secure_intent_message() {
    let kp = secp384r1_random_keypair();
    let address: SuiAddress = (&kp.public()).into();
    let msg = secp384r1_test_message();
    let sig = Signature::new_secure(&msg, &kp);
    assert!(
        sig.verify_secure(&msg, address, SignatureScheme::Secp384r1)
            .is_ok()
    );
    assert!(
        sig.verify_secure(&msg, SuiAddress::ZERO, SignatureScheme::Secp384r1)
            .is_err()
    );
    let other = IntentMessage::new(Intent::sui_transaction(), Foo("p385".to_string()));
    assert!(
        sig.verify_secure(&other, address, SignatureScheme::Secp384r1)
            .is_err()
    );
}

#[test]
fn secp384r1_standalone_gated_by_verify_params() {
    use crate::signature::VerifyParams;

    let kp = secp384r1_random_keypair();
    let address: SuiAddress = (&kp.public()).into();
    let sig = GenericSignature::Signature(Signature::new_secure(&secp384r1_test_message(), &kp));

    // Flag off, as on a network without `secp384r1_auth`: rejected before the verifier runs.
    let err = secp384r1_verify(
        &sig,
        address,
        &VerifyParams::default().with_secp384r1(false),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("secp384r1 signatures not supported"),
        "{err}"
    );
    assert!(secp384r1_verify(&sig, address, &VerifyParams::default()).is_ok());

    // `VerifyParams::new` is what validators build, and it starts with the scheme off.
    let validator_params = VerifyParams::new(
        Default::default(),
        vec![],
        Default::default(),
        true,
        true,
        true,
        None,
        true,
        true,
    );
    assert!(secp384r1_verify(&sig, address, &validator_params).is_err());
    assert!(secp384r1_verify(&sig, address, &validator_params.with_secp384r1(true)).is_ok());
}

#[test]
fn secp384r1_zklogin_ephemeral_rejected() {
    // zkLogin keeps its ephemeral scheme allowlist, which does not include secp384r1.
    use crate::signature::{AuthenticatorTrait, VerifyParams};
    use crate::signature_verification::VerifiedDigestCache;
    use crate::zk_login_authenticator::ZkLoginAuthenticator;
    use crate::zk_login_util::get_zklogin_inputs;
    use std::sync::Arc;

    let kp = secp384r1_random_keypair();
    let msg = IntentMessage::new(Intent::sui_transaction(), Foo("zklogin".to_string()));
    let eph_sig = Signature::new_secure(&msg, &kp);
    let inputs = get_zklogin_inputs();
    let author: SuiAddress = SuiAddress::try_from_unpadded(&inputs).unwrap();
    let authenticator = ZkLoginAuthenticator::new(inputs, 10, eph_sig);
    let generic = GenericSignature::ZkLoginAuthenticator(authenticator);
    // Consensus block validation counts a secp384r1 ephemeral signature as a secp384r1 part.
    assert!(generic.uses_secp384r1());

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
            if error.contains("zkLogin ephemeral signature scheme not supported")),
    );
}

#[test]
fn secp384r1_bcs_pinned() {
    // The BCS tags are consensus-critical: they are serialized inside MultiSig committees.
    let kp = secp384r1_test_keypair();
    let pk = kp.public();
    assert_eq!(
        bcs::to_bytes(&pk).unwrap(),
        [&[6][..], pk.as_ref()].concat()
    );

    let sig = GenericSignature::Signature(Signature::new_secure(&secp384r1_test_message(), &kp));
    // A standalone signature is one byte string: ULEB128(146), then flag || sig || pk.
    assert_eq!(
        bcs::to_bytes(&sig).unwrap(),
        [&[0x92, 0x01][..], sig.as_ref()].concat()
    );
    assert_eq!(
        bcs::to_bytes(&sig.to_compressed().unwrap()).unwrap(),
        [&[6][..], &sig.as_ref()[1..97]].concat()
    );
}

#[test]
fn secp384r1_signature_pinned() {
    // RFC 6979 makes the signature a function of the key and the message. OpenSSL 4.1.0 verifies
    // it against the public key and `SECP384R1_TEST_DIGEST`.
    const PINNED_SIGNATURE: &str = "6f9440773a4a0780d4f9b1ccbabfe51aa06130a273fa568eca66c28abd74281061f0687e1d6489cf919dd4c218cbb1bc06cb047bf4e787ae05fa1cebccace922bb90e2cb29274ae4eef8b87675a6703fa63595579170c796e1f8ecc7ad0bddf1";

    let sig = Signature::new_secure(&secp384r1_test_message(), &secp384r1_test_keypair());
    assert_eq!(
        sig.as_ref(),
        [
            &[0x09][..],
            &Hex::decode(PINNED_SIGNATURE).unwrap(),
            &Hex::decode(SECP384R1_TEST_PUBKEY).unwrap(),
        ]
        .concat()
    );
}

/// Verifies every vector of `secp384r1_verify_vectors.json` with both verification functions and
/// compares the results with the file. The notice in the file describes the vectors.
#[test]
fn secp384r1_verify_vectors() {
    #[derive(serde::Deserialize)]
    struct Vector {
        comment: String,
        pk: String,
        msg: String,
        sig: String,
        verify: bool,
        verify_also_high_s: bool,
    }
    #[derive(serde::Deserialize)]
    struct File {
        vectors: Vec<Vector>,
    }

    let file: File = serde_json::from_str(include_str!("secp384r1_verify_vectors.json")).unwrap();
    for v in &file.vectors {
        let msg = Hex::decode(&v.msg).unwrap();
        // A key or a signature that does not decode cannot verify.
        let decoded = Secp384r1PublicKey::from_bytes(&Hex::decode(&v.pk).unwrap())
            .ok()
            .zip(Secp384r1Signature::from_bytes(&Hex::decode(&v.sig).unwrap()).ok());
        let results = decoded.map_or((false, false), |(pk, sig)| {
            (
                pk.verify(&msg, &sig).is_ok(),
                pk.verify_also_high_s(&msg, &sig).is_ok(),
            )
        });
        assert_eq!(results, (v.verify, v.verify_also_high_s), "{}", v.comment);
    }

    let count = |results| {
        file.vectors
            .iter()
            .filter(|v| (v.verify, v.verify_also_high_s) == results)
            .count()
    };
    assert_eq!(
        (
            count((true, true)),
            count((false, true)),
            count((false, false))
        ),
        (187, 163, 121)
    );
    assert_eq!(file.vectors.len(), 471);
}

/// Decodes every encoding of `sec1_point_decoding_vectors.json` as a public key and compares the
/// result with the file. Nitro attestation decodes the P-384 key of a certificate with
/// `p384::ecdsa::VerifyingKey::from_sec1_bytes`, and fastcrypto decodes a secp256r1 key with the
/// same function of `p256`. The results must not depend on the versions of the `primeorder` and
/// `sec1` crates, which hold the decoding code of both curves.
#[test]
fn sec1_point_decoding_vectors() {
    #[derive(serde::Deserialize)]
    struct Vector {
        comment: String,
        encoded: String,
        point: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct File {
        secp384r1: Vec<Vector>,
        secp256r1: Vec<Vector>,
    }

    let file: File =
        serde_json::from_str(include_str!("sec1_point_decoding_vectors.json")).unwrap();
    let expected = |v: &Vector| v.point.as_ref().map(|point| Hex::decode(point).unwrap());

    for v in &file.secp384r1 {
        let encoded = Hex::decode(&v.encoded).unwrap();
        let point = p384::ecdsa::VerifyingKey::from_sec1_bytes(&encoded)
            .ok()
            .map(|key| key.to_encoded_point(true).as_bytes().to_vec());
        assert_eq!(point, expected(v), "secp384r1: {}", v.comment);
        // A Sui secp384r1 key is the compressed encoding only.
        assert_eq!(
            Secp384r1PublicKey::from_bytes(&encoded).is_ok(),
            point.is_some() && matches!(encoded[0], 0x02 | 0x03),
            "secp384r1: {}",
            v.comment
        );
    }
    for v in &file.secp256r1 {
        let encoded = Hex::decode(&v.encoded).unwrap();
        let point = p256::ecdsa::VerifyingKey::from_sec1_bytes(&encoded)
            .ok()
            .map(|key| key.to_encoded_point(true).as_bytes().to_vec());
        assert_eq!(point, expected(v), "secp256r1: {}", v.comment);
        assert_eq!(
            Secp256r1PublicKey::from_bytes(&encoded).is_ok(),
            point.is_some(),
            "secp256r1: {}",
            v.comment
        );
    }

    for vectors in [&file.secp384r1, &file.secp256r1] {
        let accepted = vectors.iter().filter(|v| v.point.is_some()).count();
        assert_eq!((vectors.len(), accepted), (37, 10));
        // A copied vector would keep the counts and test one case less.
        let distinct: std::collections::HashSet<Vec<u8>> = vectors
            .iter()
            .map(|v| Hex::decode(&v.encoded).unwrap())
            .collect();
        assert_eq!(distinct.len(), vectors.len());
    }
}
