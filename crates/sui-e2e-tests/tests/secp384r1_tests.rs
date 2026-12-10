// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::traits::ToFromBytes;
use shared_crypto::intent::{Intent, IntentMessage};
use std::net::SocketAddr;
use sui_core::authority_client::AuthorityAPI;
use sui_macros::sim_test;
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::{Signature, SignatureScheme, SuiKeyPair, get_key_pair};
use sui_types::effects::TransactionEffectsAPI;
use sui_types::error::{SuiErrorKind, SuiResult, UserInputError};
use sui_types::messages_grpc::SubmitTxRequest;
use sui_types::multisig::{MultiSig, MultiSigPublicKey};
use sui_types::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
use sui_types::signature::GenericSignature;
use sui_types::transaction::{Transaction, TransactionData};
use sui_types::transaction_driver_types::{
    ExecuteTransactionRequestType, ExecuteTransactionRequestV3,
};
use test_cluster::{TestCluster, TestClusterBuilder};

/// OpenSSL P-384 key with private scalar 0x0102...2f30 and its Sui address,
/// blake2b256(0x09 || compressed public key), computed outside fastcrypto.
const VECTOR_PRIVATE_KEY: &str = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f202122232425262728292a2b2c2d2e2f30";
const VECTOR_ADDRESS: &str = "0x1f96401f0b4d7129fba9e18567c228b098650f219383b2b07ca8c28b5cf6b21f";

fn secp384r1_keypair() -> SuiKeyPair {
    SuiKeyPair::Secp384r1(get_key_pair().1)
}

/// Submits to one validator, so `Ok` means that validator's signature
/// verification accepted the transaction.
async fn execute_tx(tx: Transaction, test_cluster: &TestCluster) -> SuiResult {
    test_cluster
        .authority_aggregator()
        .authority_clients
        .values()
        .next()
        .unwrap()
        .authority_client()
        .submit_transaction(
            SubmitTxRequest::new_transaction(tx),
            Some(SocketAddr::new([127, 0, 0, 1].into(), 0)),
        )
        .await
        .map(|_| ())
}

/// Fund the keypair's address and build an unsigned transfer from it.
async fn funded_transfer(test_cluster: &TestCluster, kp: &SuiKeyPair) -> TransactionData {
    let sender = SuiAddress::from(&kp.public());
    let rgp = test_cluster.get_reference_gas_price().await;
    let gas = test_cluster
        .fund_address_and_return_gas(rgp, Some(20000000000), sender)
        .await;
    TestTransactionBuilder::new(sender, gas, rgp)
        .transfer_sui(None, SuiAddress::ZERO)
        .build()
}

fn sign(tx_data: TransactionData, kp: &SuiKeyPair) -> Transaction {
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), tx_data);
    let sig = Signature::new_secure(&intent_msg, kp);
    Transaction::from_generic_sig_data(intent_msg.value, vec![GenericSignature::Signature(sig)])
}

/// Tests of the enabled path turn the flag on explicitly rather than depending
/// on which protocol versions carry it, except
/// `test_secp384r1_enabled_on_devnet_by_default`, which checks the version.
fn enable_secp384r1() -> sui_protocol_config::OverrideGuard {
    ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_secp384r1_auth_for_testing(true);
        config
    })
}

fn disable_secp384r1() -> sui_protocol_config::OverrideGuard {
    ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_secp384r1_auth_for_testing(false);
        config
    })
}

fn is_unsupported(err: &SuiErrorKind, needle: &str) -> bool {
    matches!(
        err,
        SuiErrorKind::UserInputError {
            error: UserInputError::Unsupported(msg)
        } if msg.contains(needle)
    )
}

#[sim_test]
async fn test_secp384r1_transfer_executes() {
    let _guard = enable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let kp = secp384r1_keypair();
    let tx_data = funded_transfer(&test_cluster, &kp).await;
    let tx = sign(tx_data, &kp);
    let digest = *tx.digest();
    let sent_signatures = tx.data().tx_signatures().to_vec();

    // This waits until the fullnode has executed the checkpoint holding the
    // transaction and indexed it.
    let (effects, _) = test_cluster
        .execute_transaction_return_raw_effects(tx)
        .await
        .unwrap();
    assert!(effects.status().is_ok(), "{:?}", effects.status());

    // The fullnode serves the stored transaction with the secp384r1 signature unchanged.
    let fetched = test_cluster
        .grpc_client()
        .get_transaction(&digest)
        .await
        .unwrap();
    assert_eq!(fetched.signatures, sent_signatures);
}

#[sim_test]
async fn test_secp384r1_enabled_by_default_except_mainnet() {
    // The flag is not overridden, so the protocol config for the chain decides. The
    // cluster runs at the highest protocol version on Chain::Unknown, as devnet does,
    // where version 147 turns the flag on. Version 148 turns it on for testnet. CI also
    // runs simtests with SUI_PROTOCOL_CONFIG_CHAIN_OVERRIDE=mainnet. That makes the chain
    // Mainnet, which cannot be overridden back to Unknown, and there the flag must be off.
    let test_cluster = TestClusterBuilder::new().build().await;
    let (chain, version, enabled) = test_cluster.fullnode_handle.sui_node.with(|node| {
        let epoch_store = node.state().epoch_store_for_testing();
        let config = epoch_store.protocol_config();
        (
            epoch_store.get_chain(),
            config.version,
            config.secp384r1_auth(),
        )
    });
    assert_eq!(version, ProtocolVersion::MAX);
    assert_eq!(enabled, chain != Chain::Mainnet, "chain {chain:?}");

    let scalar = Hex::decode(VECTOR_PRIVATE_KEY).unwrap();
    let kp = SuiKeyPair::from_bytes(&[&[SignatureScheme::Secp384r1.flag()][..], &scalar].concat())
        .unwrap();
    assert_eq!(
        SuiAddress::from(&kp.public()),
        VECTOR_ADDRESS.parse::<SuiAddress>().unwrap()
    );

    let tx_data = funded_transfer(&test_cluster, &kp).await;
    if enabled {
        let (effects, _) = test_cluster
            .execute_transaction_return_raw_effects(sign(tx_data, &kp))
            .await
            .unwrap();
        assert!(effects.status().is_ok(), "{:?}", effects.status());
    } else {
        let err = execute_tx(sign(tx_data, &kp), &test_cluster)
            .await
            .unwrap_err();
        assert!(
            is_unsupported(
                err.as_inner(),
                "secp384r1 signatures are not enabled on this network"
            ),
            "{err:?}"
        );
    }
}

#[sim_test]
async fn test_secp384r1_feature_deny() {
    // With the flag pinned off, the transaction is refused as Unsupported
    // before signature verification runs.
    let _guard = disable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let kp = secp384r1_keypair();
    let tx_data = funded_transfer(&test_cluster, &kp).await;
    let err = execute_tx(sign(tx_data, &kp), &test_cluster)
        .await
        .unwrap_err();
    assert!(
        is_unsupported(
            err.as_inner(),
            "secp384r1 signatures are not enabled on this network"
        ),
        "{err:?}"
    );
}

#[sim_test]
async fn test_secp384r1_feature_deny_via_fullnode() {
    let _guard = disable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let kp = secp384r1_keypair();
    let tx_data = funded_transfer(&test_cluster, &kp).await;
    let tx = sign(tx_data, &kp);

    // The fullnode's transaction orchestrator verifies signatures before it
    // submits anything, and its verifier refuses the scheme.
    let orchestrator = test_cluster
        .fullnode_handle
        .sui_node
        .with(|node| node.transaction_orchestrator().unwrap());
    let err = orchestrator
        .execute_transaction_block(
            ExecuteTransactionRequestV3::new_v2(tx),
            ExecuteTransactionRequestType::WaitForEffectsCert,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("secp384r1 signatures not supported"),
        "{err:?}"
    );
}

#[sim_test]
async fn test_secp384r1_wrong_signer_fails() {
    let _guard = enable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let kp = secp384r1_keypair();
    let other = secp384r1_keypair();
    let tx_data = funded_transfer(&test_cluster, &kp).await;
    // A different secp384r1 key than the sender's signs. The transaction passes the feature
    // gate and fails signature verification.
    let err = execute_tx(sign(tx_data, &other), &test_cluster)
        .await
        .unwrap_err();
    assert!(
        matches!(err.as_inner(), SuiErrorKind::SignerSignatureAbsent { .. }),
        "must fail verification, not the feature gate: {err:?}"
    );
}

#[sim_test]
async fn test_secp384r1_tampered_signature_fails() {
    let _guard = enable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let kp = secp384r1_keypair();
    let tx_data = funded_transfer(&test_cluster, &kp).await;
    let intent_msg = IntentMessage::new(Intent::sui_transaction(), tx_data);
    let sig = Signature::new_secure(&intent_msg, &kp);

    // Flip the last byte of s. The envelope still parses (flag, length and pk
    // intact, s nonzero and below n), so the failure is verification proper.
    let mut bytes = sig.as_ref().to_vec();
    bytes[96] ^= 0x01;
    let tampered = GenericSignature::from_bytes(&bytes).unwrap();
    let tx = Transaction::from_generic_sig_data(intent_msg.value, vec![tampered]);
    let err = execute_tx(tx, &test_cluster).await.unwrap_err();
    assert!(
        matches!(
            err.as_inner(),
            SuiErrorKind::InvalidSignature { error } if error.contains("Fail to verify user sig")
        ),
        "must fail verification, not the feature gate: {err:?}"
    );
}

/// A funded committee of one Ed25519 and one secp384r1 member (weight 1 each)
/// and a transfer from it, ready to be signed by any subset of the members.
struct HybridCommittee {
    ed_kp: SuiKeyPair,
    p384_kp: SuiKeyPair,
    multisig_pk: MultiSigPublicKey,
    legacy_pk: MultiSigPublicKeyLegacy,
    intent_msg: IntentMessage<TransactionData>,
}

impl HybridCommittee {
    async fn funded(test_cluster: &TestCluster, threshold: u16) -> Self {
        let ed_kp = SuiKeyPair::Ed25519(get_key_pair().1);
        let p384_kp = secp384r1_keypair();
        let pks = vec![ed_kp.public(), p384_kp.public()];
        let multisig_pk = MultiSigPublicKey::new(pks.clone(), vec![1, 1], threshold).unwrap();
        let legacy_pk = MultiSigPublicKeyLegacy::new(pks, vec![1, 1], threshold).unwrap();
        let sender = SuiAddress::from(&multisig_pk);

        let rgp = test_cluster.get_reference_gas_price().await;
        let gas = test_cluster
            .fund_address_and_return_gas(rgp, Some(20000000000), sender)
            .await;
        let tx_data = TestTransactionBuilder::new(sender, gas, rgp)
            .transfer_sui(None, SuiAddress::ZERO)
            .build();
        Self {
            ed_kp,
            p384_kp,
            multisig_pk,
            legacy_pk,
            intent_msg: IntentMessage::new(Intent::sui_transaction(), tx_data),
        }
    }

    /// The transfer signed by `signers`, in the upgraded and the legacy multisig format.
    fn signed_by(&self, signers: &[&SuiKeyPair]) -> [Transaction; 2] {
        let sigs: Vec<GenericSignature> = signers
            .iter()
            .map(|kp| Signature::new_secure(&self.intent_msg, *kp).into())
            .collect();
        [
            GenericSignature::MultiSig(
                MultiSig::combine(sigs.clone(), self.multisig_pk.clone()).unwrap(),
            ),
            GenericSignature::MultiSigLegacy(
                MultiSigLegacy::combine(sigs, self.legacy_pk.clone()).unwrap(),
            ),
        ]
        .map(|generic| {
            Transaction::from_generic_sig_data(self.intent_msg.value.clone(), vec![generic])
        })
    }
}

#[sim_test]
async fn test_secp384r1_multisig_member_denied() {
    // Flag off: a committee with a secp384r1 member is refused before
    // verification, in either format and whichever member signs.
    let _guard = disable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let committee = HybridCommittee::funded(&test_cluster, 1).await;
    for signer in [&committee.p384_kp, &committee.ed_kp] {
        for tx in committee.signed_by(&[signer]) {
            let err = execute_tx(tx, &test_cluster).await.unwrap_err();
            assert!(
                is_unsupported(
                    err.as_inner(),
                    "secp384r1 multisig members are not enabled on this network"
                ),
                "{err:?}"
            );
        }
    }
}

#[sim_test]
async fn test_secp384r1_multisig_hybrid_executes() {
    let _guard = enable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;

    // Threshold 2 of two weight-1 members: both the Ed25519 and the secp384r1
    // signatures are required.
    let committee = HybridCommittee::funded(&test_cluster, 2).await;
    let [upgraded, _legacy] = committee.signed_by(&[&committee.ed_kp, &committee.p384_kp]);
    let (effects, _) = test_cluster
        .execute_transaction_return_raw_effects(upgraded)
        .await
        .unwrap();
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}

#[sim_test]
async fn test_secp384r1_legacy_multisig_rejected() {
    // With the flag on, the legacy format still refuses a committee with a
    // secp384r1 member. The upgraded format with the same signer executes.
    let _guard = enable_secp384r1();
    let test_cluster = TestClusterBuilder::new().build().await;
    let committee = HybridCommittee::funded(&test_cluster, 1).await;
    let [upgraded, legacy] = committee.signed_by(&[&committee.p384_kp]);

    let err = execute_tx(legacy, &test_cluster).await.unwrap_err();
    assert!(
        is_unsupported(err.as_inner(), "legacy multisig format"),
        "{err:?}"
    );

    let (effects, _) = test_cluster
        .execute_transaction_return_raw_effects(upgraded)
        .await
        .unwrap();
    assert!(effects.status().is_ok(), "{:?}", effects.status());
}
