// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use sui_macros::sim_test;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::proto::sui::rpc::v2::{
    Bcs, ExecutedTransaction, SignatureScheme, SimpleSignature, UserSignature, user_signature,
};
use sui_types::crypto::{SuiKeyPair, get_key_pair};
use test_cluster::TestClusterBuilder;

use super::mldsa65::{execute, signed_transfer};

/// gRPC execution carries the secp384r1 scheme through the proto. The signature is submitted
/// both as BCS and as structured proto fields, so the server rebuilds it from fields too.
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

fn assert_secp384r1_signature(transaction: &ExecutedTransaction) {
    let signature = &transaction.signatures[0];
    assert_eq!(signature.scheme(), SignatureScheme::Secp384r1);
    let simple = signature.simple();
    assert_eq!(simple.scheme(), SignatureScheme::Secp384r1);
    assert_eq!(simple.signature().len(), 96);
    assert_eq!(simple.public_key().len(), 49);
}
