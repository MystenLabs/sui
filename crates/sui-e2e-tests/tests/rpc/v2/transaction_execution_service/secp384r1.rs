// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use shared_crypto::intent::{Intent, IntentMessage};
use sui_macros::sim_test;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_client::TransactionExecutionServiceClient;
use sui_rpc::proto::sui::rpc::v2::{
    Bcs, ExecuteTransactionRequest, ExecutedTransaction, SignatureScheme, SimpleSignature,
    Transaction, UserSignature, user_signature,
};
use sui_types::crypto::{Signature, SuiKeyPair, get_key_pair};
use sui_types::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
use sui_types::signature::GenericSignature;
use test_cluster::TestClusterBuilder;

use super::mldsa65::{execute, signed_transfer};

/// Submits the secp384r1 signature as BCS and as proto fields, so the server also rebuilds it
/// from the fields.
#[sim_test]
async fn execute_transaction_secp384r1() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_secp384r1_auth_for_testing(true);
        config
    });
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let kp = SuiKeyPair::Secp384r1(get_key_pair().1);

    let (tx_data, sig) = signed_transfer(&test_cluster, &kp).await;
    let executed = execute(&test_cluster, &tx_data, {
        let mut message = UserSignature::default();
        message.bcs = Some(Bcs::from(sig.as_ref().to_owned()));
        message
    })
    .await;
    assert_secp384r1_signature(&executed);

    let (tx_data, sig) = signed_transfer(&test_cluster, &kp).await;
    let executed = execute(&test_cluster, &tx_data, {
        let mut message = UserSignature::default();
        message.set_scheme(SignatureScheme::Secp384r1);
        message.signature = Some(user_signature::Signature::Simple(SimpleSignature::from(
            &sig,
        )));
        message
    })
    .await;
    assert_secp384r1_signature(&executed);
}

/// sui-sdk-types decodes a legacy multisig with a secp384r1 member signature, and sui-types
/// refuses it. The server reports it as an invalid argument, not as an internal error.
#[sim_test]
async fn execute_transaction_legacy_multisig_with_secp384r1_signature() {
    let test_cluster = TestClusterBuilder::new()
        .with_num_validators(1)
        .build()
        .await;
    let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
    let p384_kp = SuiKeyPair::Secp384r1(get_key_pair().1);

    let (tx_data, ed_sig) = signed_transfer(&test_cluster, &ed_kp).await;
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), tx_data.clone());
    let p384_sig = GenericSignature::from(Signature::new_secure(&intent_msg, &p384_kp));

    let committee = MultiSigPublicKeyLegacy::new(vec![ed_kp.public()], vec![1], 1).unwrap();
    let legacy = GenericSignature::MultiSigLegacy(
        MultiSigLegacy::combine(vec![ed_sig.into()], committee).unwrap(),
    );
    // `combine` cannot put a secp384r1 signature on this committee, so this replaces the
    // signature list in the bytes.
    let GenericSignature::MultiSigLegacy(inner) = &legacy else {
        panic!("expected a legacy multisig");
    };
    let old_sigs = bcs::to_bytes(inner.get_sigs()).unwrap();
    let (flag, rest) = legacy.as_ref().split_at(1);
    let after_sigs = rest.strip_prefix(old_sigs.as_slice()).unwrap();
    let sigs = bcs::to_bytes(&vec![p384_sig.to_compressed().unwrap()]).unwrap();
    let signature = [flag, &sigs, after_sigs].concat();

    let mut client = TransactionExecutionServiceClient::connect(test_cluster.rpc_url().to_owned())
        .await
        .unwrap();
    let error = client
        .execute_transaction({
            let mut message = ExecuteTransactionRequest::default();
            message.transaction = Some({
                let mut message = Transaction::default();
                message.bcs = Some(Bcs::serialize(&tx_data).unwrap());
                message
            });
            message.signatures = vec![UserSignature::default().with_bcs(signature)];
            message
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error:?}");
    assert!(
        error.message().contains("invalid signature"),
        "unexpected error message: {}",
        error.message()
    );
}

fn assert_secp384r1_signature(transaction: &ExecutedTransaction) {
    let signature = &transaction.signatures[0];
    assert_eq!(signature.scheme(), SignatureScheme::Secp384r1);
    let simple = signature.simple();
    assert_eq!(simple.scheme(), SignatureScheme::Secp384r1);
    assert_eq!(simple.signature().len(), 96);
    assert_eq!(simple.public_key().len(), 49);
}
