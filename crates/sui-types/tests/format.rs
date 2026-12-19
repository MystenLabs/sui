// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::traits::ToFromBytes;
use fastcrypto_zkp::bn254::zk_login::OIDCProvider;
use fastcrypto_zkp::zk_login_utils::Bn254FrElement;
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{ModuleId, StructTag, TypeTag};
use rand::SeedableRng;
use rand::rngs::StdRng;
use roaring::RoaringBitmap;
use serde_reflection::{Registry, Result, Samples, Tracer, TracerConfig};
use shared_crypto::intent::{Intent, IntentMessage, PersonalMessage};
use std::str::FromStr;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::{
    AggregateAuthoritySignature, AuthorityQuorumSignInfo, AuthorityStrongQuorumSignInfo,
    VALIDATOR_MLDSA44_FLAG,
};
use sui_types::effects::{AccumulatorOperation, AccumulatorValue, TransactionEvents};
use sui_types::event::Event;
use sui_types::execution::ExecutionTimeObservationKey;
use sui_types::execution_status::{
    CommandArgumentError, ExecutionErrorKind, ExecutionStatus, PackageUpgradeError,
    TypeArgumentError,
};
use sui_types::full_checkpoint_content::{CheckpointData, CheckpointTransaction};
use sui_types::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointCommitment, PqCertifiedCheckpointSummary,
    PqSignedCheckpointSummary,
};
use sui_types::messages_consensus::ConsensusDeterminedVersionAssignments;
use sui_types::messages_grpc::ObjectInfoRequestKind;
use sui_types::move_package::TypeOrigin;
use sui_types::object::Object;
use sui_types::pq_sign_info::{MerkleProof, PqQuorumSignInfo};
use sui_types::transaction::{
    AllowedProposers, GenesisObject, Reservation, SenderSignedData, SharedObjectMutability,
    StoredExecutionTimeObservations, TransactionData, WithdrawFrom, WithdrawalTypeArg,
};
use sui_types::type_input::{StructInput, TypeInput};
use sui_types::{
    base_types::MoveObjectType_,
    crypto::Signer,
    messages_checkpoint::{
        CheckpointContents, CheckpointContentsDigest, CheckpointDigest, CheckpointSummary,
        FullCheckpointContents,
    },
    transaction::TransactionExpiration,
};
use sui_types::{
    base_types::{
        self, MoveObjectType, ObjectDigest, ObjectID, TransactionDigest, TransactionEffectsDigest,
    },
    crypto::{
        AccountKeyPair, AuthorityKeyPair, AuthorityPublicKeyBytes, AuthoritySignature,
        KeypairTraits, Signature, SuiKeyPair, get_key_pair, get_key_pair_from_rng,
    },
    multisig::{MultiSig, MultiSigPublicKey},
    object::{Data, Owner},
    signature::GenericSignature,
    storage::DeleteKind,
    transaction::{
        Argument, CallArg, Command, EndOfEpochTransactionKind, ObjectArg, TransactionKind,
    },
};
use sui_types::{
    crypto::{PublicKey, ZkLoginPublicIdentifier},
    effects::{IDOperation, ObjectIn, ObjectOut, TransactionEffects, UnchangedConsensusKind},
    utils::{DEFAULT_ADDRESS_SEED, load_zklogin_v2_test_vector},
    zk_login_authenticator::ZkLoginWithEnclave,
};

fn get_registry() -> Result<Registry> {
    let config = TracerConfig::default()
        .record_samples_for_structs(true)
        .record_samples_for_newtype_structs(true);
    let mut tracer = Tracer::new(config);
    let mut samples = Samples::new();
    // 1. Record samples for types with custom deserializers.
    // We want to call
    // tracer.trace_value(&mut samples, ...)?;
    // with all the base types contained in messages, especially the ones with custom serializers;
    // or involving generics (see [serde_reflection documentation](https://novifinancial.github.io/serde-reflection/serde_reflection/index.html)).

    let m = ModuleId::new(AccountAddress::ZERO, Identifier::new("foo").unwrap());
    tracer.trace_value(&mut samples, &m).unwrap();
    tracer
        .trace_value(&mut samples, &Identifier::new("foo").unwrap())
        .unwrap();

    let (addr, kp): (_, AuthorityKeyPair) = get_key_pair();
    let (s_addr, s_kp): (_, AccountKeyPair) = get_key_pair();
    let pk: AuthorityPublicKeyBytes = kp.public().into();
    tracer.trace_value(&mut samples, &addr).unwrap();
    tracer.trace_value(&mut samples, &kp).unwrap();
    tracer.trace_value(&mut samples, &pk).unwrap();

    tracer.trace_value(&mut samples, &s_addr).unwrap();
    tracer.trace_value(&mut samples, &s_kp).unwrap();

    // We have two signature types: one for Authority Signatures, which don't include the PubKey ...
    let sig: AuthoritySignature = Signer::sign(&kp, b"hello world");
    tracer.trace_value(&mut samples, &sig).unwrap();
    // ... and the user signature which does

    let sig: Signature = Signer::sign(&s_kp, b"hello world");
    tracer.trace_value(&mut samples, &sig).unwrap();

    let kp1: SuiKeyPair =
        SuiKeyPair::Ed25519(get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1);
    let kp2: SuiKeyPair =
        SuiKeyPair::Secp256k1(get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1);
    let kp3: SuiKeyPair =
        SuiKeyPair::Secp256r1(get_key_pair_from_rng(&mut StdRng::from_seed([0; 32])).1);
    let pk_zklogin = PublicKey::ZkLogin(
        ZkLoginPublicIdentifier::new(
            &OIDCProvider::Twitch.get_config().iss,
            &Bn254FrElement::from_str(DEFAULT_ADDRESS_SEED).unwrap(),
        )
        .unwrap(),
    );
    let (zklogin_v2_signer, pk_zklogin_v2, zklogin_v2_inputs, _, zklogin_v2_max_epoch) =
        load_zklogin_v2_test_vector();
    let multisig_pk = MultiSigPublicKey::new(
        vec![
            kp1.public(),
            kp2.public(),
            kp3.public(),
            pk_zklogin,
            pk_zklogin_v2,
        ],
        vec![1, 1, 1, 1, 1],
        2,
    )
    .unwrap();

    let msg = IntentMessage::new(
        Intent::sui_transaction(),
        PersonalMessage {
            message: "Message".as_bytes().to_vec(),
        },
    );

    let sig1: GenericSignature = Signature::new_secure(&msg, &kp1).into();
    let sig2: GenericSignature = Signature::new_secure(&msg, &kp2).into();
    let sig3: GenericSignature = Signature::new_secure(&msg, &kp3).into();
    let sig4: GenericSignature = GenericSignature::from_str("BQNNMTczMTgwODkxMjU5NTI0MjE3MzYzNDIyNjM3MTc5MzI3MTk0Mzc3MTc4NDQyODI0MTAxODc5NTc5ODQ3NTE5Mzk5NDI4OTgyNTEyNTBNMTEzNzM5NjY2NDU0NjkxMjI1ODIwNzQwODIyOTU5ODUzODgyNTg4NDA2ODE2MTgyNjg1OTM5NzY2OTczMjU4OTIyODA5MTU2ODEyMDcBMQMCTDU5Mzk4NzExNDczNDg4MzQ5OTczNjE3MjAxMjIyMzg5ODAxNzcxNTIzMDMyNzQzMTEwNDcyNDk5MDU5NDIzODQ5MTU3Njg2OTA4OTVMNDUzMzU2ODI3MTEzNDc4NTI3ODczMTIzNDU3MDM2MTQ4MjY1MTk5Njc0MDc5MTg4ODI4NTg2NDk2Njg4NDAzMjcxNzA0OTgxMTcwOAJNMTA1NjQzODcyODUwNzE1NTU0Njk3NTM5OTA2NjE0MTA4NDAxMTg2MzU5MjU0NjY1OTcwMzcwMTgwNTg3NzAwNDEzNDc1MTg0NjEzNjhNMTI1OTczMjM1NDcyNzc1NzkxNDQ2OTg0OTYzNzIyNDI2MTUzNjgwODU4MDEzMTMzNDMxNTU3MzU1MTEzMzAwMDM4ODQ3Njc5NTc4NTQCATEBMANNMTU3OTE1ODk0NzI1NTY4MjYyNjMyMzE2NDQ3Mjg4NzMzMzc2MjkwMTUyNjk5ODQ2OTk0MDQwNzM2MjM2MDMzNTI1Mzc2Nzg4MTMxNzFMNDU0Nzg2NjQ5OTI0ODg4MTQ0OTY3NjE2MTE1ODAyNDc0ODA2MDQ4NTM3MzI1MDAyOTQyMzkwNDExMzAxNzQyMjUzOTAzNzE2MjUyNwExMXdpYVhOeklqb2lhSFIwY0hNNkx5OXBaQzUwZDJsMFkyZ3VkSFl2YjJGMWRHZ3lJaXcCMmV5SmhiR2NpT2lKU1V6STFOaUlzSW5SNWNDSTZJa3BYVkNJc0ltdHBaQ0k2SWpFaWZRTTIwNzk0Nzg4NTU5NjIwNjY5NTk2MjA2NDU3MDIyOTY2MTc2OTg2Njg4NzI3ODc2MTI4MjIzNjI4MTEzOTE2MzgwOTI3NTAyNzM3OTExCgAAAAAAAABhAG6Bf8BLuaIEgvF8Lx2jVoRWKKRIlaLlEJxgvqwq5nDX+rvzJxYAUFd7KeQBd9upNx+CHpmINkfgj26jcHbbqAy5xu4WMO8+cRFEpkjbBruyKE9ydM++5T/87lA8waSSAA==").unwrap();
    let sig5: GenericSignature = GenericSignature::from_str("BiVYDmenOnqS+thmz5m5SrZnWaKXZLVxgh+rri6LHXs25B0AAAAAnQF7InR5cGUiOiJ3ZWJhdXRobi5nZXQiLCAiY2hhbGxlbmdlIjoiQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQSIsIm9yaWdpbiI6Imh0dHA6Ly9sb2NhbGhvc3Q6NTE3MyIsImNyb3NzT3JpZ2luIjpmYWxzZSwgInVua25vd24iOiAidW5rbm93biJ9YgJMwqcOmZI7F/N+K5SMe4DRYCb4/cDWW68SFneSHoD2GxKKhksbpZ5rZpdrjSYABTCsFQQBpLORzTvbj4edWKd/AsEBeovrGvHR9Ku7critg6k7qvfFlPUngujXfEzXd8Eg").unwrap();

    let sig_v2 = ZkLoginWithEnclave::new(
        zklogin_v2_inputs,
        zklogin_v2_max_epoch,
        Signature::new_secure(&msg, &zklogin_v2_signer),
    )
    .unwrap();
    let multi_sig = MultiSig::combine(
        vec![
            sig1.clone(),
            sig2.clone(),
            sig3.clone(),
            sig4.clone(),
            sig_v2.into(),
        ],
        multisig_pk,
    )
    .unwrap();
    tracer.trace_value(&mut samples, &multi_sig).unwrap();
    tracer
        .trace_type::<sui_sdk_types::ZkLoginSecondSignatureKind>(&samples)
        .unwrap();

    let generic_sig_multi = GenericSignature::MultiSig(multi_sig);
    tracer
        .trace_value(&mut samples, &generic_sig_multi)
        .unwrap();

    // A hybrid ML-DSA + Ed25519 committee pins the BCS variant index of the
    // MLDSA65 arms of both PublicKey and CompressedSignature.
    let kp_mldsa = SuiKeyPair::MLDSA65(
        fastcrypto_pq::mldsa65::MLDSA65KeyPair::from_bytes(&[2u8; 32]).unwrap(),
    );
    let hybrid_pk =
        MultiSigPublicKey::new(vec![kp_mldsa.public(), kp1.public()], vec![1, 1], 2).unwrap();
    let sig_mldsa: GenericSignature = Signature::new_secure(&msg, &kp_mldsa).into();
    let hybrid_multisig = MultiSig::combine(vec![sig_mldsa, sig1.clone()], hybrid_pk).unwrap();
    tracer.trace_value(&mut samples, &hybrid_multisig).unwrap();

    // A secp384r1 + Ed25519 committee pins the BCS variant index of the
    // Secp384r1 arms of both PublicKey and CompressedSignature.
    let kp_secp384r1 = SuiKeyPair::Secp384r1(
        fastcrypto::secp384r1::Secp384r1KeyPair::from_bytes(&[3u8; 48]).unwrap(),
    );
    let secp384r1_pk =
        MultiSigPublicKey::new(vec![kp_secp384r1.public(), kp1.public()], vec![1, 1], 2).unwrap();
    let sig_secp384r1: GenericSignature = Signature::new_secure(&msg, &kp_secp384r1).into();
    let secp384r1_multisig =
        MultiSig::combine(vec![sig_secp384r1, sig1.clone()], secp384r1_pk).unwrap();
    tracer
        .trace_value(&mut samples, &secp384r1_multisig)
        .unwrap();

    tracer.trace_value(&mut samples, &sig1).unwrap();
    tracer.trace_value(&mut samples, &sig2).unwrap();
    tracer.trace_value(&mut samples, &sig3).unwrap();
    tracer.trace_value(&mut samples, &sig4).unwrap();
    tracer.trace_value(&mut samples, &sig5).unwrap();
    // ObjectID and SuiAddress are the same length
    let oid: ObjectID = addr.into();
    tracer.trace_value(&mut samples, &oid).unwrap();

    // ObjectDigest and Transaction digest use the `serde_as`speedup for ser/de => trace them
    let od = ObjectDigest::random();
    let td = TransactionDigest::random();
    tracer.trace_value(&mut samples, &od).unwrap();
    tracer.trace_value(&mut samples, &td).unwrap();

    let teff = TransactionEffectsDigest::random();
    tracer.trace_value(&mut samples, &teff).unwrap();

    let ccd = CheckpointContentsDigest::random();
    tracer.trace_value(&mut samples, &ccd).unwrap();

    let struct_tag = StructTag::from_str("0x2::coin::Coin<0x2::sui::SUI>").unwrap();
    tracer.trace_value(&mut samples, &struct_tag).unwrap();

    let ccd = CheckpointDigest::random();
    tracer.trace_value(&mut samples, &ccd).unwrap();

    let tot = TypeOrigin {
        module_name: "module_name".to_string(),
        datatype_name: "datatype_name".to_string(),
        package: ObjectID::random(),
    };
    tracer.trace_value(&mut samples, &tot).unwrap();

    let si = StructInput {
        address: AccountAddress::ZERO,
        module: "foo".to_owned(),
        name: "bar".to_owned(),
        type_params: vec![TypeInput::Bool],
    };
    tracer.trace_value(&mut samples, &si).unwrap();

    // `proposers` serializes as a plain vector but refuses to deserialize an empty one, so the
    // tracer needs a sample rather than a synthesized value.
    let allowed_proposers = AllowedProposers {
        epoch: 0,
        proposers: nonempty::nonempty![0u32],
    };
    tracer
        .trace_value(&mut samples, &allowed_proposers)
        .unwrap();

    // 2. Trace the main entry point(s) + every enum separately.
    tracer.trace_type::<StructInput>(&samples).unwrap();
    tracer.trace_type::<TypeInput>(&samples).unwrap();
    tracer.trace_type::<Owner>(&samples).unwrap();
    tracer.trace_type::<ExecutionStatus>(&samples).unwrap();
    tracer.trace_type::<ExecutionErrorKind>(&samples).unwrap();
    tracer.trace_type::<Reservation>(&samples).unwrap();
    tracer.trace_type::<WithdrawFrom>(&samples).unwrap();
    tracer.trace_type::<WithdrawalTypeArg>(&samples).unwrap();
    tracer.trace_type::<CallArg>(&samples).unwrap();
    tracer.trace_type::<ObjectArg>(&samples).unwrap();
    tracer
        .trace_type::<SharedObjectMutability>(&samples)
        .unwrap();
    tracer.trace_type::<Data>(&samples).unwrap();
    tracer.trace_type::<TypeTag>(&samples).unwrap();
    tracer
        .trace_type::<ObjectInfoRequestKind>(&samples)
        .unwrap();
    tracer.trace_type::<TransactionKind>(&samples).unwrap();
    tracer
        .trace_type::<ConsensusDeterminedVersionAssignments>(&samples)
        .unwrap();
    tracer.trace_type::<MoveObjectType>(&samples).unwrap();
    tracer.trace_type::<MoveObjectType_>(&samples).unwrap();
    tracer
        .trace_type::<base_types::SuiAddress>(&samples)
        .unwrap();
    tracer.trace_type::<DeleteKind>(&samples).unwrap();
    tracer.trace_type::<Argument>(&samples).unwrap();
    tracer.trace_type::<Command>(&samples).unwrap();
    tracer.trace_type::<CommandArgumentError>(&samples).unwrap();
    tracer.trace_type::<TypeArgumentError>(&samples).unwrap();
    tracer.trace_type::<PackageUpgradeError>(&samples).unwrap();
    tracer
        .trace_type::<TransactionExpiration>(&samples)
        .unwrap();
    tracer
        .trace_type::<ExecutionTimeObservationKey>(&samples)
        .unwrap();
    tracer
        .trace_type::<StoredExecutionTimeObservations>(&samples)
        .unwrap();
    tracer
        .trace_type::<EndOfEpochTransactionKind>(&samples)
        .unwrap();

    tracer.trace_type::<IDOperation>(&samples).unwrap();
    tracer.trace_type::<ObjectIn>(&samples).unwrap();
    tracer.trace_type::<ObjectOut>(&samples).unwrap();
    tracer
        .trace_type::<UnchangedConsensusKind>(&samples)
        .unwrap();
    tracer.trace_type::<AccumulatorValue>(&samples).unwrap();
    tracer.trace_type::<AccumulatorOperation>(&samples).unwrap();
    tracer.trace_type::<TransactionEffects>(&samples).unwrap();

    // uncomment once GenericSignature is added
    tracer
        .trace_type::<FullCheckpointContents>(&samples)
        .unwrap();
    tracer.trace_type::<CheckpointContents>(&samples).unwrap();
    tracer.trace_type::<CheckpointSummary>(&samples).unwrap();

    let sender_data = SenderSignedData::new(
        TransactionData::new_with_gas_coins(
            TransactionKind::EndOfEpochTransaction(Vec::new()),
            SuiAddress::ZERO,
            Vec::new(),
            0,
            0,
        ),
        Vec::new(),
    );
    tracer.trace_value(&mut samples, &sender_data).unwrap();

    let quorum_sig: AuthorityStrongQuorumSignInfo = AuthorityQuorumSignInfo {
        epoch: 0,
        signature: AggregateAuthoritySignature::default(),
        signers_map: RoaringBitmap::default(),
    };
    tracer.trace_value(&mut samples, &quorum_sig).unwrap();

    tracer
        .trace_type::<CertifiedCheckpointSummary>(&samples)
        .unwrap();

    let pq_quorum_sig = PqQuorumSignInfo {
        epoch: 0,
        scheme: VALIDATOR_MLDSA44_FLAG,
        signers_map: [0].into_iter().collect(),
        merkle_proofs: vec![MerkleProof {
            leaf_index: 0,
            path: vec![[0; 32]],
        }],
        signatures: vec![vec![0]],
    };
    tracer.trace_value(&mut samples, &pq_quorum_sig).unwrap();
    tracer
        .trace_type::<PqCertifiedCheckpointSummary>(&samples)
        .unwrap();
    tracer
        .trace_type::<PqSignedCheckpointSummary>(&samples)
        .unwrap();

    let event = Event {
        package_id: ObjectID::random(),
        transaction_module: Identifier::new("foo").unwrap(),
        sender: SuiAddress::ZERO,
        type_: struct_tag.clone(),
        contents: vec![0],
    };
    tracer.trace_value(&mut samples, &event).unwrap();

    tracer.trace_type::<Object>(&samples).unwrap();

    tracer.trace_type::<TransactionEvents>(&samples).unwrap();
    tracer
        .trace_type::<CheckpointTransaction>(&samples)
        .unwrap();

    tracer.trace_type::<CheckpointData>(&samples).unwrap();

    tracer.trace_type::<TransactionData>(&samples).unwrap();
    tracer.trace_type::<GenesisObject>(&samples).unwrap();
    tracer.trace_type::<CheckpointCommitment>(&samples).unwrap();

    tracer.registry()
}

#[test]
fn test_format() {
    let registry = get_registry().unwrap();

    insta::assert_yaml_snapshot!("sui.yaml", registry);
}
