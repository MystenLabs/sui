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

// ===========================================================================
// SignatureScheme flag round-trip tests
// ===========================================================================

#[test]
fn signature_scheme_flag_round_trip() {
    let schemes = [
        (SignatureScheme::ED25519, 0x00),
        (SignatureScheme::Secp256k1, 0x01),
        (SignatureScheme::Secp256r1, 0x02),
        (SignatureScheme::MultiSig, 0x03),
        (SignatureScheme::BLS12381, 0x04),
        (SignatureScheme::ZkLoginAuthenticator, 0x05),
        (SignatureScheme::PasskeyAuthenticator, 0x06),
    ];
    for (scheme, expected_flag) in &schemes {
        assert_eq!(scheme.flag(), *expected_flag);
        let recovered = SignatureScheme::from_flag_byte(expected_flag).unwrap();
        assert_eq!(*scheme, recovered);
    }
}

#[test]
fn signature_scheme_from_flag_invalid() {
    assert!(SignatureScheme::from_flag_byte(&0x07).is_err());
    assert!(SignatureScheme::from_flag_byte(&0xFF).is_err());
    assert!(SignatureScheme::from_flag("999").is_err());
    assert!(SignatureScheme::from_flag("abc").is_err());
}

#[test]
fn signature_scheme_from_flag_string() {
    assert_eq!(
        SignatureScheme::from_flag("0").unwrap(),
        SignatureScheme::ED25519
    );
    assert_eq!(
        SignatureScheme::from_flag("1").unwrap(),
        SignatureScheme::Secp256k1
    );
    assert_eq!(
        SignatureScheme::from_flag("2").unwrap(),
        SignatureScheme::Secp256r1
    );
}

// ===========================================================================
// SuiKeyPair encode/decode tests for all schemes
// ===========================================================================

#[test]
fn keypair_encode_decode_secp256k1() {
    let kp = SuiKeyPair::Secp256k1(Secp256k1KeyPair::generate(&mut StdRng::from_seed([1; 32])));
    let encoded = kp.encode().unwrap();
    assert!(encoded.starts_with("suiprivkey"));
    let decoded = SuiKeyPair::decode(&encoded).unwrap();
    assert_eq!(kp, decoded);
}

#[test]
fn keypair_encode_decode_secp256r1() {
    let kp = SuiKeyPair::Secp256r1(Secp256r1KeyPair::generate(&mut StdRng::from_seed([2; 32])));
    let encoded = kp.encode().unwrap();
    assert!(encoded.starts_with("suiprivkey"));
    let decoded = SuiKeyPair::decode(&encoded).unwrap();
    assert_eq!(kp, decoded);
}

#[test]
fn keypair_from_bytes_empty_fails() {
    assert!(SuiKeyPair::from_bytes(&[]).is_err());
}

#[test]
fn keypair_from_bytes_invalid_flag_fails() {
    // Flag 0xFF is not a valid signature scheme
    let mut bytes = vec![0xFF];
    bytes.extend_from_slice(&[0u8; 64]);
    assert!(SuiKeyPair::from_bytes(&bytes).is_err());
}

#[test]
fn keypair_to_bytes_from_bytes_round_trip_all_schemes() {
    let seeds: [(u8, fn(StdRng) -> SuiKeyPair); 3] = [
        (0, |mut rng| {
            SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut rng))
        }),
        (1, |mut rng| {
            SuiKeyPair::Secp256k1(Secp256k1KeyPair::generate(&mut rng))
        }),
        (2, |mut rng| {
            SuiKeyPair::Secp256r1(Secp256r1KeyPair::generate(&mut rng))
        }),
    ];
    for (seed, make_kp) in &seeds {
        let kp = make_kp(StdRng::from_seed([*seed; 32]));
        let bytes = kp.to_bytes();
        let recovered = SuiKeyPair::from_bytes(&bytes).unwrap();
        assert_eq!(kp, recovered);
    }
}

#[test]
fn keypair_base64_round_trip() {
    let kp = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([5; 32])));
    let b64 = kp.encode_base64();
    let recovered = SuiKeyPair::decode_base64(&b64).unwrap();
    assert_eq!(kp, recovered);
}

#[test]
fn keypair_copy_preserves_equality() {
    let kp = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([3; 32])));
    let kp_copy = kp.copy();
    assert_eq!(kp, kp_copy);
    assert_eq!(kp.public(), kp_copy.public());
}

#[test]
fn keypair_serde_json_round_trip() {
    let kp = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([4; 32])));
    let json = serde_json::to_string(&kp).unwrap();
    let recovered: SuiKeyPair = serde_json::from_str(&json).unwrap();
    assert_eq!(kp, recovered);
}

// ===========================================================================
// PublicKey tests
// ===========================================================================

#[test]
fn public_key_flag_matches_scheme() {
    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let k1_kp = SuiKeyPair::Secp256k1(get_key_pair().1);
    let r1_kp = SuiKeyPair::Secp256r1(get_key_pair().1);

    assert_eq!(ed_kp.public().flag(), SignatureScheme::ED25519.flag());
    assert_eq!(k1_kp.public().flag(), SignatureScheme::Secp256k1.flag());
    assert_eq!(r1_kp.public().flag(), SignatureScheme::Secp256r1.flag());

    assert_eq!(ed_kp.public().scheme(), SignatureScheme::ED25519);
    assert_eq!(k1_kp.public().scheme(), SignatureScheme::Secp256k1);
    assert_eq!(r1_kp.public().scheme(), SignatureScheme::Secp256r1);
}

#[test]
fn public_key_base64_encode_decode_round_trip() {
    let kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let pk = kp.public();
    let encoded = pk.encode_base64();
    let decoded = PublicKey::decode_base64(&encoded).unwrap();
    assert_eq!(pk, decoded);
}

#[test]
fn public_key_base64_decode_invalid_flag() {
    // Construct a base64 string with an invalid flag byte (0xFF)
    let mut bytes = vec![0xFF];
    bytes.extend_from_slice(&[0u8; 32]);
    let encoded = Base64::encode(&bytes);
    assert!(PublicKey::decode_base64(&encoded).is_err());
}

#[test]
fn public_key_base64_decode_empty() {
    let encoded = Base64::encode(&[]);
    assert!(PublicKey::decode_base64(&encoded).is_err());
}

#[test]
fn public_key_try_from_bytes_unsupported_scheme() {
    assert!(PublicKey::try_from_bytes(SignatureScheme::MultiSig, &[0u8; 32]).is_err());
    assert!(PublicKey::try_from_bytes(SignatureScheme::ZkLoginAuthenticator, &[0u8; 32]).is_err());
    assert!(PublicKey::try_from_bytes(SignatureScheme::BLS12381, &[0u8; 32]).is_err());
}

#[test]
fn public_key_try_from_bytes_passkey() {
    // Passkey uses secp256r1 public key internally
    let kp = Secp256r1KeyPair::generate(&mut StdRng::from_seed([7; 32]));
    let pk_bytes = kp.public().as_bytes().to_vec();
    let pk = PublicKey::try_from_bytes(SignatureScheme::PasskeyAuthenticator, &pk_bytes).unwrap();
    assert_eq!(pk.scheme(), SignatureScheme::PasskeyAuthenticator);
}

#[test]
fn public_key_from_str_round_trip() {
    let kp = SuiKeyPair::Secp256k1(get_key_pair().1);
    let pk = kp.public();
    let s = pk.encode_base64();
    let recovered = PublicKey::from_str(&s).unwrap();
    assert_eq!(pk, recovered);
}

// ===========================================================================
// ZkLoginPublicIdentifier tests
// ===========================================================================

#[test]
fn zklogin_public_identifier_new_and_validate() {
    let iss = "https://accounts.google.com";
    let address_seed =
        Bn254FrElement::from_str("1234567890123456789012345678901234567890").unwrap();
    let zk_id = ZkLoginPublicIdentifier::new(iss, &address_seed).unwrap();
    assert!(zk_id.validate().is_ok());

    // First byte is iss length
    assert_eq!(zk_id.0[0] as usize, iss.len());
    // Next bytes are iss
    assert_eq!(&zk_id.0[1..1 + iss.len()], iss.as_bytes());
}

#[test]
fn zklogin_public_identifier_validate_empty_bytes() {
    let zk_id = ZkLoginPublicIdentifier(vec![]);
    assert!(zk_id.validate().is_err());
}

#[test]
fn zklogin_public_identifier_validate_truncated_iss() {
    // iss_len says 50 bytes but we only provide 5
    let mut bytes = vec![50u8];
    bytes.extend_from_slice(b"short");
    let zk_id = ZkLoginPublicIdentifier(bytes);
    assert!(zk_id.validate().is_err());
}

#[test]
fn zklogin_public_identifier_validate_invalid_utf8_iss() {
    // iss_len = 4, then 4 bytes of invalid UTF-8
    let bytes = vec![4, 0xFF, 0xFE, 0xFD, 0xFC, 0, 0, 0, 0];
    let zk_id = ZkLoginPublicIdentifier(bytes);
    assert!(zk_id.validate().is_err());
}

#[test]
fn zklogin_public_identifier_validate_oversized_address_seed() {
    // Valid iss but address seed > 32 bytes
    let iss = "test";
    let mut bytes = vec![iss.len() as u8];
    bytes.extend_from_slice(iss.as_bytes());
    bytes.extend_from_slice(&[0u8; 33]); // 33 bytes > 32
    let zk_id = ZkLoginPublicIdentifier(bytes);
    assert!(zk_id.validate().is_err());
}

#[test]
fn zklogin_public_identifier_validate_no_address_seed() {
    // Valid iss of length 3, but no address seed bytes at all (still valid: empty seed <= 32)
    let iss = "abc";
    let mut bytes = vec![iss.len() as u8];
    bytes.extend_from_slice(iss.as_bytes());
    let zk_id = ZkLoginPublicIdentifier(bytes);
    // Empty address seed has length 0 which is <= 32, should be OK
    assert!(zk_id.validate().is_ok());
}

// ===========================================================================
// ZkLoginPublicIdentifier accessor tests
// ===========================================================================

#[test]
fn zklogin_public_identifier_iss_accessor() {
    let iss = "https://accounts.google.com";
    let address_seed =
        Bn254FrElement::from_str("1234567890123456789012345678901234567890").unwrap();
    let zk_id = ZkLoginPublicIdentifier::new(iss, &address_seed).unwrap();
    assert_eq!(zk_id.iss().unwrap(), iss);
}

#[test]
fn zklogin_public_identifier_address_seed_bytes_accessor() {
    let iss = "https://accounts.google.com";
    let address_seed =
        Bn254FrElement::from_str("1234567890123456789012345678901234567890").unwrap();
    let zk_id = ZkLoginPublicIdentifier::new(iss, &address_seed).unwrap();
    let seed_bytes = zk_id.address_seed_bytes().unwrap();
    assert_eq!(seed_bytes.len(), 32); // padded to 32 bytes
    assert_eq!(seed_bytes, &address_seed.padded());
}

#[test]
fn zklogin_public_identifier_iss_on_empty_fails() {
    let zk_id = ZkLoginPublicIdentifier(vec![]);
    assert!(zk_id.iss().is_err());
}

// ===========================================================================
// SuiKeyPair::scheme() tests
// ===========================================================================

#[test]
fn keypair_scheme() {
    let ed = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])));
    let k1 = SuiKeyPair::Secp256k1(Secp256k1KeyPair::generate(&mut StdRng::from_seed([1; 32])));
    let r1 = SuiKeyPair::Secp256r1(Secp256r1KeyPair::generate(&mut StdRng::from_seed([2; 32])));

    assert_eq!(ed.scheme(), SignatureScheme::ED25519);
    assert_eq!(k1.scheme(), SignatureScheme::Secp256k1);
    assert_eq!(r1.scheme(), SignatureScheme::Secp256r1);

    // scheme should match public key's scheme
    assert_eq!(ed.scheme(), ed.public().scheme());
    assert_eq!(k1.scheme(), k1.public().scheme());
    assert_eq!(r1.scheme(), r1.public().scheme());
}

// ===========================================================================
// Signature creation and verification tests
// ===========================================================================

#[test]
fn ed25519_sign_and_verify_secure() {
    let (addr, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let msg = b"test message for signing";
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), msg.to_vec());
    let sig = Signature::new_secure(&intent_msg, &sui_kp);
    assert!(sig
        .verify_secure(&intent_msg, addr, SignatureScheme::ED25519)
        .is_ok());
}

#[test]
fn secp256k1_sign_and_verify_secure() {
    let (addr, kp): (SuiAddress, Secp256k1KeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Secp256k1(kp);
    let msg = b"secp256k1 test message";
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), msg.to_vec());
    let sig = Signature::new_secure(&intent_msg, &sui_kp);
    assert!(sig
        .verify_secure(&intent_msg, addr, SignatureScheme::Secp256k1)
        .is_ok());
}

#[test]
fn secp256r1_sign_and_verify_secure() {
    let (addr, kp): (SuiAddress, Secp256r1KeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Secp256r1(kp);
    let msg = b"secp256r1 test message";
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), msg.to_vec());
    let sig = Signature::new_secure(&intent_msg, &sui_kp);
    assert!(sig
        .verify_secure(&intent_msg, addr, SignatureScheme::Secp256r1)
        .is_ok());
}

#[test]
fn verify_secure_wrong_address_fails() {
    let (_addr, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let (wrong_addr, _): (SuiAddress, AccountKeyPair) = get_key_pair();
    let msg = b"wrong address test";
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), msg.to_vec());
    let sig = Signature::new_secure(&intent_msg, &sui_kp);
    assert!(sig
        .verify_secure(&intent_msg, wrong_addr, SignatureScheme::ED25519)
        .is_err());
}

#[test]
fn verify_secure_wrong_message_fails() {
    let (addr, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let msg1 = b"original message";
    let msg2 = b"tampered message";
    let intent_msg1 = IntentMessage::new(Intent::sui_transaction(), msg1.to_vec());
    let intent_msg2 = IntentMessage::new(Intent::sui_transaction(), msg2.to_vec());
    let sig = Signature::new_secure(&intent_msg1, &sui_kp);
    assert!(sig
        .verify_secure(&intent_msg2, addr, SignatureScheme::ED25519)
        .is_err());
}

// ===========================================================================
// Signature parsing tests
// ===========================================================================

#[test]
fn signature_from_bytes_empty_fails() {
    assert!(Signature::from_bytes(&[]).is_err());
}

#[test]
fn signature_from_bytes_invalid_flag_fails() {
    let mut bytes = vec![0xFF];
    bytes.extend_from_slice(&[0u8; 100]);
    assert!(Signature::from_bytes(&bytes).is_err());
}

#[test]
fn signature_from_str_round_trip() {
    let (_, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let sig = Signer::sign(&sui_kp, b"hello");
    let b64 = Base64::encode(sig.as_ref());
    let recovered = Signature::from_str(&b64).unwrap();
    assert_eq!(sig, recovered);
}

#[test]
fn signature_serde_json_round_trip() {
    let (_, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let sig: Signature = Signer::sign(&sui_kp, b"test serde");
    let json = serde_json::to_string(&sig).unwrap();
    let recovered: Signature = serde_json::from_str(&json).unwrap();
    assert_eq!(sig, recovered);
}

#[test]
fn signature_bcs_round_trip() {
    let (_, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let sig: Signature = Signer::sign(&sui_kp, b"test bcs");
    let bytes = bcs::to_bytes(&sig).unwrap();
    let recovered: Signature = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(sig, recovered);
}

// ===========================================================================
// SuiSignature trait tests (signature_bytes / public_key_bytes / scheme)
// ===========================================================================

#[test]
fn sui_signature_inner_components_ed25519() {
    let (_, kp): (SuiAddress, AccountKeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Ed25519(kp);
    let sig: Signature = Signer::sign(&sui_kp, b"component test");
    assert_eq!(sig.scheme(), SignatureScheme::ED25519);
    // signature_bytes length should be Ed25519Signature::LENGTH
    assert_eq!(sig.signature_bytes().len(), Ed25519Signature::LENGTH);
    // public_key_bytes length should be Ed25519PublicKey::LENGTH
    assert_eq!(sig.public_key_bytes().len(), Ed25519PublicKey::LENGTH);
    // public key extracted from sig should match original
    assert_eq!(sig.public_key_bytes(), sui_kp.public().as_ref());
}

#[test]
fn sui_signature_inner_components_secp256k1() {
    let (_, kp): (SuiAddress, Secp256k1KeyPair) = get_key_pair();
    let sui_kp = SuiKeyPair::Secp256k1(kp);
    let sig: Signature = Signer::sign(&sui_kp, b"k1 component test");
    assert_eq!(sig.scheme(), SignatureScheme::Secp256k1);
    assert_eq!(sig.signature_bytes().len(), Secp256k1Signature::LENGTH);
    assert_eq!(sig.public_key_bytes().len(), Secp256k1PublicKey::LENGTH);
    assert_eq!(sig.public_key_bytes(), sui_kp.public().as_ref());
}

// ===========================================================================
// RandomnessRound tests
// ===========================================================================

#[test]
fn randomness_round_arithmetic() {
    let r1 = RandomnessRound(10);
    let r2 = RandomnessRound(3);
    assert_eq!(r1 + r2, RandomnessRound(13));
    assert_eq!(r1 - r2, RandomnessRound(7));
    assert_eq!(r1 + 5u64, RandomnessRound(15));
    assert_eq!(r1 - 5u64, RandomnessRound(5));
}

#[test]
fn randomness_round_checked_sub() {
    let r = RandomnessRound(10);
    assert_eq!(r.checked_sub(5), Some(RandomnessRound(5)));
    assert_eq!(r.checked_sub(10), Some(RandomnessRound(0)));
    assert_eq!(r.checked_sub(11), None);

    let r0 = RandomnessRound(0);
    assert_eq!(r0.checked_sub(0), Some(RandomnessRound(0)));
    assert_eq!(r0.checked_sub(1), None);
}

#[test]
fn randomness_round_is_zero() {
    assert!(RandomnessRound(0).is_zero());
    assert!(!RandomnessRound(1).is_zero());
    assert!(!RandomnessRound(u64::MAX).is_zero());
}

#[test]
fn randomness_round_checked_add() {
    let r = RandomnessRound(u64::MAX - 1);
    assert_eq!(r.checked_add(1), Some(RandomnessRound(u64::MAX)));
    assert_eq!(r.checked_add(2), None);

    let r0 = RandomnessRound(0);
    assert_eq!(r0.checked_add(0), Some(RandomnessRound(0)));
    assert_eq!(r0.checked_add(u64::MAX), Some(RandomnessRound(u64::MAX)));
}

#[test]
fn randomness_round_display() {
    let r = RandomnessRound(42);
    assert_eq!(format!("{}", r), "42");
}

#[test]
fn randomness_round_signature_message_deterministic() {
    let r1 = RandomnessRound(100);
    let r2 = RandomnessRound(100);
    assert_eq!(r1.signature_message(), r2.signature_message());

    let r3 = RandomnessRound(101);
    assert_ne!(r1.signature_message(), r3.signature_message());
}

#[test]
fn randomness_round_signature_message_prefix() {
    let r = RandomnessRound(0);
    let msg = r.signature_message();
    assert!(msg.starts_with(b"random_beacon round "));
}

#[test]
fn randomness_round_ordering() {
    let r1 = RandomnessRound(1);
    let r2 = RandomnessRound(2);
    assert!(r1 < r2);
    assert!(r2 > r1);
    assert_eq!(r1, RandomnessRound(1));
}

#[test]
fn randomness_round_serde_round_trip() {
    let r = RandomnessRound(12345);
    let bytes = bcs::to_bytes(&r).unwrap();
    let recovered: RandomnessRound = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(r, recovered);
}

// ===========================================================================
// AuthorityPublicKeyBytes tests
// ===========================================================================

#[test]
fn authority_public_key_bytes_from_bytes_wrong_length() {
    assert!(AuthorityPublicKeyBytes::from_bytes(&[0u8; 10]).is_err());
    assert!(AuthorityPublicKeyBytes::from_bytes(&[]).is_err());
}

#[test]
fn authority_public_key_bytes_display_and_debug() {
    let bytes = [0u8; AuthorityPublicKey::LENGTH];
    let apkb = AuthorityPublicKeyBytes(bytes);
    let display = format!("{}", apkb);
    let debug = format!("{:?}", apkb);
    assert!(!display.is_empty());
    assert!(!debug.is_empty());
}

#[test]
fn authority_public_key_bytes_from_str() {
    let kp: AuthorityKeyPair = get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1;
    let apkb = AuthorityPublicKeyBytes::from(kp.public());
    let hex_str = Hex::encode(apkb.0);
    let recovered = AuthorityPublicKeyBytes::from_str(&hex_str).unwrap();
    assert_eq!(apkb, recovered);
}

#[test]
fn authority_public_key_bytes_default_is_zero() {
    let default = AuthorityPublicKeyBytes::default();
    assert_eq!(default.0, [0u8; AuthorityPublicKey::LENGTH]);
}

// ===========================================================================
// Ed25519SuiSignature default test
// ===========================================================================

#[test]
fn ed25519_sui_signature_default_is_zero() {
    let default = Ed25519SuiSignature::default();
    let expected_len = Ed25519PublicKey::LENGTH + Ed25519Signature::LENGTH + 1;
    assert_eq!(default.as_ref().len(), expected_len);
    assert!(default.as_ref().iter().all(|&b| b == 0));
}

// ===========================================================================
// get_key_pair_from_bytes validation tests
// ===========================================================================

#[test]
fn get_key_pair_from_bytes_wrong_length_fails() {
    let result = get_key_pair_from_bytes::<AccountKeyPair>(&[0u8; 10]);
    assert!(result.is_err());
}

#[test]
fn deterministic_random_account_key_is_deterministic() {
    let (addr1, _) = deterministic_random_account_key();
    let (addr2, _) = deterministic_random_account_key();
    assert_eq!(addr1, addr2);
}

// ===========================================================================
// CompressedSignature AsRef tests
// ===========================================================================

#[test]
fn compressed_signature_as_ref() {
    let sig_bytes = Ed25519SignatureAsBytes([0u8; Ed25519Signature::LENGTH]);
    let compressed = CompressedSignature::Ed25519(sig_bytes);
    assert_eq!(compressed.as_ref().len(), Ed25519Signature::LENGTH);
}

// ===========================================================================
// Proof of possession with wrong address fails
// ===========================================================================

#[test]
fn proof_of_possession_wrong_address_fails() {
    let address1 =
        SuiAddress::from_str("0x1a4623343cd42be47d67314fce0ad042f3c82685544bc91d8c11d24e74ba7357")
            .unwrap();
    let address2 =
        SuiAddress::from_str("0x0000000000000000000000000000000000000000000000000000000000000001")
            .unwrap();
    let kp: AuthorityKeyPair = get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1;
    let pop = generate_proof_of_possession(&kp, address1);
    // Verifying with a different address should fail
    assert!(verify_proof_of_possession(&pop, kp.public(), address2).is_err());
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
