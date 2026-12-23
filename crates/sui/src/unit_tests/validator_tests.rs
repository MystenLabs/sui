// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::sui_commands::SuiCommand;
use crate::validator_commands::{
    MetadataUpdate, SuiValidatorCommand, SuiValidatorCommandResponse, TxProcessingArgs,
    check_pq_worker_key_features, get_validator_summary,
};
use anyhow::Ok;
use clap::Parser;
use consensus_config::PqProtocolPublicKey;
use fastcrypto::encoding::{Base64, Encoding};
use fastcrypto::hash::{Blake2b256, HashFunction};
use fastcrypto::traits::{KeyPair, ToFromBytes};
use shared_crypto::intent::{Intent, IntentMessage};
use std::path::Path;
use sui_config::node::{SeedWithPath, WorkerKeyPair};
use sui_keys::keypair_file::{write_authority_keypair_to_file, write_keypair_to_file};
use sui_keys::keystore::AccountKeystore;
use sui_protocol_config::ProtocolConfig;
use sui_rpc::proto::sui::rpc::v2 as proto;
use sui_sdk::wallet_context::WalletContext;
use sui_types::crypto::{NetworkKeyPair, SuiKeyPair, get_key_pair};
use sui_types::effects::TransactionEffectsAPI;
use sui_types::sui_system_state::SuiSystemState;
use sui_types::sui_system_state::validator_pq_pubkey::{
    ValidatorPqPubkeyRole, ValidatorPqPublicKey, get_validator_next_epoch_pq_public_key,
};
use sui_types::transaction::TransactionData;
use sui_types::{base_types::SuiAddress, crypto::Signature, transaction::Transaction};
use test_cluster::{TestCluster, TestClusterBuilder};

#[tokio::test]
async fn test_print_raw_rgp_txn() -> Result<(), anyhow::Error> {
    let test_cluster = TestClusterBuilder::new().build().await;
    let keypair: &SuiKeyPair = test_cluster
        .swarm
        .config()
        .validator_configs
        .first()
        .unwrap()
        .account_key_pair
        .keypair();
    let validator_address: SuiAddress = SuiAddress::from(&keypair.public());
    let mut context = test_cluster.wallet;
    let sui_client = context.grpc_client()?;
    let (_, summary) = get_validator_summary(&sui_client, validator_address)
        .await?
        .unwrap();
    let operation_cap_id = summary.operation_cap_id().parse()?;

    // Execute the command and get the serialized transaction data.
    let response = SuiValidatorCommand::DisplayGasPriceUpdateRawTxn {
        sender_address: validator_address,
        new_gas_price: 42,
        operation_cap_id,
        gas_budget: None,
    }
    .execute(&mut context)
    .await?;
    let SuiValidatorCommandResponse::DisplayGasPriceUpdateRawTxn {
        data,
        serialized_data,
    } = response
    else {
        panic!("Expected DisplayGasPriceUpdateRawTxn");
    };

    // Construct the signed transaction and execute it.
    let deserialized_data =
        bcs::from_bytes::<TransactionData>(&Base64::decode(&serialized_data).unwrap())?;
    let signature = Signature::new_secure(
        &IntentMessage::new(Intent::sui_transaction(), deserialized_data),
        keypair,
    );
    let txn = Transaction::from_data(data, vec![signature]);
    context.execute_transaction_must_succeed(txn).await;
    let (_, summary) = get_validator_summary(&sui_client, validator_address)
        .await?
        .unwrap();

    // Check that the gas price is updated correctly.
    assert_eq!(summary.next_epoch_gas_price(), 42);
    Ok(())
}

/// Starts a cluster and makes the account of validator 0 the active address of the wallet.
/// Returns the cluster, the address of validator 0, and a directory whose file `worker.key`
/// holds the Ed25519 worker key of validator 0.
async fn cluster_with_validator_wallet() -> (TestCluster, SuiAddress, tempfile::TempDir) {
    let mut test_cluster = TestClusterBuilder::new().build().await;
    let validator_config = &test_cluster.swarm.config().validator_configs[0];
    let account_key = validator_config.account_key_pair.keypair().copy();
    let validator_address = SuiAddress::from(&account_key.public());
    let dir = tempfile::tempdir().unwrap();
    write_keypair_to_file(
        &SuiKeyPair::Ed25519(validator_config.worker_key_pair().copy()),
        dir.path().join("worker.key"),
    )
    .unwrap();
    let wallet = &mut test_cluster.wallet;
    wallet
        .config
        .keystore
        .import(None, account_key)
        .await
        .unwrap();
    wallet.config.active_address = Some(validator_address);
    (test_cluster, validator_address, dir)
}

async fn make_pq_worker_key(
    context: &mut WalletContext,
    worker_key_path: &Path,
    output_path: &Path,
) -> anyhow::Result<SuiValidatorCommandResponse> {
    SuiValidatorCommand::MakePqWorkerKey {
        worker_key_path: worker_key_path.to_path_buf(),
        output_path: output_path.to_path_buf(),
    }
    .execute(context)
    .await
}

async fn register_pq_worker_key(
    context: &mut WalletContext,
    file: &Path,
) -> anyhow::Result<SuiValidatorCommandResponse> {
    SuiValidatorCommand::UpdateMetadata {
        metadata: MetadataUpdate::PqWorkerPubKey {
            file: file.to_path_buf(),
        },
        tx_args: TxProcessingArgs::default(),
    }
    .execute(context)
    .await
}

fn read_staged_pq_key(
    test_cluster: &TestCluster,
    address: SuiAddress,
    role: ValidatorPqPubkeyRole,
) -> Option<ValidatorPqPublicKey> {
    test_cluster.fullnode_handle.sui_node.with(|node| {
        let validators = match node
            .state()
            .get_sui_system_state_object_for_testing()
            .unwrap()
        {
            SuiSystemState::V1(system_state) => system_state.validators,
            SuiSystemState::V2(system_state) => system_state.validators,
            #[cfg(msim)]
            _ => panic!("unexpected system state version"),
        };
        let validator = validators
            .active_validators
            .iter()
            .find(|validator| validator.metadata.sui_address == address)
            .unwrap();
        let state = node.state();
        get_validator_next_epoch_pq_public_key(
            state.get_object_store().as_ref(),
            &validator.metadata,
            role,
        )
        .unwrap()
    })
}

// A validator makes an Ed25519 + FN-DSA-512 worker key from its worker key file and registers
// it for the next epoch.
#[tokio::test]
async fn test_make_and_register_pq_worker_key() -> Result<(), anyhow::Error> {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        config.set_consensus_pq_block_signatures_for_testing(true);
        config
    });
    let (mut test_cluster, validator_address, dir) = cluster_with_validator_wallet().await;
    let worker_key_path = dir.path().join("worker.key");
    let pq_worker_key_path = dir.path().join("worker-pq.key");
    let context = &mut test_cluster.wallet;

    let response = make_pq_worker_key(context, &worker_key_path, &pq_worker_key_path).await?;
    let printed = response.to_string();
    let WorkerKeyPair::Ed25519FnDsa512(pq_worker_key) =
        WorkerKeyPair::read_from_file(&pq_worker_key_path)?
    else {
        panic!("expected an Ed25519 + FN-DSA-512 key");
    };
    let WorkerKeyPair::Ed25519(worker_key) = WorkerKeyPair::read_from_file(&worker_key_path)?
    else {
        panic!("expected an Ed25519 key");
    };
    assert_eq!(pq_worker_key.ed25519().public(), worker_key.public());
    let SuiValidatorCommandResponse::MakePqWorkerKey {
        worker_public_key,
        fndsa512_public_key_digest,
        ..
    } = response
    else {
        panic!("expected MakePqWorkerKey");
    };
    assert_eq!(
        worker_public_key,
        Base64::encode(worker_key.public().as_bytes())
    );
    // The digest is the one by which the node log names the key.
    assert_eq!(
        format!(
            "{:?}",
            PqProtocolPublicKey::new(pq_worker_key.fndsa512().public().clone())
        ),
        format!("PqProtocolPublicKey(blake2b256 {fndsa512_public_key_digest})")
    );
    // The printed line names each key in its own sentence.
    assert!(
        printed.contains(&format!("Its Ed25519 public key is {worker_public_key}.")),
        "{printed}"
    );
    assert!(
        printed.contains(&format!(
            "The node log names its FN-DSA-512 key {:?}.",
            PqProtocolPublicKey::new(pq_worker_key.fndsa512().public().clone())
        )),
        "{printed}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&pq_worker_key_path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // The command does not overwrite a file.
    let err = make_pq_worker_key(context, &worker_key_path, &pq_worker_key_path)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Cannot create"), "{err:#}");

    // From an Ed25519 + FN-DSA-512 key, the command keeps the Ed25519 key and makes a new
    // FN-DSA-512 key.
    let replacement_path = dir.path().join("worker-pq-2.key");
    make_pq_worker_key(context, &pq_worker_key_path, &replacement_path).await?;
    let WorkerKeyPair::Ed25519FnDsa512(replacement) =
        WorkerKeyPair::read_from_file(&replacement_path)?
    else {
        panic!("expected an Ed25519 + FN-DSA-512 key");
    };
    assert_eq!(replacement.ed25519().public(), worker_key.public());
    assert_ne!(replacement.public(), pq_worker_key.public());

    // Registration needs an Ed25519 + FN-DSA-512 key whose Ed25519 half is the worker key.
    let err = register_pq_worker_key(context, &worker_key_path)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("holds an Ed25519 key"), "{err:#}");
    let other_key_path = dir.path().join("other.key");
    let other_pq_key_path = dir.path().join("other-pq.key");
    write_keypair_to_file(
        &SuiKeyPair::Ed25519(NetworkKeyPair::generate(&mut rand::thread_rng())),
        &other_key_path,
    )?;
    make_pq_worker_key(context, &other_key_path, &other_pq_key_path).await?;
    let err = register_pq_worker_key(context, &other_pq_key_path)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("is not the worker key"), "{err:#}");
    // The sender must be an active validator.
    let other_address = context
        .config
        .keystore
        .addresses()
        .into_iter()
        .find(|address| *address != validator_address)
        .unwrap();
    context.config.active_address = Some(other_address);
    let err = register_pq_worker_key(context, &pq_worker_key_path)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("is not an active validator"),
        "{err:#}"
    );
    context.config.active_address = Some(validator_address);
    assert_eq!(
        read_staged_pq_key(
            &test_cluster,
            validator_address,
            ValidatorPqPubkeyRole::Worker
        ),
        None
    );

    let context = &mut test_cluster.wallet;
    let response = register_pq_worker_key(context, &pq_worker_key_path).await?;
    let SuiValidatorCommandResponse::UpdateMetadata {
        response: Some(response),
        ..
    } = response
    else {
        panic!("expected an executed UpdateMetadata transaction");
    };
    assert!(
        response.effects.status().is_ok(),
        "{:?}",
        response.effects.status()
    );
    assert_eq!(
        read_staged_pq_key(
            &test_cluster,
            validator_address,
            ValidatorPqPubkeyRole::Worker
        ),
        Some(pq_worker_key.public())
    );

    // While the validator has another worker key staged, the command refuses a key made from
    // the current worker key.
    let context = &mut test_cluster.wallet;
    let response = SuiValidatorCommand::UpdateMetadata {
        metadata: MetadataUpdate::WorkerPubKey {
            file: other_key_path,
        },
        tx_args: TxProcessingArgs::default(),
    }
    .execute(context)
    .await?;
    let SuiValidatorCommandResponse::UpdateMetadata {
        response: Some(response),
        ..
    } = response
    else {
        panic!("expected an executed UpdateMetadata transaction");
    };
    assert!(
        response.effects.status().is_ok(),
        "{:?}",
        response.effects.status()
    );
    let err = register_pq_worker_key(context, &pq_worker_key_path)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("another worker key staged"),
        "{err:#}"
    );
    // A key made from the staged worker key is refused with its own reason.
    let err = register_pq_worker_key(context, &other_pq_key_path)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Register the file after that key takes effect"),
        "{err:#}"
    );
    Ok(())
}

async fn make_pq_network_key(
    context: &mut WalletContext,
    output_path: &Path,
) -> anyhow::Result<SuiValidatorCommandResponse> {
    let path = output_path.to_str().unwrap();
    SuiValidatorCommand::try_parse_from(["validator", "make-pq-network-key", path])?
        .execute(context)
        .await
}

async fn register_pq_network_key(
    context: &mut WalletContext,
    file: &Path,
) -> anyhow::Result<SuiValidatorCommandResponse> {
    let path = file.to_str().unwrap();
    let args = ["validator", "update-metadata", "pq-network-pub-key", path];
    SuiValidatorCommand::try_parse_from(args)?
        .execute(context)
        .await
}

// A validator makes an ML-DSA-44 network key and registers it for the next epoch.
#[tokio::test]
async fn test_make_and_register_pq_network_key() -> Result<(), anyhow::Error> {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(true);
        // An ML-DSA-44 key doesn't need this one.
        config.set_consensus_pq_block_signatures_for_testing(false);
        config
    });
    let network = ValidatorPqPubkeyRole::Network;
    let (mut test_cluster, validator_address, dir) = cluster_with_validator_wallet().await;
    let key_path = dir.path().join("network-pq.key");
    let context = &mut test_cluster.wallet;

    let response = make_pq_network_key(context, &key_path).await?;
    let SuiValidatorCommandResponse::MakePqNetworkKey {
        public_key_digest, ..
    } = response
    else {
        panic!("expected a MakePqNetworkKey response");
    };
    let seed = SeedWithPath::read_from_file(&key_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    // The command does not overwrite a file, and makes a new key each time.
    let err = make_pq_network_key(context, &key_path).await.unwrap_err();
    assert!(err.to_string().contains("Cannot create"), "{err:#}");
    assert_eq!(SeedWithPath::read_from_file(&key_path)?, seed);
    let other_key_path = dir.path().join("network-pq-2.key");
    make_pq_network_key(context, &other_key_path).await?;
    assert_ne!(SeedWithPath::read_from_file(&other_key_path)?, seed);

    // Another key file of the validator is refused.
    let protocol_key_path = dir.path().join("protocol.key");
    let validator_config = &test_cluster.swarm.config().validator_configs[0];
    write_authority_keypair_to_file(validator_config.protocol_key_pair(), &protocol_key_path)?;
    for path in [&protocol_key_path, &dir.path().join("worker.key")] {
        let err = register_pq_network_key(context, path).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("not an ML-DSA-44 key"),
            "{err:#}"
        );
    }
    // The sender must be a validator.
    let other_address = context
        .config
        .keystore
        .addresses()
        .into_iter()
        .find(|address| *address != validator_address)
        .unwrap();
    context.config.active_address = Some(other_address);
    let err = register_pq_network_key(context, &key_path)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("is not an active validator"),
        "{err:#}"
    );
    context.config.active_address = Some(validator_address);
    assert_eq!(
        read_staged_pq_key(&test_cluster, validator_address, network),
        None
    );

    let response = register_pq_network_key(&mut test_cluster.wallet, &key_path).await?;
    let SuiValidatorCommandResponse::UpdateMetadata {
        response: Some(response),
        ..
    } = response
    else {
        panic!("expected an executed UpdateMetadata transaction");
    };
    assert!(
        response.effects.status().is_ok(),
        "{:?}",
        response.effects.status()
    );
    // The key on chain is the one that a node with this file shows in TLS.
    let sui_tls::AuthPublicKey::MlDsa44(tls_key) =
        sui_tls::AuthPrivateKey::MlDsa44(*seed).public_key();
    let staged = read_staged_pq_key(&test_cluster, validator_address, network).unwrap();
    assert_eq!(staged.to_bytes()[1..], tls_key);
    assert_eq!(
        public_key_digest,
        Base64::encode(Blake2b256::digest(staged.to_bytes()))
    );

    // Once the key is in effect, the command refuses it and takes another one.
    test_cluster.trigger_reconfiguration().await;
    // The command reads the key in effect from the RPC index, which can lag execution.
    test_cluster.wait_for_rpc_index_ready().await;
    let context = &mut test_cluster.wallet;
    let err = register_pq_network_key(context, &key_path)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already in effect"), "{err:#}");
    register_pq_network_key(context, &other_key_path).await?;
    let staged = read_staged_pq_key(&test_cluster, validator_address, network).unwrap();
    let other_seed = SeedWithPath::read_from_file(&other_key_path)?;
    assert_eq!(staged, ValidatorPqPublicKey::from_mldsa44_seed(&other_seed));
    Ok(())
}

// Making a key needs no wallet, so `sui validator` doesn't make one.
#[tokio::test]
async fn test_make_pq_keys_offline() -> Result<(), anyhow::Error> {
    let dir = tempfile::tempdir()?;
    let path = |name| dir.path().join(name).display().to_string();
    let (wallet, worker_key_path) = (path("client.yaml"), path("worker.key"));
    let (network_pq, worker_pq) = (path("network-pq.key"), path("worker-pq.key"));
    let (_, worker_key): (_, NetworkKeyPair) = get_key_pair();
    write_keypair_to_file(&SuiKeyPair::Ed25519(worker_key), &worker_key_path)?;

    for make_key in [
        vec!["make-pq-network-key", &network_pq],
        vec!["make-pq-worker-key", &worker_key_path, &worker_pq],
    ] {
        // With `--yes`, a command that needs a wallet makes one without asking.
        let args = ["sui", "validator", "--client.config", &wallet, "--yes"];
        SuiCommand::try_parse_from(args.into_iter().chain(make_key))?
            .execute()
            .await?;
    }
    assert!(Path::new(&network_pq).exists() && Path::new(&worker_pq).exists());
    assert!(!Path::new(&wallet).exists());
    Ok(())
}

#[tokio::test]
async fn test_register_pq_network_key_needs_validator_pq_pubkeys() -> Result<(), anyhow::Error> {
    let _guard = ProtocolConfig::apply_overrides_for_testing(|_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(false);
        config
    });
    let (mut test_cluster, _, dir) = cluster_with_validator_wallet().await;
    let key_path = dir.path().join("network-pq.key");
    let context = &mut test_cluster.wallet;
    make_pq_network_key(context, &key_path).await?;
    let err = register_pq_network_key(context, &key_path)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("does not accept ML-DSA-44 network keys: the protocol feature validator_pq_pubkeys is off"),
        "{err:#}"
    );
    Ok(())
}

/// Checks that registration refuses with these protocol features and names the one that is off.
async fn assert_registration_needs_protocol_feature(
    validator_pq_pubkeys: bool,
    consensus_pq_block_signatures: bool,
    flag_off: &str,
) -> Result<(), anyhow::Error> {
    let _guard = ProtocolConfig::apply_overrides_for_testing(move |_, mut config| {
        config.set_validator_pq_pubkeys_for_testing(validator_pq_pubkeys);
        config.set_consensus_pq_block_signatures_for_testing(consensus_pq_block_signatures);
        config
    });
    let (mut test_cluster, _, dir) = cluster_with_validator_wallet().await;
    let pq_worker_key_path = dir.path().join("worker-pq.key");
    let context = &mut test_cluster.wallet;
    make_pq_worker_key(context, &dir.path().join("worker.key"), &pq_worker_key_path).await?;
    let err = register_pq_worker_key(context, &pq_worker_key_path)
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains(&format!("the protocol feature {flag_off} is off")),
        "{err:#}"
    );
    Ok(())
}

// The command does not send a registration that the Move native would reject.
#[tokio::test]
async fn test_register_pq_worker_key_needs_consensus_pq_block_signatures()
-> Result<(), anyhow::Error> {
    assert_registration_needs_protocol_feature(true, false, "consensus_pq_block_signatures").await
}

#[tokio::test]
async fn test_register_pq_worker_key_needs_validator_pq_pubkeys() -> Result<(), anyhow::Error> {
    assert_registration_needs_protocol_feature(false, true, "validator_pq_pubkeys").await
}

// The check reads `configs`, and `feature_flags` for a flag that `configs` does not hold.
#[test]
fn test_check_pq_worker_key_features() {
    const FLAGS: [&str; 2] = ["validator_pq_pubkeys", "consensus_pq_block_signatures"];
    let check = |configs: &[(&str, bool)], feature_flags: &[(&str, bool)]| {
        let mut protocol_config = proto::ProtocolConfig::default();
        protocol_config.configs = configs
            .iter()
            .map(|(flag, on)| (flag.to_string(), prost_types::Value::from(*on)))
            .collect();
        protocol_config.feature_flags = feature_flags
            .iter()
            .map(|(flag, on)| (flag.to_string(), *on))
            .collect();
        check_pq_worker_key_features(&protocol_config).map_err(|e| e.to_string())
    };
    let on = FLAGS.map(|flag| (flag, true));
    assert_eq!(check(&on, &[]), std::result::Result::Ok(()));
    assert_eq!(check(&[], &on), std::result::Result::Ok(()));
    // For a flag that `configs` holds, the check ignores `feature_flags`.
    let off = FLAGS.map(|flag| (flag, false));
    let err = check(&[on[0], off[1]], &on).unwrap_err();
    assert!(
        err.contains("consensus_pq_block_signatures is off"),
        "{err}"
    );
    // A flag that neither map holds is off.
    let err = check(&[on[1]], &[]).unwrap_err();
    assert!(err.contains("validator_pq_pubkeys is off"), "{err}");
    let err = check(&[], &[]).unwrap_err();
    assert!(err.contains("returned no protocol config"), "{err}");
}
