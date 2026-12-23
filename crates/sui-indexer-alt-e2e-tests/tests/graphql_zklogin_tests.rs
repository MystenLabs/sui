// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use anyhow::Context as _;
use anyhow::bail;
use fastcrypto::encoding::Base64;
use fastcrypto::encoding::Encoding;
use insta::assert_debug_snapshot;
use prometheus::Registry;
use serde::Deserialize;
use serde_json::json;
use shared_crypto::intent::Intent;
use shared_crypto::intent::IntentMessage;
use shared_crypto::intent::PersonalMessage;
use sui_indexer_alt_framework::ingestion::ClientArgs;
use sui_indexer_alt_framework::ingestion::ingestion_client::IngestionClientArgs;
use sui_indexer_alt_graphql::config::RpcConfig as GraphQlConfig;
use sui_indexer_alt_graphql::config::ZkLoginConfig;
use sui_indexer_alt_graphql::config::ZkLoginEnv;
use sui_protocol_config::ProtocolConfig;
use sui_swarm_config::genesis_config::AccountConfig;
use sui_test_transaction_builder::TestTransactionBuilder;
use sui_types::base_types::SuiAddress;
use sui_types::crypto::Signature;
use sui_types::object::Object;
use sui_types::signature::GenericSignature;
use sui_types::utils::TestZkLoginGuardian;
use sui_types::utils::guardian_test_objects;
use sui_types::utils::load_test_vectors;
use sui_types::zk_login_authenticator::ZkLoginAuthenticator;
use tempfile::TempDir;
use test_cluster::TestCluster;
use test_cluster::TestClusterBuilder;
use tokio::time::interval;

use sui_indexer_alt_e2e_tests::OffchainCluster;
use sui_indexer_alt_e2e_tests::OffchainClusterConfig;

const QUERY: &str = r#"
query ($bytes: Base64!, $signature: Base64!, $scope: ZkLoginIntentScope!, $author: SuiAddress!) {
    verifyZkLoginSignature(bytes: $bytes, signature: $signature, intentScope: $scope, author: $author) {
        success
    }
}
"#;

struct FullCluster {
    /// Validator and fullnodes
    onchain: TestCluster,

    /// Indexers and RPCs
    offchain: OffchainCluster,

    #[allow(unused)]
    temp_dir: TempDir,
}

#[derive(Deserialize, Eq, PartialEq, Debug)]
struct ZkLoginResult {
    success: bool,
}

impl FullCluster {
    async fn new() -> anyhow::Result<Self> {
        Self::with_objects(vec![]).await
    }

    async fn with_objects(objects: Vec<Object>) -> anyhow::Result<Self> {
        let temp_dir = TempDir::new()?;
        let ingestion_dir = temp_dir.path().to_path_buf();

        let onchain = TestClusterBuilder::new()
            .with_num_validators(1)
            .with_objects(objects)
            .with_data_ingestion_dir(ingestion_dir.clone())
            .with_epoch_duration_ms(300_000) // 5 minutes
            .with_accounts(vec![
                AccountConfig {
                    address: None,
                    gas_amounts: vec![1_000_000_000_000; 2],
                };
                4
            ])
            .build()
            .await;

        let offchain = OffchainCluster::new(
            ClientArgs {
                ingestion: IngestionClientArgs {
                    local_ingestion_path: Some(ingestion_dir),
                    ..Default::default()
                },
                ..Default::default()
            },
            OffchainClusterConfig {
                graphql_config: GraphQlConfig {
                    zklogin: ZkLoginConfig {
                        env: ZkLoginEnv::Test,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            &Registry::new(),
        )
        .await?;

        // Trigger an epoch change and wait until GraphQL sees Epoch 1
        onchain.trigger_reconfiguration().await;
        onchain.wait_for_authenticator_state_update().await;
        tokio::time::timeout(Duration::from_secs(30), async {
            let mut interval = interval(Duration::from_millis(200));
            loop {
                interval.tick().await;
                if matches!(offchain.latest_graphql_epoch().await, Ok(1)) {
                    break;
                }
            }
        })
        .await
        .unwrap();

        Ok(Self {
            onchain,
            offchain,
            temp_dir,
        })
    }

    async fn verify_zklogin(
        &self,
        bytes: Vec<u8>,
        signature: Vec<u8>,
        scope: &str,
        author: SuiAddress,
    ) -> anyhow::Result<ZkLoginResult> {
        let client = reqwest::Client::new();
        let url = self.offchain.graphql_url();

        let variables = json!({
            "bytes": Base64::encode(bytes),
            "signature": Base64::encode(signature),
            "scope": scope,
            "author": author.to_string(),
        });

        let response: serde_json::Value = client
            .post(url.as_str())
            .json(&json!({
                "query": QUERY,
                "variables": variables
            }))
            .send()
            .await?
            .json()
            .await?;

        if let Some(errors) = response.get("errors").and_then(|es| es.as_array()) {
            let errors: Vec<_> = errors
                .iter()
                .map(|e| e.get("message").unwrap().as_str().unwrap().to_owned())
                .collect();

            bail!(serde_json::to_string(&errors).unwrap());
        }

        let result = response
            .pointer("/data/verifyZkLoginSignature")
            .with_context(|| format!("missing data.verifyZkLoginSignature in {response:#?}"))?;

        serde_json::from_value(result.clone()).context("failed to deserialize result")
    }
}

#[tokio::test]
async fn test_verify_transaction() {
    let cluster = FullCluster::new().await.unwrap();

    let (kp, pk, inputs) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];

    let addr = pk.into();
    let rgp = cluster.onchain.get_reference_gas_price().await;
    let gas = cluster
        .onchain
        .fund_address_and_return_gas(rgp, Some(1000000), addr)
        .await;

    let tx = TestTransactionBuilder::new(addr, gas, rgp)
        .transfer_sui(None, SuiAddress::ZERO)
        .build();

    let message = IntentMessage::new(Intent::sui_transaction(), tx.clone());
    let signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&message, kp),
    ));

    let result = cluster
        .verify_zklogin(
            bcs::to_bytes(&tx).unwrap(),
            signature.as_ref().to_owned(),
            "TRANSACTION_DATA",
            addr,
        )
        .await
        .unwrap();

    assert_eq!(result, ZkLoginResult { success: true });
}

#[tokio::test]
async fn test_verify_personal_message() {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_zklogin_v2_auth_for_testing(false);
        config
    });
    let cluster = FullCluster::new().await.unwrap();

    assert!(
        !cluster
            .onchain
            .fullnode_handle
            .sui_node
            .state()
            .epoch_store_for_testing()
            .protocol_config()
            .zklogin_v2_auth()
    );

    // These fixtures contain v1 proofs. RPC verification should remain independent of
    // the V2 feature flag.
    let (kp, pk, inputs) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];
    let author: SuiAddress = pk.into();
    let personal = b"Verify a v1 proof with V2 disabled".to_vec();
    let message = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage {
            message: personal.clone(),
        },
    );
    let signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&message, kp),
    ));

    let response = verify_personal_message(&cluster, &personal, &signature, author).await;
    assert_eq!(
        response,
        json!({
            "data": {
                "verifySignature": { "success": true },
                "verifyZkLoginSignature": { "success": true },
            },
        }),
    );
}

#[tokio::test]
async fn test_guardian_registry_errors() {
    let guardian = TestZkLoginGuardian::new(7);
    let personal = PersonalMessage {
        message: b"guardian".to_vec(),
    };
    let signature =
        guardian.sign_intent(&IntentMessage::new(Intent::personal_message(), &personal));
    let author = SuiAddress::from(&guardian.user_pk);
    let [wrapper, _] = guardian_test_objects(&guardian.snapshot().active_enclave_public_keys, 1);

    // A missing registry is a verification failure. A missing field on an existing
    // registry means the indexed state is incomplete.
    for (objects, code) in [
        (vec![], "BAD_USER_INPUT"),
        (vec![wrapper], "INTERNAL_SERVER_ERROR"),
    ] {
        let cluster = FullCluster::with_objects(objects).await.unwrap();
        let response =
            verify_personal_message(&cluster, &personal.message, &signature, author).await;
        let errors = response["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 2, "{response}");
        for field in ["verifySignature", "verifyZkLoginSignature"] {
            let error = errors.iter().find(|e| e["path"][0] == field).unwrap();
            assert_eq!(error["extensions"]["code"], code, "{response}");
            if code == "BAD_USER_INPUT" {
                assert_eq!(
                    error["message"],
                    "Verification failed: missing guardian registry"
                );
            }
        }
    }
}

async fn verify_personal_message(
    cluster: &FullCluster,
    personal: &[u8],
    signature: &GenericSignature,
    author: SuiAddress,
) -> serde_json::Value {
    reqwest::Client::new()
        .post(cluster.offchain.graphql_url().as_str())
        .json(&json!({
            "query": r#"
                query ($message: Base64!, $signature: Base64!, $author: SuiAddress!) {
                    verifySignature(
                        message: $message, signature: $signature,
                        intentScope: PERSONAL_MESSAGE, author: $author,
                    ) { success }
                    verifyZkLoginSignature(
                        bytes: $message, signature: $signature,
                        intentScope: PERSONAL_MESSAGE, author: $author,
                    ) { success }
                }
            "#,
            "variables": {
                "message": Base64::encode(personal),
                "signature": Base64::encode(signature.as_ref()),
                "author": author.to_string(),
            },
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn test_verify_zklogin_payload_bypasses_query_limit() {
    let cluster = FullCluster::new().await.unwrap();

    let (kp, pk, inputs) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];

    let addr = pk.into();
    let payload_size = GraphQlConfig::default().limits.max_query_payload_size as usize;
    let bytes = vec![0u8; payload_size + 64];

    let message = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage {
            message: bytes.clone(),
        },
    );
    let signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&message, kp),
    ));

    let result = cluster
        .verify_zklogin(
            bytes,
            signature.as_ref().to_owned(),
            "PERSONAL_MESSAGE",
            addr,
        )
        .await
        .unwrap();

    assert_eq!(result, ZkLoginResult { success: true });
}

#[tokio::test]
async fn test_verify_invalid_scope() {
    let cluster = FullCluster::new().await.unwrap();

    let (kp, pk, inputs) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];

    let addr = pk.into();
    let personal = b"Hello, World!".to_vec();

    let message = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage {
            message: personal.clone(),
        },
    );

    let signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&message, kp),
    ));

    let result = cluster
        .verify_zklogin(
            personal,
            signature.as_ref().to_owned(),
            "TRANSACTION_DATA",
            addr,
        )
        .await
        .unwrap_err();

    assert_debug_snapshot!(result, @r###""[\"Failed to deserialize TransactionData from bytes\"]""###);
}

#[tokio::test]
async fn test_verify_invalid_transaction() {
    let cluster = FullCluster::new().await.unwrap();

    let (kp, pk, inputs) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];

    let addr = pk.into();
    // Create bytes that are not valid TransactionData
    let invalid_tx_bytes = b"not a valid transaction".to_vec();

    // Create a signature for a real transaction (but we'll send invalid bytes)
    let rgp = cluster.onchain.get_reference_gas_price().await;
    let gas = cluster
        .onchain
        .fund_address_and_return_gas(rgp, Some(1000000), addr)
        .await;

    let tx = TestTransactionBuilder::new(addr, gas, rgp)
        .transfer_sui(None, SuiAddress::ZERO)
        .build();

    let message = IntentMessage::new(Intent::sui_transaction(), tx);
    let signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&message, kp),
    ));

    let result = cluster
        .verify_zklogin(
            invalid_tx_bytes,
            signature.as_ref().to_owned(),
            "TRANSACTION_DATA",
            addr,
        )
        .await
        .unwrap_err();

    assert_debug_snapshot!(result, @r###""[\"Failed to deserialize TransactionData from bytes\"]""###);
}

#[tokio::test]
async fn test_verify_wrong_address() {
    let cluster = FullCluster::new().await.unwrap();

    let (kp, pk, inputs) =
        &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];

    let _addr: SuiAddress = pk.into();
    let personal = b"Hello, World!".to_vec();

    let message = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage {
            message: personal.clone(),
        },
    );

    let signature = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
        inputs.clone(),
        2,
        Signature::new_secure(&message, kp),
    ));

    let result = cluster
        .verify_zklogin(
            personal,
            signature.as_ref().to_owned(),
            "PERSONAL_MESSAGE",
            SuiAddress::ZERO, // Wrong address
        )
        .await
        .unwrap_err();

    assert_debug_snapshot!(result, @r###""[\"Verification failed: Invalid address\"]""###);
}

#[tokio::test]
async fn test_verify_invalid_signature() {
    let cluster = FullCluster::new().await.unwrap();

    let (_, pk, _) = &load_test_vectors("../sui-types/src/unit_tests/zklogin_test_vectors.json")[1];

    let addr: SuiAddress = pk.into();
    let personal = b"Hello, World!".to_vec();

    // Create invalid signature bytes
    let invalid_signature = vec![0xFF; 100];

    let result = cluster
        .verify_zklogin(personal, invalid_signature, "PERSONAL_MESSAGE", addr)
        .await
        .unwrap_err();

    assert_debug_snapshot!(result, @r###""[\"Cannot parse signature\"]""###);
}

#[tokio::test]
async fn test_verify_not_zklogin_signature() {
    let cluster = FullCluster::new().await.unwrap();

    // Create a regular Ed25519 keypair
    use fastcrypto::ed25519::Ed25519KeyPair;
    use fastcrypto::traits::KeyPair;
    use rand::SeedableRng;
    use sui_types::crypto::SuiKeyPair;

    let keypair = SuiKeyPair::Ed25519(Ed25519KeyPair::generate(
        &mut rand::rngs::StdRng::from_seed([1; 32]),
    ));
    let addr = SuiAddress::from(&keypair.public());

    let personal = b"Hello, World!".to_vec();

    let message = IntentMessage::new(
        Intent::personal_message(),
        PersonalMessage {
            message: personal.clone(),
        },
    );

    // Sign with regular Ed25519 signature
    let signature = GenericSignature::Signature(Signature::new_secure(&message, &keypair));

    let result = cluster
        .verify_zklogin(
            personal,
            signature.as_ref().to_owned(),
            "PERSONAL_MESSAGE",
            addr,
        )
        .await
        .unwrap_err();

    assert_debug_snapshot!(result, @r###""[\"Not a zkLogin signature\"]""###);
}
