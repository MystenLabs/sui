// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{MultiSigPublicKey, ThresholdUnit, WeightUnit};
use crate::{
    base_types::SuiAddress,
    crypto::{
        CompressedSignature, Ed25519SuiSignature, PublicKey, Signature, SuiKeyPair,
        SuiSignatureInner, ZkLoginPublicIdentifier, get_key_pair, get_key_pair_from_rng,
    },
    multisig::{MAX_SIGNER_IN_MULTISIG, MultiSig, as_indices},
    multisig_legacy::bitmap_to_u16,
    signature::{AuthenticatorTrait, GenericSignature, VerifyParams},
    signature_verification::VerifiedDigestCache,
    utils::{
        DEFAULT_ADDRESS_SEED, SHORT_ADDRESS_SEED, keys, load_test_vectors, make_transaction_data,
        make_zklogin_tx,
    },
    zk_login_authenticator::ZkLoginAuthenticator,
    zk_login_util::DEFAULT_JWK_BYTES,
};
use fastcrypto::{
    ed25519::Ed25519KeyPair,
    encoding::{Base64, Encoding},
    traits::{KeyPair as _, ToFromBytes},
};
use fastcrypto_pq::mldsa65::MLDSA65KeyPair;
use fastcrypto_zkp::bn254::zk_login::{JWK, JwkId, OIDCProvider, ZkLoginInputs, parse_jwks};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use fastcrypto_zkp::zk_login_utils::Bn254FrElement;
use imbl::hashmap::HashMap as ImHashMap;
use once_cell::sync::OnceCell;
use rand::{SeedableRng, rngs::StdRng};
use roaring::RoaringBitmap;
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
use std::{str::FromStr, sync::Arc};
#[test]
fn test_combine_sigs() {
    let kp1: SuiKeyPair = SuiKeyPair::Ed25519(get_key_pair().1);
    let kp2: SuiKeyPair = SuiKeyPair::Secp256k1(get_key_pair().1);
    let kp3: SuiKeyPair = SuiKeyPair::Secp256r1(get_key_pair().1);

    let pk1 = kp1.public();
    let pk2 = kp2.public();

    let multisig_pk = MultiSigPublicKey::new(vec![pk1, pk2], vec![1, 1], 2).unwrap();

    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sig1: GenericSignature = Signature::new_secure(&msg, &kp1).into();
    let sig2 = Signature::new_secure(&msg, &kp2).into();
    let sig3 = Signature::new_secure(&msg, &kp3).into();

    // MultiSigPublicKey contains only 2 public key but 3 signatures are passed, fails to combine.
    assert!(MultiSig::combine(vec![sig1.clone(), sig2, sig3], multisig_pk.clone()).is_err());

    // Cannot create malformed MultiSig.
    assert!(MultiSig::combine(vec![], multisig_pk.clone()).is_err());
    assert!(MultiSig::combine(vec![sig1.clone(), sig1], multisig_pk).is_err());
}
#[test]
fn test_serde_roundtrip() {
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );

    for kp in keys() {
        let pk = kp.public();
        let multisig_pk = MultiSigPublicKey::new(vec![pk], vec![1], 1).unwrap();
        let sig = Signature::new_secure(&msg, &kp).into();
        let multisig = MultiSig::combine(vec![sig], multisig_pk).unwrap();
        let plain_bytes = bcs::to_bytes(&multisig).unwrap();

        let generic_sig = GenericSignature::MultiSig(multisig);
        let generic_sig_bytes = generic_sig.as_bytes();
        let generic_sig_roundtrip = GenericSignature::from_bytes(generic_sig_bytes).unwrap();
        assert_eq!(generic_sig, generic_sig_roundtrip);

        // A MultiSig flag 0x03 is appended before the bcs serialized bytes.
        assert_eq!(plain_bytes.len() + 1, generic_sig_bytes.len());
        assert_eq!(generic_sig_bytes.first().unwrap(), &0x03);
    }

    // Malformed multisig cannot be deserialized
    let multisig_pk = MultiSigPublicKey {
        pk_map: vec![(keys()[0].public(), 1)],
        threshold: 1,
    };
    let multisig = MultiSig {
        sigs: vec![], // No sigs
        bitmap: 0,
        multisig_pk,
        bytes: OnceCell::new(),
    };

    let generic_sig = GenericSignature::MultiSig(multisig);
    let generic_sig_bytes = generic_sig.as_bytes();
    assert!(GenericSignature::from_bytes(generic_sig_bytes).is_err());

    // Malformed multisig_pk cannot be deserialized
    let multisig_pk_1 = MultiSigPublicKey {
        pk_map: vec![],
        threshold: 0,
    };

    let multisig_1 = MultiSig {
        sigs: vec![],
        bitmap: 0,
        multisig_pk: multisig_pk_1,
        bytes: OnceCell::new(),
    };

    let generic_sig_1 = GenericSignature::MultiSig(multisig_1);
    let generic_sig_bytes = generic_sig_1.as_bytes();
    assert!(GenericSignature::from_bytes(generic_sig_bytes).is_err());

    // Single sig serialization unchanged.
    let sig = Ed25519SuiSignature::default();
    let single_sig = GenericSignature::Signature(sig.clone().into());
    let single_sig_bytes = single_sig.as_bytes();
    let single_sig_roundtrip = GenericSignature::from_bytes(single_sig_bytes).unwrap();
    assert_eq!(single_sig, single_sig_roundtrip);
    assert_eq!(single_sig_bytes.len(), Ed25519SuiSignature::LENGTH);
    assert_eq!(
        single_sig_bytes.first().unwrap(),
        &Ed25519SuiSignature::SCHEME.flag()
    );
    assert_eq!(sig.as_bytes().len(), single_sig_bytes.len());
}

#[test]
fn test_multisig_pk_new() {
    let keys = keys();
    let pk1 = keys[0].public();
    let pk2 = keys[1].public();
    let pk3 = keys[2].public();

    // Fails on weight 0.
    assert!(
        MultiSigPublicKey::new(
            vec![pk1.clone(), pk2.clone(), pk3.clone()],
            vec![0, 1, 1],
            2
        )
        .is_err()
    );

    // Fails on threshold 0.
    assert!(
        MultiSigPublicKey::new(
            vec![pk1.clone(), pk2.clone(), pk3.clone()],
            vec![1, 1, 1],
            0
        )
        .is_err()
    );

    // Fails on incorrect array length.
    assert!(
        MultiSigPublicKey::new(vec![pk1.clone(), pk2.clone(), pk3.clone()], vec![1], 2).is_err()
    );

    // Fails on empty array length.
    assert!(MultiSigPublicKey::new(vec![pk1.clone(), pk2, pk3], vec![], 2).is_err());

    // Fails on dup pks.
    assert!(
        MultiSigPublicKey::new(vec![pk1.clone(), pk1.clone(), pk1], vec![1, 2, 3], 4,).is_err()
    );
}

#[test]
fn test_multisig_address() {
    // Pin an hardcoded multisig address generation here. If this fails, the address
    // generation logic may have changed. If this is intended, update the hardcoded value below.
    let keys = keys();
    let pk1 = keys[0].public();
    let pk2 = keys[1].public();
    let pk3 = keys[2].public();

    let threshold: ThresholdUnit = 2;
    let w1: WeightUnit = 1;
    let w2: WeightUnit = 2;
    let w3: WeightUnit = 3;

    let multisig_pk =
        MultiSigPublicKey::new(vec![pk1, pk2, pk3], vec![w1, w2, w3], threshold).unwrap();
    let address: SuiAddress = (&multisig_pk).into();
    assert_eq!(
        SuiAddress::from_str("0xe35c69eb504de34afdbd9f307fb3ca152646c92d549fea00065d26fc422109ea")
            .unwrap(),
        address
    );
}

#[test]
fn test_max_sig() {
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let mut seed = StdRng::from_seed([0; 32]);
    let mut keys = Vec::new();
    let mut pks = Vec::new();

    for _ in 0..11 {
        let k = SuiKeyPair::Ed25519(get_key_pair_from_rng(&mut seed).1);
        pks.push(k.public());
        keys.push(k);
    }

    // multisig_pk with larger that max number of pks fails.
    assert!(
        MultiSigPublicKey::new(
            pks.clone(),
            vec![WeightUnit::MAX; MAX_SIGNER_IN_MULTISIG + 1],
            ThresholdUnit::MAX
        )
        .is_err()
    );

    // multisig_pk with unreachable threshold fails.
    assert!(MultiSigPublicKey::new(pks.clone()[..5].to_vec(), vec![3; 5], 16).is_err());

    // multisig_pk with max weights for each pk and max reachable threshold is ok.
    let res = MultiSigPublicKey::new(
        pks.clone()[..10].to_vec(),
        vec![WeightUnit::MAX; MAX_SIGNER_IN_MULTISIG],
        (WeightUnit::MAX as ThresholdUnit) * (MAX_SIGNER_IN_MULTISIG as ThresholdUnit),
    );
    assert!(res.is_ok());

    // multisig_pk with unreachable threshold fails.
    let res = MultiSigPublicKey::new(
        pks.clone()[..10].to_vec(),
        vec![WeightUnit::MAX; MAX_SIGNER_IN_MULTISIG],
        (WeightUnit::MAX as ThresholdUnit) * (MAX_SIGNER_IN_MULTISIG as ThresholdUnit) + 1,
    );
    assert!(res.is_err());

    // multisig_pk with max weights for each pk with threshold is 1x max weight validates ok.
    let low_threshold_pk = MultiSigPublicKey::new(
        pks.clone()[..10].to_vec(),
        vec![WeightUnit::MAX; 10],
        WeightUnit::MAX.into(),
    )
    .unwrap();
    let sig = Signature::new_secure(&msg, &keys[0]).into();
    assert!(
        MultiSig::combine(vec![sig; 1], low_threshold_pk)
            .unwrap()
            .init_and_validate()
            .is_ok()
    );
}

#[test]
fn test_to_from_indices() {
    assert!(as_indices(0b11111111110).is_err());
    assert_eq!(as_indices(0b0000010110).unwrap(), vec![1, 2, 4]);
    assert_eq!(
        as_indices(0b1111111111).unwrap(),
        vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
    );

    let mut bitmap = RoaringBitmap::new();
    bitmap.insert(1);
    bitmap.insert(2);
    bitmap.insert(4);
    assert_eq!(bitmap_to_u16(bitmap.clone()).unwrap(), 0b0000010110);
    bitmap.insert(11);
    assert!(bitmap_to_u16(bitmap).is_err());
}

#[test]
fn multisig_get_pk() {
    let keys = keys();
    let pk1 = keys[0].public();
    let pk2 = keys[1].public();

    let multisig_pk = MultiSigPublicKey::new(vec![pk1, pk2], vec![1, 1], 2).unwrap();
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sig1: GenericSignature = Signature::new_secure(&msg, &keys[0]).into();
    let sig2: GenericSignature = Signature::new_secure(&msg, &keys[1]).into();

    let multi_sig =
        MultiSig::combine(vec![sig1.clone(), sig2.clone()], multisig_pk.clone()).unwrap();

    assert!(multi_sig.get_pk().clone() == multisig_pk);
    assert!(
        *multi_sig.get_sigs() == vec![sig1.to_compressed().unwrap(), sig2.to_compressed().unwrap()]
    );
}

#[test]
fn multisig_get_indices() {
    let keys = keys();
    let pk1 = keys[0].public();
    let pk2 = keys[1].public();
    let pk3 = keys[2].public();

    let multisig_pk = MultiSigPublicKey::new(vec![pk1, pk2, pk3], vec![1, 1, 1], 2).unwrap();
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sig1: GenericSignature = Signature::new_secure(&msg, &keys[0]).into();
    let sig2: GenericSignature = Signature::new_secure(&msg, &keys[1]).into();
    let sig3: GenericSignature = Signature::new_secure(&msg, &keys[2]).into();

    let multi_sig1 =
        MultiSig::combine(vec![sig2.clone(), sig3.clone()], multisig_pk.clone()).unwrap();

    let multi_sig2 = MultiSig::combine(
        vec![sig1.clone(), sig2.clone(), sig3.clone()],
        multisig_pk.clone(),
    )
    .unwrap();

    let reordered_multisig = MultiSig::combine(vec![sig3, sig2, sig1], multisig_pk).unwrap();

    // Indexes of public keys in multisig public key instance according to the combined sigs.
    assert!(multi_sig1.get_indices().unwrap() == vec![1, 2]);
    assert!(multi_sig2.get_indices().unwrap() == vec![0, 1, 2]);
    assert!(reordered_multisig.get_indices().unwrap() == vec![0, 1, 2]);
    // Signatures are stored in public key order whatever order they were given in.
    assert!(reordered_multisig.get_sigs() == multi_sig2.get_sigs());
}

#[test]
fn multisig_zklogin_scenarios() {
    // consistency test with sui/sdk/typescript/test/unit/cryptography/multisig.test.ts
    let mut seed = StdRng::from_seed([0; 32]);
    let kp: Ed25519KeyPair = get_key_pair_from_rng(&mut seed).1;
    let skp: SuiKeyPair = SuiKeyPair::Ed25519(kp);
    let pk1 = skp.public();

    let (_, _, inputs) = &load_test_vectors("./src/unit_tests/zklogin_test_vectors.json")[0];
    // pk consistent with the one in make_zklogin_tx
    let pk2 = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(
            &OIDCProvider::Twitch.get_config().iss,
            inputs.get_address_seed(),
        )
        .unwrap(),
    );

    // set up 1-out-of-2 multisig with one zklogin public identifier and one traditional public key.
    let multisig_pk = MultiSigPublicKey::new(vec![pk1, pk2], vec![1, 1], 1).unwrap();
    let multisig_addr = SuiAddress::from(&multisig_pk);
    assert_eq!(
        multisig_addr,
        SuiAddress::from_str("0xb9c0780a3943cde13a2409bf1a6f06ae60b0dff2b2f373260cf627aa4f43a588")
            .unwrap()
    );

    let (_, envelop, zklogin_sig) = make_zklogin_tx(multisig_addr, false);
    let binding = envelop.into_data();
    let tx = binding.transaction_data();
    assert_eq!(Base64::encode(bcs::to_bytes(tx).unwrap()), "AAABACACAgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgEBAQABAAC5wHgKOUPN4TokCb8abwauYLDf8rLzcyYM9ieqT0OliAGbB4FfBEl+LgXSLKw6oGFBCyCGjMYZFUxCocYb6ZAnFwEAAAAAAAAAIJZw7UpW1XHubORIOaY8d2+WyBNwoJ+FEAxlsa7h7JHrucB4CjlDzeE6JAm/Gm8GrmCw3/Ky83MmDPYnqk9DpYgBAAAAAAAAABAnAAAAAAAAAA==".to_string());

    let intent_msg = &IntentMessage::new(Intent::sui_transaction(), tx.clone());
    assert_eq!(Base64::encode(zklogin_sig.as_ref()), "BQNNMTczMTgwODkxMjU5NTI0MjE3MzYzNDIyNjM3MTc5MzI3MTk0Mzc3MTc4NDQyODI0MTAxODc5NTc5ODQ3NTE5Mzk5NDI4OTgyNTEyNTBNMTEzNzM5NjY2NDU0NjkxMjI1ODIwNzQwODIyOTU5ODUzODgyNTg4NDA2ODE2MTgyNjg1OTM5NzY2OTczMjU4OTIyODA5MTU2ODEyMDcBMQMCTDU5Mzk4NzExNDczNDg4MzQ5OTczNjE3MjAxMjIyMzg5ODAxNzcxNTIzMDMyNzQzMTEwNDcyNDk5MDU5NDIzODQ5MTU3Njg2OTA4OTVMNDUzMzU2ODI3MTEzNDc4NTI3ODczMTIzNDU3MDM2MTQ4MjY1MTk5Njc0MDc5MTg4ODI4NTg2NDk2Njg4NDAzMjcxNzA0OTgxMTcwOAJNMTA1NjQzODcyODUwNzE1NTU0Njk3NTM5OTA2NjE0MTA4NDAxMTg2MzU5MjU0NjY1OTcwMzcwMTgwNTg3NzAwNDEzNDc1MTg0NjEzNjhNMTI1OTczMjM1NDcyNzc1NzkxNDQ2OTg0OTYzNzIyNDI2MTUzNjgwODU4MDEzMTMzNDMxNTU3MzU1MTEzMzAwMDM4ODQ3Njc5NTc4NTQCATEBMANNMTU3OTE1ODk0NzI1NTY4MjYyNjMyMzE2NDQ3Mjg4NzMzMzc2MjkwMTUyNjk5ODQ2OTk0MDQwNzM2MjM2MDMzNTI1Mzc2Nzg4MTMxNzFMNDU0Nzg2NjQ5OTI0ODg4MTQ0OTY3NjE2MTE1ODAyNDc0ODA2MDQ4NTM3MzI1MDAyOTQyMzkwNDExMzAxNzQyMjUzOTAzNzE2MjUyNwExMXdpYVhOeklqb2lhSFIwY0hNNkx5OXBaQzUwZDJsMFkyZ3VkSFl2YjJGMWRHZ3lJaXcCMmV5SmhiR2NpT2lKU1V6STFOaUlzSW5SNWNDSTZJa3BYVkNJc0ltdHBaQ0k2SWpFaWZRTTIwNzk0Nzg4NTU5NjIwNjY5NTk2MjA2NDU3MDIyOTY2MTc2OTg2Njg4NzI3ODc2MTI4MjIzNjI4MTEzOTE2MzgwOTI3NTAyNzM3OTExCgAAAAAAAABhABHpkQ5JvxqbqCKtqh9M0U5c3o3l62B6ALVOxMq6nsc0y3JlY8Gf1ZoPA976dom6y3JGBUTsry6axfqHcVrtRAy5xu4WMO8+cRFEpkjbBruyKE9ydM++5T/87lA8waSSAA==".to_string());

    let single_sig = GenericSignature::Signature(Signature::new_secure(intent_msg, &skp));
    let multisig = GenericSignature::MultiSig(
        MultiSig::combine(vec![single_sig, zklogin_sig], multisig_pk.clone()).unwrap(),
    );
    assert_eq!(Base64::encode(multisig.as_ref()), "AwIAcAEsWrZtlsE3AdGUKJAPag8Tu6HPfMW7gEemeneO9fmNGiJP/rDZu/tL75lr8A22eFDx9K2G1DL4v8XlmuTtCgOaBwUDTTE3MzE4MDg5MTI1OTUyNDIxNzM2MzQyMjYzNzE3OTMyNzE5NDM3NzE3ODQ0MjgyNDEwMTg3OTU3OTg0NzUxOTM5OTQyODk4MjUxMjUwTTExMzczOTY2NjQ1NDY5MTIyNTgyMDc0MDgyMjk1OTg1Mzg4MjU4ODQwNjgxNjE4MjY4NTkzOTc2Njk3MzI1ODkyMjgwOTE1NjgxMjA3ATEDAkw1OTM5ODcxMTQ3MzQ4ODM0OTk3MzYxNzIwMTIyMjM4OTgwMTc3MTUyMzAzMjc0MzExMDQ3MjQ5OTA1OTQyMzg0OTE1NzY4NjkwODk1TDQ1MzM1NjgyNzExMzQ3ODUyNzg3MzEyMzQ1NzAzNjE0ODI2NTE5OTY3NDA3OTE4ODgyODU4NjQ5NjY4ODQwMzI3MTcwNDk4MTE3MDgCTTEwNTY0Mzg3Mjg1MDcxNTU1NDY5NzUzOTkwNjYxNDEwODQwMTE4NjM1OTI1NDY2NTk3MDM3MDE4MDU4NzcwMDQxMzQ3NTE4NDYxMzY4TTEyNTk3MzIzNTQ3Mjc3NTc5MTQ0Njk4NDk2MzcyMjQyNjE1MzY4MDg1ODAxMzEzMzQzMTU1NzM1NTExMzMwMDAzODg0NzY3OTU3ODU0AgExATADTTE1NzkxNTg5NDcyNTU2ODI2MjYzMjMxNjQ0NzI4ODczMzM3NjI5MDE1MjY5OTg0Njk5NDA0MDczNjIzNjAzMzUyNTM3Njc4ODEzMTcxTDQ1NDc4NjY0OTkyNDg4ODE0NDk2NzYxNjExNTgwMjQ3NDgwNjA0ODUzNzMyNTAwMjk0MjM5MDQxMTMwMTc0MjI1MzkwMzcxNjI1MjcBMTF3aWFYTnpJam9pYUhSMGNITTZMeTlwWkM1MGQybDBZMmd1ZEhZdmIyRjFkR2d5SWl3AjJleUpoYkdjaU9pSlNVekkxTmlJc0luUjVjQ0k2SWtwWFZDSXNJbXRwWkNJNklqRWlmUU0yMDc5NDc4ODU1OTYyMDY2OTU5NjIwNjQ1NzAyMjk2NjE3Njk4NjY4ODcyNzg3NjEyODIyMzYyODExMzkxNjM4MDkyNzUwMjczNzkxMQoAAAAAAAAAYQAR6ZEOSb8am6giraofTNFOXN6N5etgegC1TsTKup7HNMtyZWPBn9WaDwPe+naJustyRgVE7K8umsX6h3Fa7UQMucbuFjDvPnERRKZI2wa7sihPcnTPvuU//O5QPMGkkgADAAIADX2rNYyNrapO+gBJp1sHQ2VVsQo2ghm7aA9wVxNJ13UBAzwbaHR0cHM6Ly9pZC50d2l0Y2gudHYvb2F1dGgyLflu6Eag/zG3tLd5CtZRYx9p1t34RovVSn/+uHFiYfcBAQA=".to_string());
}

#[test]
fn zklogin_in_multisig_works_with_both_addresses() {
    let mut seed = StdRng::from_seed([0; 32]);
    let kp: Ed25519KeyPair = get_key_pair_from_rng(&mut seed).1;
    let skp: SuiKeyPair = SuiKeyPair::Ed25519(kp);

    // create a new multisig address based on pk1 and pk2 where pk1 is a zklogin public identifier, with a crafted unpadded bytes.
    let mut bytes = Vec::new();
    let binding = OIDCProvider::Twitch.get_config();
    let iss_bytes = binding.iss.as_bytes();
    bytes.extend([iss_bytes.len() as u8]);
    bytes.extend(iss_bytes);
    // length here is 31 bytes and left unpadded.
    let address_seed = Bn254FrElement::from_str(SHORT_ADDRESS_SEED).unwrap();
    bytes.extend(address_seed.unpadded());

    let pk1 = PublicKey::ZkLogin(ZkLoginPublicIdentifier(bytes));
    let pk2 = skp.public();
    let multisig_pk = MultiSigPublicKey::new(vec![pk1, pk2.clone()], vec![1; 2], 1).unwrap();
    let multisig_address = SuiAddress::from(&multisig_pk);

    let (kp, _pk, input) = &load_test_vectors("./src/unit_tests/zklogin_test_vectors.json")[0];
    let intent_msg = &IntentMessage::new(
        Intent::sui_transaction(),
        make_transaction_data(multisig_address),
    );
    let user_signature = Signature::new_secure(intent_msg, kp);

    let modified_inputs =
        ZkLoginInputs::from_json(&serde_json::to_string(input).unwrap(), SHORT_ADDRESS_SEED)
            .unwrap();
    let zklogin_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        modified_inputs.clone(),
        10,
        user_signature,
    ));
    let multisig =
        MultiSig::insecure_new(vec![zklogin_sig.to_compressed().unwrap()], 1, multisig_pk);

    let parsed: ImHashMap<JwkId, JWK> = parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true)
        .unwrap()
        .into_iter()
        .collect();

    let aux_verify_data = VerifyParams::new(
        parsed,
        vec![],
        ZkLoginEnv::Test,
        true,
        true,
        true,
        Some(30),
        true,
        true, // enable zklogin pk validation
    );
    let res = multisig
        .verify_claims(
            intent_msg,
            multisig_address,
            &aux_verify_data,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner());
    // since the zklogin inputs is crafted, it is expected that the proof verify failed, but all checks before passes.
    assert!(
        matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error }) if error.contains("General cryptographic error: Groth16 proof verify failed"))
    );

    // The default lets a zkLogin member through the gate, but it has no JWKs to verify the proof.
    let res = multisig
        .verify_claims(
            intent_msg,
            multisig_address,
            &VerifyParams::default(),
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner());
    assert!(
        matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error }) if error.contains("JWK not found"))
    );

    // initialize zklogin pk (pk1_padd) with padded address seed
    let pk1_padded = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(
            &OIDCProvider::Twitch.get_config().iss,
            &Bn254FrElement::from_str(SHORT_ADDRESS_SEED).unwrap(),
        )
        .unwrap(),
    );
    let multisig_pk_padded = MultiSigPublicKey::new(vec![pk1_padded, pk2], vec![1; 2], 1).unwrap();
    let multisig_address_padded = SuiAddress::from(&multisig_pk_padded);
    let modified_inputs_padded =
        ZkLoginInputs::from_json(&serde_json::to_string(input).unwrap(), SHORT_ADDRESS_SEED)
            .unwrap();
    let intent_msg_padded = &IntentMessage::new(
        Intent::sui_transaction(),
        make_transaction_data(multisig_address_padded),
    );
    let user_signature_padded = Signature::new_secure(intent_msg_padded, kp);
    let zklogin_sig_padded = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        modified_inputs_padded.clone(),
        10,
        user_signature_padded,
    ));
    let multisig_padded = MultiSig::insecure_new(
        vec![zklogin_sig_padded.to_compressed().unwrap()],
        1,
        multisig_pk_padded,
    );

    let res = multisig_padded
        .verify_claims(
            intent_msg_padded,
            multisig_address_padded,
            &aux_verify_data,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner());
    assert!(
        matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error }) if error.contains("General cryptographic error: Groth16 proof verify failed"))
    );
}

#[test]
fn test_derive_multisig_address() {
    // consistency test with typescript: /sdk/typescript/test/unit/cryptography/multisig.test.ts
    let pk1 = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(
            &OIDCProvider::Twitch.get_config().iss,
            &Bn254FrElement::from_str(DEFAULT_ADDRESS_SEED).unwrap(),
        )
        .unwrap(),
    );
    // address seed here is padded with leading 0 to 32 bytes.
    let pk2 = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(
            &OIDCProvider::Twitch.get_config().iss,
            &Bn254FrElement::from_str(SHORT_ADDRESS_SEED).unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(pk1.as_ref().len(), pk2.as_ref().len());

    let multisig_pk = MultiSigPublicKey::new(vec![pk1, pk2], vec![1, 1], 1).unwrap();
    let multisig_addr = SuiAddress::from(&multisig_pk);
    assert_eq!(
        multisig_addr,
        SuiAddress::from_str("0x77a9fbf3c695d78dd83449a81a9e70aa79a77dbfd6fb72037bf09201c12052cd")
            .unwrap()
    );
}

#[test]
fn test_zklogin_public_identifier_additional_validation() {
    let ed25519_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed25519_pk = ed25519_kp.public();

    // Craft a malformed zkLogin pk.
    let iss = OIDCProvider::Twitch.get_config().iss;
    let iss_bytes = iss.as_bytes();
    let mut malformed_bytes = Vec::new();
    malformed_bytes.push(iss_bytes.len() as u8);
    malformed_bytes.extend_from_slice(iss_bytes);
    malformed_bytes.extend_from_slice(
        Bn254FrElement::from_str(DEFAULT_ADDRESS_SEED)
            .unwrap()
            .padded(),
    );
    malformed_bytes.extend_from_slice(&[0x01, 0x00]); // Add extra bytes: weight=1, flag=0x00 (Ed25519)
    let malformed_zklogin_pk = PublicKey::ZkLogin(ZkLoginPublicIdentifier(malformed_bytes));

    // Create a multisig t=1 for malformed zkLogin pk and Ed25519 pk.
    let multisig_pk = MultiSigPublicKey::new(
        vec![malformed_zklogin_pk, ed25519_pk.clone()],
        vec![1, 1],
        1,
    )
    .unwrap();
    let multisig_address = SuiAddress::from(&multisig_pk);

    // Create a transaction and sign with Ed25519.
    let intent_msg = IntentMessage::new(
        Intent::sui_transaction(),
        make_transaction_data(multisig_address),
    );
    let ed25519_sig = Signature::new_secure(&intent_msg, &ed25519_kp);
    let generic_sig = GenericSignature::Signature(ed25519_sig);

    // Create multisig signature.
    let multisig = MultiSig::insecure_new(
        vec![generic_sig.to_compressed().unwrap()],
        0b10, // bitmap: use second key (Ed25519)
        multisig_pk,
    );

    let parsed: ImHashMap<JwkId, JWK> = parse_jwks(DEFAULT_JWK_BYTES, &OIDCProvider::Twitch, true)
        .unwrap()
        .into_iter()
        .collect();

    // Validation enabled, rejected.
    let verify_params_with_validation = VerifyParams::new(
        parsed.clone(),
        vec![],
        ZkLoginEnv::Test,
        true,
        true,
        true,
        Some(30),
        true,
        true,
    );

    let res_with_validation = multisig.verify_claims(
        &intent_msg,
        multisig_address,
        &verify_params_with_validation,
        Arc::new(VerifiedDigestCache::new_empty()),
    );

    assert!(res_with_validation.is_err());
    let err = res_with_validation.unwrap_err().into_inner();
    match &err {
        crate::error::SuiErrorKind::InvalidSignature { error } => {
            assert!(error.contains("address seed must be at most 32 bytes"),);
        }
        _ => panic!("Expected InvalidSignature, got: {:?}", err),
    }

    // Without valiation should pass.
    let verify_params_without_validation = VerifyParams::new(
        parsed,
        vec![],
        ZkLoginEnv::Test,
        true,
        true,
        true,
        Some(30),
        true,
        false, // Disable validation
    );

    let res_without_validation = multisig.verify_claims(
        &intent_msg,
        multisig_address,
        &verify_params_without_validation,
        Arc::new(VerifiedDigestCache::new_empty()),
    );
    assert!(res_without_validation.is_ok());
}

#[test]
fn test_multisig_mldsa65_hybrid() {
    // Both members weight 1, threshold 2: the transaction needs both schemes'
    // signatures, so it stays secure if either assumption breaks.
    let ed_kp: SuiKeyPair = SuiKeyPair::Ed25519(get_key_pair().1);
    let mldsa_kp = SuiKeyPair::MLDSA65(MLDSA65KeyPair::generate(&mut rand::thread_rng()));
    let multisig_pk =
        MultiSigPublicKey::new(vec![mldsa_kp.public(), ed_kp.public()], vec![1, 1], 2).unwrap();
    let multisig_address = SuiAddress::from(&multisig_pk);

    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let mldsa_sig: GenericSignature = Signature::new_secure(&msg, &mldsa_kp).into();
    let ed_sig: GenericSignature = Signature::new_secure(&msg, &ed_kp).into();
    let multisig = MultiSig::combine(vec![mldsa_sig, ed_sig.clone()], multisig_pk.clone()).unwrap();

    // Verify a committee parsed off the wire, not only the locally built value.
    let generic = GenericSignature::MultiSig(multisig);
    let GenericSignature::MultiSig(parsed) =
        GenericSignature::from_bytes(generic.as_bytes()).unwrap()
    else {
        panic!("expected multisig");
    };
    let accept = VerifyParams {
        accept_mldsa65_in_multisig: true,
        additional_multisig_checks: true,
        ..Default::default()
    };
    assert!(
        parsed
            .verify_claims(
                &msg,
                multisig_address,
                &accept,
                Arc::new(VerifiedDigestCache::new_empty()),
            )
            .is_ok()
    );

    // With the flag off the same multisig is rejected.
    let res = parsed
        .verify_claims(
            &msg,
            multisig_address,
            &VerifyParams::default().with_mldsa65_in_multisig(false),
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner());
    assert!(
        matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
            if error.contains("ML-DSA-65 member not supported inside multisig"))
    );

    // The classical member alone cannot meet the threshold.
    let ed_only = MultiSig::combine(vec![ed_sig.clone()], multisig_pk.clone()).unwrap();
    let res = ed_only
        .verify_claims(
            &msg,
            multisig_address,
            &accept,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner());
    assert!(
        matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
            if error.contains("Insufficient weight"))
    );

    // An ML-DSA signature over a different message fails verification.
    let other_msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Bye".as_bytes().to_vec(),
        },
    );
    let wrong_mldsa: GenericSignature = Signature::new_secure(&other_msg, &mldsa_kp).into();
    let bad = MultiSig::combine(vec![wrong_mldsa, ed_sig], multisig_pk).unwrap();
    assert!(
        bad.verify_claims(
            &msg,
            multisig_address,
            &accept,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .is_err()
    );
}

/// Flag off rejects any ML-DSA-65 part of a multisig, in both formats, even
/// when only the classical member signs. Flag on accepts it in both formats,
/// until `reject_mldsa65_in_legacy_multisig` closes the legacy format.
#[test]
fn test_multisig_mldsa65_member_gated_by_protocol_config() {
    use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
    use crate::transaction::{
        GasData, SenderSignedData, TransactionData, TransactionKind, TxValidityCheckContext,
    };
    use sui_protocol_config::ProtocolConfig;

    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed_kp2 = SuiKeyPair::Ed25519(get_key_pair().1);
    let mldsa_kp = SuiKeyPair::MLDSA65(MLDSA65KeyPair::generate(&mut rand::thread_rng()));
    let pks = vec![ed_kp.public(), mldsa_kp.public()];
    let multisig_pk = MultiSigPublicKey::new(pks.clone(), vec![1, 1], 1).unwrap();
    let legacy_pk = MultiSigPublicKeyLegacy::new(pks, vec![1, 1], 1).unwrap();
    let sender = SuiAddress::from(&multisig_pk);

    let tx_data = TransactionData::new_with_gas_data(
        TransactionKind::ProgrammableTransaction(
            crate::programmable_transaction_builder::ProgrammableTransactionBuilder::new().finish(),
        ),
        sender,
        GasData {
            payment: vec![crate::base_types::random_object_ref()],
            owner: sender,
            price: 1000,
            budget: 1_000_000,
        },
    );
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), tx_data.clone());
    let ed_sig: GenericSignature = Signature::new_secure(&intent_msg, &ed_kp).into();
    // An ML-DSA signature on a classical committee; only buildable unchecked.
    let classical_pk =
        MultiSigPublicKey::new(vec![ed_kp.public(), ed_kp2.public()], vec![1, 1], 1).unwrap();
    let mldsa_sig = GenericSignature::from(Signature::new_secure(&intent_msg, &mldsa_kp))
        .to_compressed()
        .unwrap();
    let legacy_multisig = MultiSigLegacy::combine(vec![ed_sig.clone()], legacy_pk).unwrap();
    let signed = [
        GenericSignature::MultiSig(MultiSig::combine(vec![ed_sig], multisig_pk).unwrap()),
        GenericSignature::MultiSigLegacy(legacy_multisig.clone()),
        GenericSignature::MultiSig(MultiSig::insecure_new(vec![mldsa_sig], 1, classical_pk)),
    ]
    .map(|sig| SenderSignedData::new(tx_data.clone(), vec![sig]));

    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_mldsa65_auth_for_testing(false);
    for tx in &signed {
        let err = tx
            .validity_check(&TxValidityCheckContext::from_cfg_for_testing(&config))
            .unwrap_err();
        assert!(
            matches!(
                err.into_inner(),
                crate::error::SuiErrorKind::UserInputError {
                    error: crate::error::UserInputError::Unsupported(msg)
                } if msg.contains("ML-DSA-65 multisig members")
            ),
            "expected Unsupported while mldsa65_auth is off"
        );
    }

    config.set_mldsa65_auth_for_testing(true);
    config.set_reject_mldsa65_in_legacy_multisig_for_testing(false);
    for tx in &signed {
        tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(&config))
            .unwrap();
    }

    config.set_reject_mldsa65_in_legacy_multisig_for_testing(true);
    let [upgraded, legacy, unchecked] = &signed;
    for tx in [upgraded, unchecked] {
        tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(&config))
            .unwrap();
    }
    let err = legacy
        .validity_check(&TxValidityCheckContext::from_cfg_for_testing(&config))
        .unwrap_err();
    assert!(
        matches!(
            err.into_inner(),
            crate::error::SuiErrorKind::UserInputError {
                error: crate::error::UserInputError::Unsupported(msg)
            } if msg.contains("legacy multisig format")
        ),
        "expected Unsupported for the legacy format once it rejects ML-DSA-65"
    );

    // The same authenticator in the upgraded format passes the check and verifies for the
    // same sender, so the committee keeps its address.
    let converted = MultiSig::try_from(legacy_multisig).unwrap();
    assert_eq!(SuiAddress::from(converted.get_pk()), sender);
    SenderSignedData::new(
        tx_data.clone(),
        vec![GenericSignature::MultiSig(converted.clone())],
    )
    .validity_check(&TxValidityCheckContext::from_cfg_for_testing(&config))
    .unwrap();
    converted
        .verify_claims(
            &intent_msg,
            sender,
            &VerifyParams {
                accept_mldsa65_in_multisig: true,
                additional_multisig_checks: true,
                ..Default::default()
            },
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .unwrap();
}

fn verify_multisig(
    multisig: &MultiSig,
    msg: &IntentMessage<PersonalMessage>,
    address: SuiAddress,
    params: &VerifyParams,
) -> Result<(), crate::error::SuiErrorKind> {
    multisig
        .verify_claims(
            msg,
            address,
            params,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .map_err(|e| e.into_inner())
}

fn assert_invalid_signature(res: Result<(), crate::error::SuiErrorKind>, expected: &str) {
    assert!(
        matches!(&res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
            if error.contains(expected)),
        "expected InvalidSignature containing {expected:?}, got {res:?}"
    );
}

#[test]
fn test_multisig_secp384r1_hybrid() {
    use crate::crypto::SuiSignature as _;

    let p384_kp = SuiKeyPair::Secp384r1(get_key_pair().1);
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let other_msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Bye".as_bytes().to_vec(),
        },
    );
    let p384_sig: GenericSignature = Signature::new_secure(&msg, &p384_kp).into();
    let params = VerifyParams::default();

    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    // Both members weight 1, threshold 2: the transaction needs both signatures.
    let multisig_pk =
        MultiSigPublicKey::new(vec![p384_kp.public(), ed_kp.public()], vec![1, 1], 2).unwrap();
    let address = SuiAddress::from(&multisig_pk);
    let ed_sig: GenericSignature = Signature::new_secure(&msg, &ed_kp).into();
    let multisig =
        MultiSig::combine(vec![ed_sig.clone(), p384_sig.clone()], multisig_pk.clone()).unwrap();

    // Verify a committee parsed off the wire, not only the locally built value.
    let generic = GenericSignature::MultiSig(multisig.clone());
    let GenericSignature::MultiSig(parsed) =
        GenericSignature::from_bytes(generic.as_bytes()).unwrap()
    else {
        panic!("expected multisig");
    };
    assert_eq!(parsed, multisig);
    verify_multisig(&parsed, &msg, address, &params).unwrap();

    // A secp384r1 signature over a different message fails verification.
    let wrong_p384: GenericSignature = Signature::new_secure(&other_msg, &p384_kp).into();
    let bad = MultiSig::combine(vec![wrong_p384, ed_sig.clone()], multisig_pk.clone()).unwrap();
    assert!(verify_multisig(&bad, &msg, address, &params).is_err());

    // The Ed25519 member alone cannot meet the threshold.
    let ed_only = MultiSig::combine(vec![ed_sig.clone()], multisig_pk.clone()).unwrap();
    assert_invalid_signature(
        verify_multisig(&ed_only, &msg, address, &params),
        "Insufficient weight",
    );

    // This multisig puts an Ed25519 signature at the index of the secp384r1 member. `combine`
    // cannot build it, since it looks members up by public key.
    let ed_at_p384 = MultiSig::insecure_new(
        vec![ed_sig.to_compressed().unwrap()],
        0b01,
        multisig_pk.clone(),
    );
    assert_invalid_signature(
        verify_multisig(&ed_at_p384, &msg, address, &params),
        "signature/pubkey type mismatch",
    );

    // n - s is the high-s form of the same signature. Multisig verification rejects it, as
    // standalone verification does.
    let p384_order = fastcrypto::encoding::Hex::decode(
        "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
    )
    .unwrap();
    let GenericSignature::Signature(low_s) = &p384_sig else {
        panic!("expected a standalone signature");
    };
    let (r, s) = low_s.signature_bytes().split_at(48);
    let mut high_s = [0u8; 48];
    let mut borrow = 0i16;
    for i in (0..48).rev() {
        let digit = p384_order[i] as i16 - s[i] as i16 - borrow;
        high_s[i] = digit.rem_euclid(256) as u8;
        borrow = i16::from(digit < 0);
    }
    let high_s_sig = Signature::from_bytes(
        &[
            &[crate::crypto::SignatureScheme::Secp384r1.flag()][..],
            r,
            &high_s,
            low_s.public_key_bytes(),
        ]
        .concat(),
    )
    .unwrap();
    let malleated =
        MultiSig::combine(vec![ed_sig.clone(), high_s_sig.into()], multisig_pk.clone()).unwrap();
    assert!(verify_multisig(&malleated, &msg, address, &params).is_err());
}

/// `accept_secp384r1` off rejects a multisig with any secp384r1 part, even when only the Ed25519
/// member signs.
#[test]
fn test_multisig_secp384r1_gated_by_verify_params() {
    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed_kp2 = SuiKeyPair::Ed25519(get_key_pair().1);
    let p384_kp = SuiKeyPair::Secp384r1(get_key_pair().1);
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let ed_sig: GenericSignature = Signature::new_secure(&msg, &ed_kp).into();
    let p384_sig: GenericSignature = Signature::new_secure(&msg, &p384_kp).into();

    let multisig_pk =
        MultiSigPublicKey::new(vec![ed_kp.public(), p384_kp.public()], vec![1, 1], 1).unwrap();
    let address = SuiAddress::from(&multisig_pk);
    let ed_only = MultiSig::combine(vec![ed_sig.clone()], multisig_pk.clone()).unwrap();
    let p384_only = MultiSig::combine(vec![p384_sig.clone()], multisig_pk.clone()).unwrap();

    let on = VerifyParams::default();
    let off = VerifyParams::default().with_secp384r1(false);
    for multisig in [&ed_only, &p384_only] {
        verify_multisig(multisig, &msg, address, &on).unwrap();
        assert_invalid_signature(
            verify_multisig(multisig, &msg, address, &off),
            "secp384r1 member not supported inside multisig",
        );
    }
    // Turning off ML-DSA-65 does not reject a committee with a secp384r1 member.
    verify_multisig(
        &ed_only,
        &msg,
        address,
        &VerifyParams::default().with_mldsa65_in_multisig(false),
    )
    .unwrap();

    // A secp384r1 signature on an Ed25519-only committee is gated by the signature alone.
    let ed_committee =
        MultiSigPublicKey::new(vec![ed_kp.public(), ed_kp2.public()], vec![1, 1], 1).unwrap();
    let ed_committee_address = SuiAddress::from(&ed_committee);
    let unchecked = MultiSig::insecure_new(
        vec![p384_sig.to_compressed().unwrap()],
        0b01,
        ed_committee.clone(),
    );
    assert_invalid_signature(
        verify_multisig(&unchecked, &msg, ed_committee_address, &off),
        "secp384r1 member not supported inside multisig",
    );
    assert_invalid_signature(
        verify_multisig(&unchecked, &msg, ed_committee_address, &on),
        "signature/pubkey type mismatch",
    );

    // The flag does not affect an Ed25519-only committee.
    let ed_committee_multisig = MultiSig::combine(vec![ed_sig], ed_committee).unwrap();
    verify_multisig(&ed_committee_multisig, &msg, ed_committee_address, &off).unwrap();
}

/// The validity check accepts secp384r1, standalone or in an upgraded multisig, only when
/// `secp384r1_auth` is on. It always rejects secp384r1 in the legacy format.
#[test]
fn test_secp384r1_gated_by_protocol_config() {
    use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
    use crate::transaction::{
        GasData, SenderSignedData, TransactionData, TransactionKind, TxValidityCheckContext,
    };
    use sui_protocol_config::ProtocolConfig;

    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let ed_kp2 = SuiKeyPair::Ed25519(get_key_pair().1);
    let p384_kp = SuiKeyPair::Secp384r1(get_key_pair().1);
    let pks = vec![ed_kp.public(), p384_kp.public()];
    let multisig_pk = MultiSigPublicKey::new(pks.clone(), vec![1, 1], 1).unwrap();
    let legacy_pk = MultiSigPublicKeyLegacy::new(pks, vec![1, 1], 1).unwrap();
    let ed_committee =
        MultiSigPublicKey::new(vec![ed_kp.public(), ed_kp2.public()], vec![1, 1], 1).unwrap();
    let ed_committee_legacy =
        MultiSigPublicKeyLegacy::new(vec![ed_kp.public(), ed_kp2.public()], vec![1, 1], 1).unwrap();

    // The validity check does not verify signatures, so every transaction can share one sender.
    let sender = SuiAddress::from(&multisig_pk);
    let tx_data = TransactionData::new_with_gas_data(
        TransactionKind::ProgrammableTransaction(
            crate::programmable_transaction_builder::ProgrammableTransactionBuilder::new().finish(),
        ),
        sender,
        GasData {
            payment: vec![crate::base_types::random_object_ref()],
            owner: sender,
            price: 1000,
            budget: 1_000_000,
        },
    );
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), tx_data.clone());
    let ed_sig: GenericSignature = Signature::new_secure(&intent_msg, &ed_kp).into();
    let p384_user_sig = Signature::new_secure(&intent_msg, &p384_kp);
    let p384_sig: GenericSignature = p384_user_sig.clone().into();
    let signed = |sig: GenericSignature| SenderSignedData::new(tx_data.clone(), vec![sig]);

    let standalone = signed(p384_sig.clone());
    // Signature verification rejects a secp384r1 ephemeral key, but the validity check must
    // also reject it while the flag is off, as consensus block validation does.
    let zklogin = signed(GenericSignature::ZkLoginAuthenticator(
        ZkLoginAuthenticator::new(
            crate::zk_login_util::get_zklogin_inputs(),
            10,
            p384_user_sig,
        ),
    ));
    let upgraded = [
        // Only the Ed25519 member signs.
        MultiSig::combine(vec![ed_sig.clone()], multisig_pk.clone()).unwrap(),
        MultiSig::combine(vec![p384_sig.clone()], multisig_pk.clone()).unwrap(),
        // Only `insecure_new` can put a secp384r1 signature on an Ed25519-only committee.
        MultiSig::insecure_new(
            vec![p384_sig.to_compressed().unwrap()],
            0b01,
            ed_committee.clone(),
        ),
    ]
    .map(|multisig| signed(GenericSignature::MultiSig(multisig)));
    let legacy = [
        MultiSigLegacy::combine(vec![ed_sig.clone()], legacy_pk.clone()).unwrap(),
        MultiSigLegacy::combine(vec![p384_sig], legacy_pk).unwrap(),
    ]
    .map(|multisig| signed(GenericSignature::MultiSigLegacy(multisig)));
    // These signatures have no secp384r1 part, so the flag must not affect them.
    let ed_committee_sigs = [
        ed_sig.clone(),
        GenericSignature::MultiSig(MultiSig::combine(vec![ed_sig.clone()], ed_committee).unwrap()),
        GenericSignature::MultiSigLegacy(
            MultiSigLegacy::combine(vec![ed_sig], ed_committee_legacy).unwrap(),
        ),
    ]
    .map(signed);

    // Consensus block validation looks for the same secp384r1 parts.
    for tx in [&standalone, &zklogin]
        .into_iter()
        .chain(&upgraded)
        .chain(&legacy)
    {
        assert!(tx.tx_signatures()[0].uses_secp384r1());
    }
    for tx in &ed_committee_sigs {
        assert!(!tx.tx_signatures()[0].uses_secp384r1());
    }

    let check = |tx: &SenderSignedData, config: &ProtocolConfig| {
        tx.validity_check(&TxValidityCheckContext::from_cfg_for_testing(config))
            .map(|_| ())
            .map_err(|e| e.into_inner())
    };
    let assert_unsupported = |res: Result<(), crate::error::SuiErrorKind>, expected: &str| {
        assert!(
            matches!(
                &res,
                Err(crate::error::SuiErrorKind::UserInputError {
                    error: crate::error::UserInputError::Unsupported(msg)
                }) if msg.contains(expected)
            ),
            "expected Unsupported containing {expected:?}, got {res:?}"
        );
    };

    let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
    config.set_secp384r1_auth_for_testing(false);
    for tx in [&standalone, &zklogin] {
        assert_unsupported(
            check(tx, &config),
            "secp384r1 signatures are not enabled on this network",
        );
    }
    for tx in upgraded.iter().chain(&legacy) {
        assert_unsupported(
            check(tx, &config),
            "secp384r1 multisig members are not enabled on this network",
        );
    }
    for tx in &ed_committee_sigs {
        check(tx, &config).unwrap();
    }

    config.set_secp384r1_auth_for_testing(true);
    check(&standalone, &config).unwrap();
    check(&zklogin, &config).unwrap();
    for tx in &upgraded {
        check(tx, &config).unwrap();
    }
    for tx in &legacy {
        assert_unsupported(
            check(tx, &config),
            "secp384r1 multisig members are not supported in the legacy multisig format",
        );
        // Signature verification refuses the legacy format too, for paths that skip the
        // validity check. The default params accept secp384r1.
        let res = tx.tx_signatures()[0]
            .verify_claims(
                &intent_msg,
                sender,
                &VerifyParams::default(),
                Arc::new(VerifiedDigestCache::new_empty()),
            )
            .map_err(|e| e.into_inner());
        assert!(
            matches!(&res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
                if error.contains("not supported in the legacy multisig format")),
            "{res:?}"
        );
    }
    for tx in &ed_committee_sigs {
        check(tx, &config).unwrap();
    }
}

/// A legacy multisig with a secp384r1 member key or a secp384r1 signature does not decode. The
/// flag of the member key decides this, whether or not the key bytes are a curve point.
#[test]
fn test_legacy_multisig_with_secp384r1_does_not_decode() {
    use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
    use fastcrypto::serde_helpers::BytesRepresentation;

    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let r1_kp = SuiKeyPair::Secp256r1(get_key_pair().1);
    let p384_kp = SuiKeyPair::Secp384r1(get_key_pair().1);
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let ed_sig: GenericSignature = Signature::new_secure(&msg, &ed_kp).into();
    let r1_sig: GenericSignature = Signature::new_secure(&msg, &r1_kp).into();
    let p384_sig: GenericSignature = Signature::new_secure(&msg, &p384_kp).into();

    let legacy = |sigs: Vec<GenericSignature>, second_member: PublicKey| {
        let committee =
            MultiSigPublicKeyLegacy::new(vec![ed_kp.public(), second_member], vec![1, 1], 1)
                .unwrap();
        GenericSignature::MultiSigLegacy(MultiSigLegacy::combine(sigs, committee).unwrap())
    };
    // A transaction carries each signature as BCS bytes.
    let decode = |bytes: &[u8]| bcs::from_bytes::<GenericSignature>(&bcs::to_bytes(bytes).unwrap());

    // A legacy multisig with a secp256r1 member in place of the secp384r1 member decodes.
    let control = legacy(vec![ed_sig.clone()], r1_kp.public());
    assert_eq!(decode(control.as_ref()).unwrap(), control);

    // The secp384r1 member does not sign, signs alone, or signs with the Ed25519 member.
    for (signers, sigs) in [
        ("Ed25519", vec![ed_sig.clone()]),
        ("secp384r1", vec![p384_sig.clone()]),
        ("both", vec![ed_sig.clone(), p384_sig.clone()]),
    ] {
        let multisig = legacy(sigs, p384_kp.public());
        assert!(decode(multisig.as_ref()).is_err(), "signers: {signers}");
        assert!(MultiSigLegacy::from_bytes(multisig.as_ref()).is_err());
        // Plain BCS decoding skips the `uses_secp384r1()` check of `from_bytes`, so only the flag
        // check in `deserialize_pk_map` refuses this valid secp384r1 key.
        assert!(bcs::from_bytes::<MultiSigLegacy>(&multisig.as_ref()[1..]).is_err());
    }

    // The key bytes of this member are not a curve point.
    let not_a_key = PublicKey::Secp384r1(BytesRepresentation([0xff; 49]));
    let multisig = legacy(vec![ed_sig.clone()], not_a_key);
    assert!(decode(multisig.as_ref()).is_err());

    // A secp384r1 signature on a committee with no secp384r1 member. `combine` cannot build it,
    // so this replaces the signature list in the bytes of `control`.
    let GenericSignature::MultiSigLegacy(inner) = &control else {
        panic!("expected a legacy multisig");
    };
    let old_sigs = bcs::to_bytes(inner.get_sigs()).unwrap();
    let (flag, rest) = control.as_ref().split_at(1);
    let after_sigs = rest.strip_prefix(old_sigs.as_slice()).unwrap();
    let with_sig = |sig: &GenericSignature| {
        let sigs = bcs::to_bytes(&vec![sig.to_compressed().unwrap()]).unwrap();
        [flag, &sigs, after_sigs].concat()
    };
    assert!(decode(&with_sig(&r1_sig)).is_ok());
    assert!(decode(&with_sig(&p384_sig)).is_err());

    // A zkLogin signature holds its ephemeral signature as bytes. Binaries that predate secp384r1
    // decode one with a secp384r1 ephemeral key, so it must still decode.
    let zklogin_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        crate::zk_login_util::get_zklogin_inputs(),
        10,
        Signature::new_secure(&msg, &p384_kp),
    ));
    assert!(decode(&with_sig(&zklogin_sig)).is_ok());

    // The upgraded format with a secp384r1 member decodes.
    let upgraded = GenericSignature::MultiSig(
        MultiSig::combine(
            vec![ed_sig],
            MultiSigPublicKey::new(vec![ed_kp.public(), p384_kp.public()], vec![1, 1], 1).unwrap(),
        )
        .unwrap(),
    );
    assert_eq!(decode(upgraded.as_ref()).unwrap(), upgraded);
}

/// Signature verification rejects a multisig with a secp384r1 member whose bytes are not a
/// secp384r1 key, including when that member does not sign. Such a multisig still decodes.
#[test]
fn test_multisig_rejects_invalid_secp384r1_member_key() {
    use fastcrypto::encoding::Hex;
    use fastcrypto::serde_helpers::BytesRepresentation;

    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let p384_kp = SuiKeyPair::Secp384r1(get_key_pair().1);
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let ed_sig: GenericSignature = Signature::new_secure(&msg, &ed_kp).into();
    let on = VerifyParams::default();
    let off = VerifyParams::default().with_secp384r1(false);

    // Only the Ed25519 member signs, and its weight meets the threshold.
    let verify = |member: [u8; 49], params: &VerifyParams| {
        let committee = MultiSigPublicKey::new(
            vec![
                ed_kp.public(),
                PublicKey::Secp384r1(BytesRepresentation(member)),
            ],
            vec![1, 1],
            1,
        )
        .unwrap();
        let multisig = GenericSignature::MultiSig(
            MultiSig::combine(vec![ed_sig.clone()], committee.clone()).unwrap(),
        );
        let GenericSignature::MultiSig(decoded) =
            GenericSignature::from_bytes(multisig.as_ref()).unwrap()
        else {
            panic!("expected a multisig");
        };
        verify_multisig(&decoded, &msg, SuiAddress::from(&committee), params)
    };

    let valid: [u8; 49] = p384_kp.public().as_ref().try_into().unwrap();
    verify(valid, &on).unwrap();

    let mut uncompressed_tag = valid;
    uncompressed_tag[0] = 0x04;
    let mut compact_tag = valid;
    compact_tag[0] = 0x05;
    // No point on the curve has x = 1.
    let mut no_point = [0u8; 49];
    no_point[0] = 0x02;
    no_point[48] = 0x01;
    // x is the field modulus, so it is not reduced.
    let x_not_reduced: [u8; 49] = Hex::decode(
        "02fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
    )
    .unwrap()
    .try_into()
    .unwrap();
    for member in [
        uncompressed_tag,
        compact_tag,
        no_point,
        x_not_reduced,
        [0xff; 49],
        [0; 49],
    ] {
        assert_invalid_signature(
            verify(member, &on),
            "Invalid secp384r1 member key in multisig",
        );
        // With `accept_secp384r1` off, the secp384r1 member alone rejects the multisig.
        assert_invalid_signature(
            verify(member, &off),
            "secp384r1 member not supported inside multisig",
        );
    }
}

fn verify_personal_message(
    sig: impl Into<GenericSignature>,
    msg: &IntentMessage<PersonalMessage>,
    address: SuiAddress,
    params: &VerifyParams,
) -> bool {
    sig.into()
        .verify_claims(
            msg,
            address,
            params,
            Arc::new(VerifiedDigestCache::new_empty()),
        )
        .is_ok()
}

#[test]
fn test_secp256r1_compact_public_key_gated_by_protocol_config() {
    use crate::crypto::SignatureScheme;
    use fastcrypto::secp256r1::{Secp256r1KeyPair, Secp256r1PublicKey};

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
    let pk = PublicKey::try_from_bytes(SignatureScheme::Secp256r1, &compact).unwrap();
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );

    // A signature by the key, carrying the compact encoding of its public key.
    let canonical_sig = Signature::new_secure(&msg, &kp);
    let mut sig_bytes = canonical_sig.as_ref().to_vec();
    let pk_start = sig_bytes.len() - compact.len();
    sig_bytes[pk_start..].copy_from_slice(&compact);
    let sig = Signature::from_bytes(&sig_bytes).unwrap();

    let multisig_pk = MultiSigPublicKey::new(vec![pk.clone()], vec![1], 1).unwrap();
    let multisig = MultiSig::combine(vec![sig.clone().into()], multisig_pk.clone()).unwrap();

    // A multisig that lists the key twice, where only the canonical member signs. The compact
    // member cannot sign with the flag on, so the committee stays usable through the other member.
    let aliased_pk = MultiSigPublicKey::new(vec![kp.public(), pk.clone()], vec![1, 1], 1).unwrap();
    let aliased =
        MultiSig::combine(vec![canonical_sig.clone().into()], aliased_pk.clone()).unwrap();

    // A multisig with a member that is not a valid key and does not sign. The flag must not
    // reject it.
    let placeholder =
        PublicKey::Secp256r1(fastcrypto::serde_helpers::BytesRepresentation([0u8; 33]));
    let placeholder_pk =
        MultiSigPublicKey::new(vec![kp.public(), placeholder], vec![1, 1], 1).unwrap();
    let with_placeholder =
        MultiSig::combine(vec![canonical_sig.clone().into()], placeholder_pk.clone()).unwrap();

    let lenient = VerifyParams::default();
    let strict = VerifyParams::default().with_secp256r1_strict_public_keys(true);
    let verify = |params: &VerifyParams| {
        (
            verify_personal_message(
                canonical_sig.clone(),
                &msg,
                SuiAddress::from(&kp.public()),
                params,
            ),
            verify_personal_message(sig.clone(), &msg, SuiAddress::from(&pk), params),
            verify_personal_message(
                multisig.clone(),
                &msg,
                SuiAddress::from(&multisig_pk),
                params,
            ),
            verify_personal_message(aliased.clone(), &msg, SuiAddress::from(&aliased_pk), params),
            verify_personal_message(
                with_placeholder.clone(),
                &msg,
                SuiAddress::from(&placeholder_pk),
                params,
            ),
        )
    };
    assert_eq!(verify(&lenient), (true, true, true, true, true));
    assert_eq!(verify(&strict), (true, false, false, true, true));
}

#[test]
fn test_compact_encoding_check_skips_other_schemes_and_non_signers() {
    use crate::crypto::SignatureScheme;
    use fastcrypto::secp256r1::Secp256r1KeyPair;

    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let strict = VerifyParams::default().with_secp256r1_strict_public_keys(true);

    // An Ed25519 key whose first byte equals the compact encoding tag is not rejected. Each
    // attempt succeeds with probability 1/256.
    let mut rng = StdRng::from_seed([0; 32]);
    let ed_kp = (0..10_000)
        .map(|_| get_key_pair_from_rng::<Ed25519KeyPair, _>(&mut rng).1)
        .find(|kp| kp.public().as_bytes()[0] == 0x05)
        .map(SuiKeyPair::Ed25519)
        .expect("no Ed25519 key with first byte 0x05 found");
    let ed_sig = Signature::new_secure(&msg, &ed_kp);
    assert!(verify_personal_message(
        ed_sig,
        &msg,
        SuiAddress::from(&ed_kp.public()),
        &strict
    ));

    // A passkey member in the compact encoding that does not sign does not block the committee.
    let r1_kp = SuiKeyPair::Secp256r1(Secp256r1KeyPair::generate(&mut rng));
    let mut compact = r1_kp.public().as_ref().to_vec();
    compact[0] = 0x05;
    let passkey_member =
        PublicKey::try_from_bytes(SignatureScheme::PasskeyAuthenticator, &compact).unwrap();
    let passkey_multisig_pk =
        MultiSigPublicKey::new(vec![r1_kp.public(), passkey_member], vec![1, 1], 1).unwrap();
    let passkey_multisig = MultiSig::combine(
        vec![Signature::new_secure(&msg, &r1_kp).into()],
        passkey_multisig_pk.clone(),
    )
    .unwrap();
    assert!(verify_personal_message(
        passkey_multisig,
        &msg,
        SuiAddress::from(&passkey_multisig_pk),
        &strict
    ));
}

#[test]
fn test_multisig_denied_unless_a_member_uses_an_enabled_scheme() {
    use crate::crypto::SignatureScheme;
    use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
    use std::collections::BTreeSet;

    let mut keys = keys();
    keys.push(SuiKeyPair::MLDSA65(MLDSA65KeyPair::generate(
        &mut StdRng::from_seed([0; 32]),
    )));
    keys.push(SuiKeyPair::Ed25519(
        get_key_pair_from_rng(&mut StdRng::from_seed([1; 32])).1,
    ));
    keys.push(SuiKeyPair::Secp384r1(
        get_key_pair_from_rng(&mut StdRng::from_seed([2; 32])).1,
    ));
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sign = |i: usize| -> GenericSignature { Signature::new_secure(&msg, &keys[i]).into() };
    let ed25519 = SignatureScheme::ED25519;
    let secp256k1 = SignatureScheme::Secp256k1;
    let secp256r1 = SignatureScheme::Secp256r1;
    let mldsa65 = SignatureScheme::MLDSA65;
    let secp384r1 = SignatureScheme::Secp384r1;
    let multisig = SignatureScheme::MultiSig;

    // Key indices: 0 ed25519, 1 secp256k1, 2 secp256r1, 3 ML-DSA-65, 4 ed25519, 5 secp384r1. Each case
    // lists the members, the threshold, the signing members, the denied schemes, and the
    // expected denied schemes.
    let cases = [
        (vec![0, 1, 2], 2, vec![0, 1], vec![ed25519], vec![]),
        (
            vec![0, 1, 2],
            2,
            vec![0, 1],
            vec![ed25519, secp256k1],
            vec![ed25519, secp256k1],
        ),
        (vec![0, 1, 2], 2, vec![0, 1], vec![secp256r1], vec![]),
        (vec![0, 1, 2], 2, vec![0, 1], vec![multisig], vec![multisig]),
        (
            vec![0, 1, 2],
            2,
            vec![0, 1, 2],
            vec![ed25519, secp256k1],
            vec![],
        ),
        // These cases model a 2-of-2 wallet that holds a classical key and a post-quantum key.
        (vec![0, 3], 2, vec![0, 3], vec![ed25519], vec![]),
        (
            vec![0, 3],
            2,
            vec![0, 3],
            vec![ed25519, mldsa65],
            vec![ed25519, mldsa65],
        ),
        // These cases model a 2-of-3 wallet that holds two ed25519 keys and a post-quantum key.
        (vec![0, 4, 3], 2, vec![0, 3], vec![ed25519], vec![]),
        (vec![0, 4, 3], 2, vec![0, 4], vec![ed25519], vec![ed25519]),
        (vec![0, 5], 2, vec![0, 5], vec![ed25519], vec![]),
        (
            vec![0, 5],
            2,
            vec![0, 5],
            vec![ed25519, secp384r1],
            vec![ed25519, secp384r1],
        ),
    ];
    for (members, threshold, signers, denied, expected) in cases {
        let denied: BTreeSet<_> = denied.into_iter().collect();
        let expected: BTreeSet<_> = expected.into_iter().collect();
        let is_denied = |s| denied.contains(&s);
        let pks: Vec<_> = members.iter().map(|i| keys[*i].public()).collect();
        let weights = vec![1; members.len()];
        let sigs: Vec<_> = signers.iter().map(|i| sign(*i)).collect();

        let pk = MultiSigPublicKey::new(pks.clone(), weights.clone(), threshold).unwrap();
        let sig = GenericSignature::MultiSig(MultiSig::combine(sigs.clone(), pk).unwrap());
        assert_eq!(
            sig.denied_schemes(is_denied).unwrap(),
            expected,
            "{signers:?}"
        );

        // Validators reject ML-DSA-65 and secp384r1 members in the legacy format.
        if members.contains(&3) || members.contains(&5) {
            continue;
        }
        let pk = MultiSigPublicKeyLegacy::new(pks, weights, threshold).unwrap();
        let sig = GenericSignature::MultiSigLegacy(MultiSigLegacy::combine(sigs, pk).unwrap());
        assert_eq!(
            sig.denied_schemes(is_denied).unwrap(),
            expected,
            "{signers:?}"
        );
    }

    let single = sign(0);
    assert_eq!(
        single.denied_schemes(|s| s == ed25519).unwrap(),
        BTreeSet::from([ed25519])
    );
    assert!(
        single
            .denied_schemes(|s| s == secp256k1)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn test_multisig_denied_schemes_rejects_signatures_beyond_bitmap() {
    use crate::crypto::SignatureScheme;

    let keys = keys();
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sigs: Vec<GenericSignature> = keys
        .iter()
        .map(|k| Signature::new_secure(&msg, k).into())
        .collect();
    let pk =
        MultiSigPublicKey::new(keys.iter().map(|k| k.public()).collect(), vec![1; 3], 1).unwrap();
    let all = MultiSig::combine(sigs, pk.clone()).unwrap();

    // The bitmap marks only the ed25519 member, so verification never checks the secp256k1
    // and secp256r1 signatures that follow it.
    let padded =
        GenericSignature::MultiSig(MultiSig::insecure_new(all.get_sigs().to_vec(), 0b001, pk));
    assert!(
        padded
            .denied_schemes(|s| s == SignatureScheme::ED25519)
            .is_err()
    );
}

struct CountTestMultiSig {
    multisig_pk: MultiSigPublicKey,
    address: SuiAddress,
    msg: IntentMessage<PersonalMessage>,
    sigs: Vec<CompressedSignature>,
}

/// Builds a 1-of-3 multisig over `keys()`, with a signature from each member.
fn count_test_multisig() -> CountTestMultiSig {
    let keys = keys();
    let multisig_pk = MultiSigPublicKey::new(
        keys.iter().map(|kp| kp.public()).collect(),
        vec![1; keys.len()],
        1,
    )
    .unwrap();
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sigs = keys
        .iter()
        .map(|kp| {
            GenericSignature::from(Signature::new_secure(&msg, kp))
                .to_compressed()
                .unwrap()
        })
        .collect();
    CountTestMultiSig {
        address: SuiAddress::from(&multisig_pk),
        multisig_pk,
        msg,
        sigs,
    }
}

fn is_count_mismatch(res: Result<(), crate::error::SuiErrorKind>) -> bool {
    matches!(res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
        if error.contains("does not match bitmap member count"))
}

#[test]
fn test_multisig_signature_count_must_match_bitmap() {
    let CountTestMultiSig {
        multisig_pk,
        address,
        msg,
        sigs,
    } = count_test_multisig();
    let strict = VerifyParams::default().with_strict_multisig_signature_count(true);
    let verify = |sigs: Vec<_>, bitmap| {
        MultiSig::insecure_new(sigs, bitmap, multisig_pk.clone())
            .verify_claims(
                &msg,
                address,
                &strict,
                Arc::new(VerifiedDigestCache::new_empty()),
            )
            .map_err(|e| e.into_inner())
    };

    assert!(verify(vec![sigs[0].clone()], 0b001).is_ok());
    assert!(verify(vec![sigs[0].clone(), sigs[1].clone()], 0b011).is_ok());
    // The bitmap does not mark the second signature.
    assert!(is_count_mismatch(verify(
        vec![sigs[0].clone(), sigs[1].clone()],
        0b001
    )));
    // The bitmap marks a second member, which has no signature.
    assert!(is_count_mismatch(verify(vec![sigs[0].clone()], 0b011)));
    // An extra signature that would fail verification is rejected for its count.
    let other_msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Goodbye".as_bytes().to_vec(),
        },
    );
    let invalid = GenericSignature::from(Signature::new_secure(&other_msg, &keys()[1]))
        .to_compressed()
        .unwrap();
    assert!(is_count_mismatch(verify(
        vec![sigs[0].clone(), invalid],
        0b001
    )));
}

#[test]
fn test_legacy_multisig_signature_count_must_match_bitmap() {
    use crate::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
    use crate::sui_serde::SuiBitmap;
    use serde_with::serde_as;

    // This struct mirrors the wire layout of `MultiSigLegacy`, whose fields are private.
    #[serde_as]
    #[derive(serde::Serialize)]
    struct LegacyLayout {
        sigs: Vec<CompressedSignature>,
        #[serde_as(as = "SuiBitmap")]
        bitmap: RoaringBitmap,
        multisig_pk: MultiSigPublicKeyLegacy,
    }

    let keys = keys();
    let multisig_pk =
        MultiSigPublicKeyLegacy::new(keys.iter().map(|kp| kp.public()).collect(), vec![1; 3], 1)
            .unwrap();
    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Hello".as_bytes().to_vec(),
        },
    );
    let sigs: Vec<_> = keys
        .iter()
        .map(|kp| {
            GenericSignature::from(Signature::new_secure(&msg, kp))
                .to_compressed()
                .unwrap()
        })
        .collect();
    let address = SuiAddress::from(&MultiSigPublicKey::try_from(multisig_pk.clone()).unwrap());
    let strict = VerifyParams::default().with_strict_multisig_signature_count(true);
    let verify = |sigs: Vec<CompressedSignature>, members: &[u32]| {
        let bytes = bcs::to_bytes(&LegacyLayout {
            sigs,
            bitmap: members.iter().copied().collect(),
            multisig_pk: multisig_pk.clone(),
        })
        .unwrap();
        bcs::from_bytes::<MultiSigLegacy>(&bytes)
            .unwrap()
            .verify_claims(
                &msg,
                address,
                &strict,
                Arc::new(VerifiedDigestCache::new_empty()),
            )
            .map_err(|e| e.into_inner())
    };

    assert!(verify(vec![sigs[0].clone(), sigs[1].clone()], &[0, 1]).is_ok());
    assert!(is_count_mismatch(verify(
        vec![sigs[0].clone(), sigs[1].clone()],
        &[0]
    )));
    assert!(is_count_mismatch(verify(vec![sigs[0].clone()], &[0, 1])));
}

#[test]
fn test_multisig_signature_count_check_is_off_by_default() {
    assert!(!VerifyParams::default().strict_multisig_signature_count);
    let params = VerifyParams::new(
        Default::default(),
        vec![],
        ZkLoginEnv::Test,
        true,
        true,
        true,
        None,
        true,
        true,
    );
    assert!(!params.strict_multisig_signature_count);
}

/// Verification rejects a zkLogin signature with a secp384r1 ephemeral key that the bitmap does not
/// mark, whether or not secp384r1 is on and the signature count is checked. Older binaries fail to
/// parse it. Block validation does not count it, because older binaries decode the block.
#[test]
fn test_multisig_rejects_unmarked_zklogin_secp384r1_key() {
    let CountTestMultiSig {
        multisig_pk,
        address,
        msg,
        sigs,
    } = count_test_multisig();
    let ephemeral_key = SuiKeyPair::Secp384r1(get_key_pair().1);
    let zklogin_sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        crate::zk_login_util::get_zklogin_inputs(),
        10,
        Signature::new_secure(&msg, &ephemeral_key),
    ))
    .to_compressed()
    .unwrap();
    let multisig = MultiSig::insecure_new(vec![sigs[0].clone(), zklogin_sig], 0b001, multisig_pk);
    assert!(!multisig.uses_secp384r1());
    assert!(!GenericSignature::MultiSig(multisig.clone()).uses_secp384r1());

    for accept_secp384r1 in [false, true] {
        for strict_signature_count in [false, true] {
            let params = VerifyParams::default()
                .with_secp384r1(accept_secp384r1)
                .with_strict_multisig_signature_count(strict_signature_count);
            let res = multisig
                .verify_claims(
                    &msg,
                    address,
                    &params,
                    Arc::new(VerifiedDigestCache::new_empty()),
                )
                .map_err(|e| e.into_inner());
            assert!(
                matches!(&res, Err(crate::error::SuiErrorKind::InvalidSignature { error })
                    if error.contains("secp384r1 ephemeral key not supported inside multisig")),
                "{res:?}"
            );
        }
    }
}

/// With the flag off, verification pairs signatures with bitmap members as it did before the
/// flag, and reports the mismatch through `debug_fatal`.
// `debug_fatal` panics only when debug assertions are on.
#[cfg(debug_assertions)]
#[test]
#[should_panic(
    expected = "zip_debug_eq: second iterator shorter than first (created at crates/sui-types/src/multisig.rs"
)]
fn test_multisig_signature_count_unchecked_with_flag_off() {
    let CountTestMultiSig {
        multisig_pk,
        address,
        msg,
        sigs,
    } = count_test_multisig();
    let _ = MultiSig::insecure_new(vec![sigs[0].clone(), sigs[1].clone()], 0b001, multisig_pk)
        .verify_claims(
            &msg,
            address,
            &VerifyParams::default(),
            Arc::new(VerifiedDigestCache::new_empty()),
        );
}
