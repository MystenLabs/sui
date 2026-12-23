// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result, anyhow, bail};
use move_core_types::ident_str;
use std::{
    collections::{BTreeMap, HashSet},
    fmt::{self, Debug, Display, Formatter, Write},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use sui_config::node::{SeedWithPath, WorkerKeyPair};
use sui_genesis_builder::validator_info::GenesisValidatorInfo;
use sui_types::sui_system_state::validator_pq_pubkey::{
    Ed25519FnDsa512KeyPair, ValidatorPqPubkeyRole, ValidatorPqPublicKey,
    mldsa44_pubkey_with_proof_of_possession,
};
use url::{ParseError, Url};
use zeroize::Zeroizing;

use sui_rpc::proto::sui::rpc::v2 as proto;
use sui_rpc_api::Client;
use sui_rpc_api::client::ExecutedTransaction;
use sui_types::{
    SUI_SYSTEM_PACKAGE_ID,
    base_types::{ObjectID, ObjectRef, SuiAddress},
    crypto::{AuthorityPublicKey, DEFAULT_EPOCH_ID, NetworkPublicKey, Signable},
    effects::TransactionEffectsAPI,
    multiaddr::Multiaddr,
    object::Owner,
    sui_system_state::sui_system_state_inner_v1::{UnverifiedValidatorOperationCapV1, ValidatorV1},
};
use tap::tap::TapOptional;

use crate::fire_drill::get_gas_obj_ref;
use clap::*;
use colored::Colorize;
use fastcrypto::traits::ToFromBytes;
use fastcrypto::{
    encoding::{Base64, Encoding},
    hash::{Blake2b256, HashFunction},
    traits::KeyPair,
};
use rand::{RngCore, rngs::OsRng};
use serde::Serialize;
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use sui_bridge::metrics::BridgeMetrics;
use sui_bridge::sui_client::SuiClient as SuiBridgeClient;
use sui_bridge::sui_transaction_builder::{
    build_committee_register_transaction, build_committee_update_url_transaction,
};
use sui_keys::{
    key_derive::generate_new_key,
    keypair_file::{
        read_authority_keypair_from_file, read_keypair_from_file, read_network_keypair_from_file,
        write_authority_keypair_to_file, write_keypair_to_file,
    },
};
use sui_keys::{keypair_file::read_key, keystore::AccountKeystore};
use sui_sdk::wallet_context::WalletContext;
use sui_types::crypto::{AuthorityKeyPair, NetworkKeyPair, SignatureScheme, SuiKeyPair};
use sui_types::crypto::{
    AuthorityPublicKeyBytes, generate_proof_of_possession, get_authority_key_pair,
};
use sui_types::transaction::{CallArg, ObjectArg, Transaction, TransactionData};

#[path = "unit_tests/validator_tests.rs"]
#[cfg(test)]
mod validator_tests;

const DEFAULT_GAS_BUDGET: u64 = 200_000_000; // 0.2 SUI

/// Arguments related to transaction processing
#[derive(Args, Debug, Default)]
pub struct TxProcessingArgs {
    /// Instead of executing the transaction, serialize the bcs bytes of the unsigned transaction data
    /// (TransactionData) using base64 encoding, and print out the string <TX_BYTES>. The string can
    /// be used to execute transaction with `sui client execute-signed-tx --tx-bytes <TX_BYTES>`.
    #[arg(long)]
    pub serialize_unsigned_transaction: bool,
    /// Gas budget for this transaction
    #[clap(name = "gas-budget", long)]
    pub gas_budget: Option<u64>,
}

#[derive(Parser)]
#[clap(rename_all = "kebab-case")]
pub enum SuiValidatorCommand {
    #[clap(name = "make-validator-info")]
    MakeValidatorInfo {
        name: String,
        description: String,
        image_url: String,
        project_url: String,
        host_name: String,
        gas_price: u64,
    },
    /// Make an Ed25519 + FN-DSA-512 worker key file from the Ed25519 key of the worker key file
    /// `worker-key-path` and a new FN-DSA-512 key. The node must run a release that reads such
    /// files: an older release does not start with one.
    ///
    /// If `worker-key-path` holds an Ed25519 + FN-DSA-512 key, the new file keeps its Ed25519 key
    /// and replaces its FN-DSA-512 key. The command does not overwrite `output-path`. It prints
    /// the digest by which the node log names the FN-DSA-512 key.
    ///
    /// A node that loads the new file as its worker key signs its consensus blocks with the
    /// Ed25519 key alone until the key that `update-metadata pq-worker-pub-key` registers takes
    /// effect, and with both keys from then on. While another Ed25519 + FN-DSA-512 key made from
    /// the current worker key is in effect or registered for the next epoch, a node that loads
    /// the new file stops at consensus start once that other key is in effect. The node then
    /// loads the new file only after the epoch change in which the new key takes effect, as for
    /// a worker key rotation.
    #[clap(name = "make-pq-worker-key")]
    MakePqWorkerKey {
        #[clap(name = "worker-key-path")]
        worker_key_path: PathBuf,
        #[clap(name = "output-path")]
        output_path: PathBuf,
    },
    /// Make an ML-DSA-44 network key file, for `pq-network-key` in the node config. The command
    /// does not overwrite `output-path`. It prints the digest of the public key, which identifies
    /// the key.
    ///
    /// Only the owner of the file can read it. For the node config, install a copy that the user
    /// that runs the node can read: a node that cannot read its key file does not start.
    ///
    /// The network key pair of the node stays in use next to this key. Register the key with
    /// `update-metadata pq-network-pub-key`, which prints the same digest.
    #[clap(name = "make-pq-network-key")]
    MakePqNetworkKey {
        #[clap(name = "output-path")]
        output_path: PathBuf,
    },
    #[clap(name = "become-candidate")]
    BecomeCandidate {
        #[clap(name = "validator-info-path")]
        file: PathBuf,
        #[clap(flatten)]
        tx_args: TxProcessingArgs,
    },
    #[clap(name = "join-committee")]
    JoinCommittee {
        #[clap(flatten)]
        tx_args: TxProcessingArgs,
    },
    #[clap(name = "leave-committee")]
    LeaveCommittee {
        #[clap(flatten)]
        tx_args: TxProcessingArgs,
    },
    #[clap(name = "display-metadata")]
    DisplayMetadata {
        #[clap(name = "validator-address")]
        validator_address: Option<SuiAddress>,
        #[clap(name = "json", long)]
        json: Option<bool>,
    },
    #[clap(name = "update-metadata")]
    UpdateMetadata {
        #[clap(subcommand)]
        metadata: MetadataUpdate,
        #[clap(flatten)]
        tx_args: TxProcessingArgs,
    },
    /// Update gas price that is used to calculate Reference Gas Price
    #[clap(name = "update-gas-price")]
    UpdateGasPrice {
        /// Optional when sender is the validator itself and it holds the Cap object.
        /// Required when sender is not the validator itself.
        /// Validator's OperationCap ID can be found by using the `display-metadata` subcommand.
        #[clap(name = "operation-cap-id", long)]
        operation_cap_id: Option<ObjectID>,
        #[clap(name = "gas-price")]
        gas_price: u64,
        #[clap(flatten)]
        tx_args: TxProcessingArgs,
    },
    /// Report or un-report a validator.
    /// Report or un-report a validator.
    #[clap(name = "report-validator")]
    ReportValidator {
        /// Optional when sender is reporter validator itself and it holds the Cap object.
        /// Required when sender is not the reporter validator itself.
        /// Validator's OperationCap ID can be found by using the `display-metadata` subcommand.
        #[clap(name = "operation-cap-id", long)]
        operation_cap_id: Option<ObjectID>,
        /// The Sui Address of the validator is being reported or un-reported
        #[clap(name = "reportee-address")]
        reportee_address: SuiAddress,
        /// If true, undo an existing report.
        #[clap(name = "undo-report", long)]
        undo_report: Option<bool>,
        #[clap(flatten)]
        tx_args: TxProcessingArgs,
    },
    /// Serialize the payload that is used to generate Proof of Possession.
    /// This is useful to take the payload offline for an Authority protocol keypair to sign.
    #[clap(name = "serialize-payload-pop")]
    SerializePayloadForPoP {
        /// Authority account address encoded in hex with 0x prefix.
        #[clap(name = "account-address", long)]
        account_address: SuiAddress,
        /// Authority protocol public key encoded in hex.
        #[clap(name = "protocol-public-key", long)]
        protocol_public_key: AuthorityPublicKeyBytes,
    },
    /// Print out the serialized data of a transaction that sets the gas price quote for a validator.
    DisplayGasPriceUpdateRawTxn {
        /// Address of the transaction sender.
        #[clap(name = "sender-address", long)]
        sender_address: SuiAddress,
        /// Object ID of a validator's OperationCap, used for setting gas price and reportng validators.
        #[clap(name = "operation-cap-id", long)]
        operation_cap_id: ObjectID,
        /// Gas price to be set to.
        #[clap(name = "new-gas-price", long)]
        new_gas_price: u64,
        /// Gas budget for this transaction.
        #[clap(name = "gas-budget", long)]
        gas_budget: Option<u64>,
    },
    /// Sui native bridge committee member registration
    #[clap(name = "register-bridge-committee")]
    RegisterBridgeCommittee {
        /// Path to Bridge Authority Key file.
        #[clap(long)]
        bridge_authority_key_path: PathBuf,
        /// Bridge authority URL which clients collects action signatures from.
        #[clap(long)]
        bridge_authority_url: String,
        /// If true, only print the unsigned transaction and do not execute it.
        /// This is useful for offline signing.
        #[clap(name = "print-only", long, default_value = "false")]
        print_unsigned_transaction_only: bool,
        /// Must present if `print_unsigned_transaction_only` is true.
        #[clap(long)]
        validator_address: Option<SuiAddress>,
        /// Gas budget for this transaction.
        #[clap(name = "gas-budget", long)]
        gas_budget: Option<u64>,
    },
    /// Update sui native bridge committee node url
    UpdateBridgeCommitteeNodeUrl {
        /// New node url to be registered in the on chain bridge object.
        #[clap(long)]
        bridge_authority_url: String,
        /// If true, only print the unsigned transaction and do not execute it.
        /// This is useful for offline signing.
        #[clap(name = "print-only", long, default_value = "false")]
        print_unsigned_transaction_only: bool,
        /// Must be present if `print_unsigned_transaction_only` is true.
        #[clap(long)]
        validator_address: Option<SuiAddress>,
        /// Gas budget for this transaction.
        #[clap(name = "gas-budget", long)]
        gas_budget: Option<u64>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum SuiValidatorCommandResponse {
    MakeValidatorInfo,
    MakePqWorkerKey {
        path: String,
        /// Base64 of the Ed25519 public key, which is the worker key on chain.
        worker_public_key: String,
        /// Base64 of the Blake2b256 digest of the FN-DSA-512 public key, by which the node log
        /// names the key.
        fndsa512_public_key_digest: String,
    },
    MakePqNetworkKey {
        path: String,
        /// See `pq_pubkey_digest`.
        public_key_digest: String,
    },
    DisplayMetadata,
    BecomeCandidate {
        response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    JoinCommittee {
        response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    LeaveCommittee {
        response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    UpdateMetadata {
        response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    UpdateGasPrice {
        response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    ReportValidator {
        response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    SerializedPayload(String),
    DisplayGasPriceUpdateRawTxn {
        data: TransactionData,
        serialized_data: String,
    },
    RegisterBridgeCommittee {
        execution_response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
    UpdateBridgeCommitteeURL {
        execution_response: Option<ExecutedTransaction>,
        serialized_unsigned_transaction: Option<String>,
    },
}

fn make_key_files(
    file_name: PathBuf,
    is_protocol_key: bool,
    key: Option<SuiKeyPair>,
) -> Result<()> {
    if file_name.exists() {
        println!("Use existing {:?} key file.", file_name);
        return Ok(());
    } else if is_protocol_key {
        let (_, keypair) = get_authority_key_pair();
        write_authority_keypair_to_file(&keypair, file_name.clone())?;
        println!("Generated new key file: {:?}.", file_name);
    } else {
        let kp = match key {
            Some(key) => {
                println!(
                    "Generated new key file {:?} based on sui.keystore file.",
                    file_name
                );
                key
            }
            None => {
                let (_, kp, _, _) = generate_new_key(SignatureScheme::ED25519, None, None)?;
                println!("Generated new key file: {:?}.", file_name);
                kp
            }
        };
        write_keypair_to_file(&kp, &file_name)?;
    }
    Ok(())
}

/// Writes an Ed25519 + FN-DSA-512 worker key, made of the Ed25519 key of the worker key file
/// `worker_key_path` and a new FN-DSA-512 key, to the new file `output_path`.
fn make_pq_worker_key(
    worker_key_path: &Path,
    output_path: &Path,
) -> Result<Ed25519FnDsa512KeyPair> {
    // The FN-DSA-512 key of a double key is dropped, so that an operator can replace it from the
    // file that the node loads.
    let ed25519 = WorkerKeyPair::read_from_file(worker_key_path)
        .with_context(|| format!("Cannot read worker key file {}", worker_key_path.display()))?
        .into_ed25519();
    let keypair = Ed25519FnDsa512KeyPair::generate_with(ed25519, &mut rand::thread_rng());
    write_new_key_file(output_path, &Zeroizing::new(keypair.encode_base64()))?;
    Ok(keypair)
}

/// Writes a new ML-DSA-44 network key, in the format that `pq-network-key` in the node config
/// takes, to the new file `output_path`.
fn make_pq_network_key(output_path: &Path) -> Result<ValidatorPqPublicKey> {
    let mut seed = Zeroizing::new([0; 32]);
    OsRng.fill_bytes(seed.as_mut_slice());
    write_new_key_file(output_path, &SeedWithPath::encode(&seed))?;
    Ok(ValidatorPqPublicKey::from_mldsa44_seed(&seed))
}

/// Base64 of the digest by which the system state records that a key is registered, which is
/// `RegisteredPqPubkey.pubkey_hash` in Move.
fn pq_pubkey_digest(public_key: &ValidatorPqPublicKey) -> String {
    Base64::encode(Blake2b256::digest(public_key.to_bytes()))
}

/// Writes `encoded` to the new file `output_path`.
fn write_new_key_file(output_path: &Path, encoded: &str) -> Result<()> {
    // The key goes to a temporary file in the same directory, which then takes the name
    // `output_path`. A failed write therefore leaves no partial file at `output_path`. On Unix,
    // only the owner of a temporary file can read it.
    let dir = match output_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let create_error = || format!("Cannot create {}", output_path.display());
    let mut file = tempfile::NamedTempFile::new_in(dir).with_context(create_error)?;
    std::io::Write::write_all(&mut file, encoded.as_bytes()).with_context(create_error)?;
    file.as_file().sync_all().with_context(create_error)?;
    file.persist_noclobber(output_path)
        .map_err(|e| e.error)
        .with_context(create_error)?;
    Ok(())
}

impl SuiValidatorCommand {
    /// Runs a command that only makes a key file. Returns `None` for the other commands, which
    /// need a wallet and run with `execute`.
    pub fn execute_offline(&self) -> Result<Option<SuiValidatorCommandResponse>> {
        Ok(Some(match self {
            SuiValidatorCommand::MakePqWorkerKey {
                worker_key_path,
                output_path,
            } => {
                let keypair = make_pq_worker_key(worker_key_path, output_path)?;
                SuiValidatorCommandResponse::MakePqWorkerKey {
                    path: output_path.display().to_string(),
                    worker_public_key: Base64::encode(keypair.ed25519().public().as_bytes()),
                    fndsa512_public_key_digest: Base64::encode(Blake2b256::digest(
                        keypair.fndsa512().public(),
                    )),
                }
            }
            SuiValidatorCommand::MakePqNetworkKey { output_path } => {
                let public_key = make_pq_network_key(output_path)?;
                SuiValidatorCommandResponse::MakePqNetworkKey {
                    path: output_path.display().to_string(),
                    public_key_digest: pq_pubkey_digest(&public_key),
                }
            }
            _ => return Ok(None),
        }))
    }

    pub async fn execute(
        self,
        context: &mut WalletContext,
    ) -> Result<SuiValidatorCommandResponse, anyhow::Error> {
        if let Some(response) = self.execute_offline()? {
            return Ok(response);
        }
        let sui_address = context.active_address()?;

        Ok(match self {
            SuiValidatorCommand::MakeValidatorInfo {
                name,
                description,
                image_url,
                project_url,
                host_name,
                gas_price,
            } => {
                let dir = std::env::current_dir()?;
                let protocol_key_file_name = dir.join("protocol.key");
                let account_key = match context.config.keystore.export(&sui_address)? {
                    SuiKeyPair::Ed25519(account_key) => SuiKeyPair::Ed25519(account_key.copy()),
                    _ => panic!(
                        "Other account key types supported yet, please use Ed25519 keys for now."
                    ),
                };
                let account_key_file_name = dir.join("account.key");
                let network_key_file_name = dir.join("network.key");
                let worker_key_file_name = dir.join("worker.key");
                make_key_files(protocol_key_file_name.clone(), true, None)?;
                make_key_files(account_key_file_name.clone(), false, Some(account_key))?;
                make_key_files(network_key_file_name.clone(), false, None)?;
                make_key_files(worker_key_file_name.clone(), false, None)?;

                let keypair: AuthorityKeyPair =
                    read_authority_keypair_from_file(protocol_key_file_name)?;
                let account_keypair: SuiKeyPair = read_keypair_from_file(account_key_file_name)?;
                let worker_keypair: NetworkKeyPair =
                    WorkerKeyPair::read_from_file(&worker_key_file_name)?.into_ed25519();
                let network_keypair: NetworkKeyPair =
                    read_network_keypair_from_file(network_key_file_name)?;
                let pop =
                    generate_proof_of_possession(&keypair, (&account_keypair.public()).into());
                let validator_info = GenesisValidatorInfo {
                    info: sui_genesis_builder::validator_info::ValidatorInfo {
                        name,
                        protocol_key: keypair.public().into(),
                        worker_key: worker_keypair.public().clone(),
                        account_address: SuiAddress::from(&account_keypair.public()),
                        network_key: network_keypair.public().clone(),
                        gas_price,
                        commission_rate: sui_config::node::DEFAULT_COMMISSION_RATE,
                        network_address: Multiaddr::try_from(format!(
                            "/dns/{}/tcp/8080/http",
                            host_name
                        ))?,
                        p2p_address: Multiaddr::try_from(format!("/dns/{}/udp/8084", host_name))?,
                        narwhal_primary_address: Multiaddr::try_from(format!(
                            "/dns/{}/udp/8081",
                            host_name
                        ))?,
                        narwhal_worker_address: Multiaddr::try_from(format!(
                            "/dns/{}/udp/8082",
                            host_name
                        ))?,
                        description,
                        image_url,
                        project_url,
                    },
                    proof_of_possession: pop,
                    pq_pubkeys: vec![],
                };
                // TODO set key files permission
                let validator_info_file_name = dir.join("validator.info");
                let validator_info_bytes = serde_yaml::to_string(&validator_info)?;
                fs::write(validator_info_file_name.clone(), validator_info_bytes)?;
                println!(
                    "Generated validator info file: {:?}.",
                    validator_info_file_name
                );
                SuiValidatorCommandResponse::MakeValidatorInfo
            }
            SuiValidatorCommand::MakePqWorkerKey { .. }
            | SuiValidatorCommand::MakePqNetworkKey { .. } => {
                unreachable!("execute_offline runs these commands")
            }
            SuiValidatorCommand::BecomeCandidate { file, tx_args } => {
                let gas_budget = tx_args.gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let validator_info_bytes = fs::read(file)?;
                // Note: we should probably rename the struct or evolve it accordingly.
                let validator_info: GenesisValidatorInfo =
                    serde_yaml::from_slice(&validator_info_bytes)?;
                let validator = validator_info.info;

                let args = vec![
                    CallArg::Pure(
                        bcs::to_bytes(&AuthorityPublicKeyBytes::from_bytes(
                            validator.protocol_key().as_bytes(),
                        )?)
                        .unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator.network_key().as_bytes().to_vec()).unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator.worker_key().as_bytes().to_vec()).unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator_info.proof_of_possession.as_ref().to_vec())
                            .unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator.name().to_owned().into_bytes()).unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator.description.clone().into_bytes()).unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator.image_url.clone().into_bytes()).unwrap(),
                    ),
                    CallArg::Pure(
                        bcs::to_bytes(&validator.project_url.clone().into_bytes()).unwrap(),
                    ),
                    CallArg::Pure(bcs::to_bytes(validator.network_address()).unwrap()),
                    CallArg::Pure(bcs::to_bytes(validator.p2p_address()).unwrap()),
                    CallArg::Pure(bcs::to_bytes(validator.narwhal_primary_address()).unwrap()),
                    CallArg::Pure(bcs::to_bytes(validator.narwhal_worker_address()).unwrap()),
                    CallArg::Pure(bcs::to_bytes(&validator.gas_price()).unwrap()),
                    CallArg::Pure(bcs::to_bytes(&validator.commission_rate()).unwrap()),
                ];
                let (response, serialized_unsigned_transaction) = call_0x5(
                    context,
                    "request_add_validator_candidate",
                    args,
                    gas_budget,
                    tx_args.serialize_unsigned_transaction,
                )
                .await?;
                SuiValidatorCommandResponse::BecomeCandidate {
                    response,
                    serialized_unsigned_transaction,
                }
            }

            SuiValidatorCommand::JoinCommittee { tx_args } => {
                let gas_budget = tx_args.gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (response, serialized_unsigned_transaction) = call_0x5(
                    context,
                    "request_add_validator",
                    vec![],
                    gas_budget,
                    tx_args.serialize_unsigned_transaction,
                )
                .await?;
                SuiValidatorCommandResponse::JoinCommittee {
                    response,
                    serialized_unsigned_transaction,
                }
            }

            SuiValidatorCommand::LeaveCommittee { tx_args } => {
                // Only an active validator can leave committee.
                let _status =
                    check_status(context, HashSet::from([ValidatorStatus::Active])).await?;
                let gas_budget = tx_args.gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (response, serialized_unsigned_transaction) = call_0x5(
                    context,
                    "request_remove_validator",
                    vec![],
                    gas_budget,
                    tx_args.serialize_unsigned_transaction,
                )
                .await?;
                SuiValidatorCommandResponse::LeaveCommittee {
                    response,
                    serialized_unsigned_transaction,
                }
            }

            SuiValidatorCommand::DisplayMetadata {
                validator_address,
                json,
            } => {
                let validator_address = validator_address.unwrap_or(context.active_address()?);
                // Default display with json serialization for better UX.
                let sui_client = context.grpc_client()?;
                display_metadata(&sui_client, validator_address, json.unwrap_or(true)).await?;
                SuiValidatorCommandResponse::DisplayMetadata
            }

            SuiValidatorCommand::UpdateMetadata { metadata, tx_args } => {
                let gas_budget = tx_args.gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (response, serialized_unsigned_transaction) = update_metadata(
                    context,
                    metadata,
                    gas_budget,
                    tx_args.serialize_unsigned_transaction,
                )
                .await?;
                SuiValidatorCommandResponse::UpdateMetadata {
                    response,
                    serialized_unsigned_transaction,
                }
            }

            SuiValidatorCommand::UpdateGasPrice {
                operation_cap_id,
                gas_price,
                tx_args,
            } => {
                let gas_budget = tx_args.gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (response, serialized_unsigned_transaction) = update_gas_price(
                    context,
                    operation_cap_id,
                    gas_price,
                    gas_budget,
                    tx_args.serialize_unsigned_transaction,
                )
                .await?;
                SuiValidatorCommandResponse::UpdateGasPrice {
                    response,
                    serialized_unsigned_transaction,
                }
            }

            SuiValidatorCommand::ReportValidator {
                operation_cap_id,
                reportee_address,
                undo_report,
                tx_args,
            } => {
                let gas_budget = tx_args.gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let undo_report = undo_report.unwrap_or(false);
                let (response, serialized_unsigned_transaction) = report_validator(
                    context,
                    reportee_address,
                    operation_cap_id,
                    undo_report,
                    gas_budget,
                    tx_args.serialize_unsigned_transaction,
                )
                .await?;
                SuiValidatorCommandResponse::ReportValidator {
                    response,
                    serialized_unsigned_transaction,
                }
            }

            SuiValidatorCommand::SerializePayloadForPoP {
                account_address,
                protocol_public_key,
            } => {
                let mut msg: Vec<u8> = Vec::new();
                msg.extend_from_slice(protocol_public_key.as_bytes());
                msg.extend_from_slice(account_address.as_ref());
                let mut intent_msg_bytes = bcs::to_bytes(&IntentMessage::new(
                    Intent::sui_app(IntentScope::ProofOfPossession),
                    msg,
                ))
                .expect("Message serialization should not fail");
                DEFAULT_EPOCH_ID.write(&mut intent_msg_bytes);
                SuiValidatorCommandResponse::SerializedPayload(Base64::encode(&intent_msg_bytes))
            }

            SuiValidatorCommand::DisplayGasPriceUpdateRawTxn {
                sender_address,
                operation_cap_id,
                new_gas_price,
                gas_budget,
            } => {
                let gas_budget = gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (_status, _summary, cap_obj_ref) =
                    get_cap_object_ref(context, Some(operation_cap_id)).await?;

                let args = vec![
                    CallArg::Object(ObjectArg::ImmOrOwnedObject(cap_obj_ref)),
                    CallArg::Pure(bcs::to_bytes(&new_gas_price).unwrap()),
                ];
                let data = construct_unsigned_0x5_txn(
                    context,
                    sender_address,
                    "request_set_gas_price",
                    args,
                    gas_budget,
                )
                .await?;
                let serialized_data = Base64::encode(bcs::to_bytes(&data)?);
                SuiValidatorCommandResponse::DisplayGasPriceUpdateRawTxn {
                    data,
                    serialized_data,
                }
            }
            SuiValidatorCommand::RegisterBridgeCommittee {
                bridge_authority_key_path,
                bridge_authority_url,
                print_unsigned_transaction_only,
                validator_address,
                gas_budget,
            } => {
                let parsed_url =
                    Url::parse(&bridge_authority_url).map_err(|e: ParseError| anyhow!(e))?;
                if parsed_url.scheme() != "http" && parsed_url.scheme() != "https" {
                    anyhow::bail!(
                        "URL scheme has to be http or https: {}",
                        parsed_url.scheme()
                    );
                }
                // Read bridge keypair
                let ecdsa_keypair = match read_key(&bridge_authority_key_path, true)? {
                    SuiKeyPair::Secp256k1(key) => key,
                    _ => unreachable!("we required secp256k1 key in `read_key`"),
                };
                let address = check_address(
                    context.active_address()?,
                    validator_address,
                    print_unsigned_transaction_only,
                )?;
                // Make sure the address is a validator
                let sui_client = context.grpc_client()?;
                let active_validators = sui_client
                    .get_system_state(None)
                    .await?
                    .validators()
                    .active_validators()
                    .to_owned();
                if !active_validators
                    .into_iter()
                    .any(|s| s.address() == address.to_string())
                {
                    bail!("Address {} is not in the committee", address);
                }
                println!(
                    "Starting bridge committee registration for Sui validator: {address}, with bridge public key: {} and url: {}",
                    ecdsa_keypair.public, bridge_authority_url
                );
                let sui_rpc_url = &context.get_active_env().unwrap().rpc;
                let bridge_metrics = Arc::new(BridgeMetrics::new_for_testing());
                let bridge_client = SuiBridgeClient::new(sui_rpc_url, bridge_metrics).await?;
                let bridge = bridge_client
                    .get_mutable_bridge_object_arg_must_succeed()
                    .await;

                let gas_budget = gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (_, gas) = context
                    .gas_for_owner_budget(address, gas_budget, Default::default())
                    .await?;

                let gas_price = context.get_reference_gas_price().await?;
                let tx_data = build_committee_register_transaction(
                    address,
                    &gas.compute_object_reference(),
                    bridge,
                    ecdsa_keypair.public().as_bytes().to_vec(),
                    &bridge_authority_url,
                    gas_price,
                    gas_budget,
                )
                .map_err(|e| anyhow!("{e:?}"))?;
                if print_unsigned_transaction_only {
                    let serialized_data = Base64::encode(bcs::to_bytes(&tx_data)?);
                    SuiValidatorCommandResponse::RegisterBridgeCommittee {
                        execution_response: None,
                        serialized_unsigned_transaction: Some(serialized_data),
                    }
                } else {
                    let tx = context.sign_transaction(&tx_data).await;
                    let response = context.execute_transaction_must_succeed(tx).await;
                    println!(
                        "Committee registration successful. Transaction digest: {}",
                        response.transaction.digest()
                    );
                    SuiValidatorCommandResponse::RegisterBridgeCommittee {
                        execution_response: Some(response),
                        serialized_unsigned_transaction: None,
                    }
                }
            }
            SuiValidatorCommand::UpdateBridgeCommitteeNodeUrl {
                bridge_authority_url,
                print_unsigned_transaction_only,
                validator_address,
                gas_budget,
            } => {
                let parsed_url =
                    Url::parse(&bridge_authority_url).map_err(|e: ParseError| anyhow!(e))?;
                if parsed_url.scheme() != "http" && parsed_url.scheme() != "https" {
                    anyhow::bail!(
                        "URL scheme has to be http or https: {}",
                        parsed_url.scheme()
                    );
                }
                // Make sure the address is member of the committee
                let address = check_address(
                    context.active_address()?,
                    validator_address,
                    print_unsigned_transaction_only,
                )?;
                let sui_rpc_url = &context.get_active_env().unwrap().rpc;
                let bridge_metrics = Arc::new(BridgeMetrics::new_for_testing());
                let bridge_client = SuiBridgeClient::new(sui_rpc_url, bridge_metrics).await?;
                let committee_members = bridge_client
                    .get_bridge_summary()
                    .await
                    .map_err(|e| anyhow!("{e:?}"))?
                    .committee
                    .members;
                if !committee_members
                    .into_iter()
                    .any(|(_, m)| m.sui_address == address)
                {
                    bail!("Address {} is not in the committee", address);
                }
                println!(
                    "Updating bridge committee node URL for Sui validator: {address}, url: {}",
                    bridge_authority_url
                );

                let bridge = bridge_client
                    .get_mutable_bridge_object_arg_must_succeed()
                    .await;

                let gas_budget = gas_budget.unwrap_or(DEFAULT_GAS_BUDGET);
                let (_, gas) = context
                    .gas_for_owner_budget(address, gas_budget, Default::default())
                    .await?;

                let gas_price = context.get_reference_gas_price().await?;
                let tx_data = build_committee_update_url_transaction(
                    address,
                    &gas.compute_object_reference(),
                    bridge,
                    &bridge_authority_url,
                    gas_price,
                    gas_budget,
                )
                .map_err(|e| anyhow!("{e:?}"))?;
                if print_unsigned_transaction_only {
                    let serialized_data = Base64::encode(bcs::to_bytes(&tx_data)?);
                    SuiValidatorCommandResponse::UpdateBridgeCommitteeURL {
                        execution_response: None,
                        serialized_unsigned_transaction: Some(serialized_data),
                    }
                } else {
                    let tx = context.sign_transaction(&tx_data).await;
                    let response = context.execute_transaction_must_succeed(tx).await;
                    println!(
                        "Update Bridge validator node URL successful. Transaction digest: {}",
                        response.transaction.digest()
                    );
                    SuiValidatorCommandResponse::UpdateBridgeCommitteeURL {
                        execution_response: Some(response),
                        serialized_unsigned_transaction: None,
                    }
                }
            }
        })
    }
}

fn check_address(
    active_address: SuiAddress,
    validator_address: Option<SuiAddress>,
    print_unsigned_transaction_only: bool,
) -> Result<SuiAddress, anyhow::Error> {
    if !print_unsigned_transaction_only {
        if let Some(validator_address) = validator_address
            && validator_address != active_address
        {
            bail!(
                "`--validator-address` must be the same as the current active address: {}",
                active_address
            );
        }
        Ok(active_address)
    } else {
        validator_address
            .ok_or_else(|| anyhow!("--validator-address must be provided when `print_unsigned_transaction_only` is true"))
    }
}

async fn get_cap_object_ref(
    context: &mut WalletContext,
    operation_cap_id: Option<ObjectID>,
) -> Result<(ValidatorStatus, proto::Validator, ObjectRef)> {
    let mut sui_client = context.grpc_client()?;
    if let Some(operation_cap_id) = operation_cap_id {
        let (status, summary) =
            get_validator_summary_from_cap_id(&sui_client, operation_cap_id).await?;
        let cap_obj_ref = sui_client
            .get_object(summary.operation_cap_id().parse()?)
            .await?
            .compute_object_reference();
        Ok::<(ValidatorStatus, proto::Validator, ObjectRef), anyhow::Error>((
            status,
            summary,
            cap_obj_ref,
        ))
    } else {
        // Sender is Reporter Validator itself.
        let validator_address = context.active_address()?;
        let (status, summary) = get_validator_summary(&sui_client, validator_address)
            .await?
            .ok_or_else(|| anyhow::anyhow!("{} is not a validator.", validator_address))?;
        // TODO we should allow validator to perform this operation even though the Cap is not at hand.
        // But for now we need to make sure the cap is owned by the sender.
        let cap_object_id = summary.operation_cap_id();
        let resp = sui_client.get_object(cap_object_id.parse()?).await?;
        // Safe to unwrap as we ask with `with_owner`.
        let owner = resp.owner().to_owned();
        let cap_obj_ref = resp.compute_object_reference();
        if owner != Owner::AddressOwner(context.active_address()?) {
            anyhow::bail!(
                "OperationCap {} is not owned by the sender address {} but {:?}",
                summary.operation_cap_id(),
                validator_address,
                owner
            );
        }
        Ok((status, summary, cap_obj_ref))
    }
}

async fn update_gas_price(
    context: &mut WalletContext,
    operation_cap_id: Option<ObjectID>,
    gas_price: u64,
    gas_budget: u64,
    serialize_unsigned_transaction: bool,
) -> Result<(Option<ExecutedTransaction>, Option<String>)> {
    let (_status, _summary, cap_obj_ref) = get_cap_object_ref(context, operation_cap_id).await?;

    // TODO: Only active/pending validators can set gas price.

    let args = vec![
        CallArg::Object(ObjectArg::ImmOrOwnedObject(cap_obj_ref)),
        CallArg::Pure(bcs::to_bytes(&gas_price).unwrap()),
    ];
    call_0x5(
        context,
        "request_set_gas_price",
        args,
        gas_budget,
        serialize_unsigned_transaction,
    )
    .await
}

async fn report_validator(
    context: &mut WalletContext,
    reportee_address: SuiAddress,
    operation_cap_id: Option<ObjectID>,
    undo_report: bool,
    gas_budget: u64,
    serialize_unsigned_transaction: bool,
) -> Result<(Option<ExecutedTransaction>, Option<String>)> {
    let (status, summary, cap_obj_ref) = get_cap_object_ref(context, operation_cap_id).await?;

    let validator_address = summary.address();
    // Only active validators can report/un-report.
    if !matches!(status, ValidatorStatus::Active) {
        anyhow::bail!(
            "Only active Validator can report/un-report Validators, but {} is {:?}.",
            validator_address,
            status
        );
    }
    let args = vec![
        CallArg::Object(ObjectArg::ImmOrOwnedObject(cap_obj_ref)),
        CallArg::Pure(bcs::to_bytes(&reportee_address).unwrap()),
    ];
    let function_name = if undo_report {
        "undo_report_validator"
    } else {
        "report_validator"
    };
    call_0x5(
        context,
        function_name,
        args,
        gas_budget,
        serialize_unsigned_transaction,
    )
    .await
}

async fn get_validator_summary_from_cap_id(
    client: &Client,
    operation_cap_id: ObjectID,
) -> anyhow::Result<(ValidatorStatus, proto::Validator)> {
    let resp = client.clone().get_object(operation_cap_id).await?;
    let bcs = resp.data.try_as_move().ok_or_else(|| {
        anyhow::anyhow!(
            "Object {} does not exist or does not return bcs bytes",
            operation_cap_id
        )
    })?;
    let cap =
        bcs::from_bytes::<UnverifiedValidatorOperationCapV1>(bcs.contents()).map_err(|e| {
            anyhow::anyhow!(
                "Can't convert bcs bytes of object {} to UnverifiedValidatorOperationCapV1: {}",
                operation_cap_id,
                e,
            )
        })?;
    let validator_address = cap.authorizer_validator_address;
    let (status, summary) = get_validator_summary(client, validator_address)
        .await?
        .ok_or_else(|| anyhow::anyhow!("{} is not a validator", validator_address))?;
    if summary.operation_cap_id() != operation_cap_id.to_string() {
        anyhow::bail!(
            "Validator {}'s current operation cap id is {}",
            validator_address,
            summary.operation_cap_id()
        );
    }
    Ok((status, summary))
}

async fn construct_unsigned_0x5_txn(
    context: &mut WalletContext,
    sender: SuiAddress,
    function: &'static str,
    call_args: Vec<CallArg>,
    gas_budget: u64,
) -> anyhow::Result<TransactionData> {
    let sui_client = context.grpc_client()?;
    let mut args = vec![CallArg::SUI_SYSTEM_MUT];
    args.extend(call_args);
    let rgp = sui_client.get_reference_gas_price().await?;

    let gas_obj_ref = get_gas_obj_ref(sender, &sui_client, gas_budget).await?;
    TransactionData::new_move_call(
        sender,
        SUI_SYSTEM_PACKAGE_ID,
        ident_str!("sui_system").to_owned(),
        ident_str!(function).to_owned(),
        vec![],
        gas_obj_ref,
        args,
        gas_budget,
        rgp,
    )
}

async fn call_0x5(
    context: &mut WalletContext,
    function: &'static str,
    call_args: Vec<CallArg>,
    gas_budget: u64,
    serialize_unsigned_transaction: bool,
) -> anyhow::Result<(Option<ExecutedTransaction>, Option<String>)> {
    let sender = context.active_address()?;
    let tx_data =
        construct_unsigned_0x5_txn(context, sender, function, call_args, gas_budget).await?;
    if serialize_unsigned_transaction {
        let serialized_data = Base64::encode(bcs::to_bytes(&tx_data)?);
        return Ok((None, Some(serialized_data)));
    }
    let signature = context
        .config
        .keystore
        .sign_secure(&sender, &tx_data, Intent::sui_transaction())
        .await?;
    let transaction = Transaction::from_data(tx_data, vec![signature]);
    let response = context
        .grpc_client()?
        .execute_transaction_and_wait_for_checkpoint(&transaction)
        .await?;
    Ok((Some(response), None))
}

impl Display for SuiValidatorCommandResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut writer = String::new();
        match self {
            SuiValidatorCommandResponse::MakeValidatorInfo => {}
            SuiValidatorCommandResponse::MakePqWorkerKey {
                path,
                worker_public_key,
                fndsa512_public_key_digest,
            } => {
                write!(
                    writer,
                    "Generated Ed25519 + FN-DSA-512 worker key file: {path}. Its Ed25519 public \
                     key is {worker_public_key}. The node log names its FN-DSA-512 key \
                     PqProtocolPublicKey(blake2b256 {fndsa512_public_key_digest})."
                )?;
            }
            SuiValidatorCommandResponse::MakePqNetworkKey {
                path,
                public_key_digest,
            } => {
                write!(
                    writer,
                    "Generated ML-DSA-44 network key file: {path}. The digest of its public key \
                     is {public_key_digest}."
                )?;
            }
            SuiValidatorCommandResponse::DisplayMetadata => {}
            SuiValidatorCommandResponse::BecomeCandidate {
                response,
                serialized_unsigned_transaction,
            }
            | SuiValidatorCommandResponse::JoinCommittee {
                response,
                serialized_unsigned_transaction,
            }
            | SuiValidatorCommandResponse::LeaveCommittee {
                response,
                serialized_unsigned_transaction,
            }
            | SuiValidatorCommandResponse::UpdateMetadata {
                response,
                serialized_unsigned_transaction,
            }
            | SuiValidatorCommandResponse::UpdateGasPrice {
                response,
                serialized_unsigned_transaction,
            }
            | SuiValidatorCommandResponse::ReportValidator {
                response,
                serialized_unsigned_transaction,
            } => {
                if let Some(response) = response {
                    write!(writer, "{}", write_transaction_response(response)?)?;
                } else {
                    write!(
                        writer,
                        "Serialized transaction for signing: {:?}",
                        serialized_unsigned_transaction
                    )?;
                }
            }
            SuiValidatorCommandResponse::SerializedPayload(response) => {
                write!(writer, "Serialized payload: {}", response)?;
            }
            SuiValidatorCommandResponse::DisplayGasPriceUpdateRawTxn {
                data,
                serialized_data,
            } => {
                write!(
                    writer,
                    "Transaction: {:?}, \nSerialized transaction: {:?}",
                    data, serialized_data
                )?;
            }
            SuiValidatorCommandResponse::RegisterBridgeCommittee {
                execution_response,
                serialized_unsigned_transaction,
            }
            | SuiValidatorCommandResponse::UpdateBridgeCommitteeURL {
                execution_response,
                serialized_unsigned_transaction,
            } => {
                if let Some(response) = execution_response {
                    write!(writer, "{}", write_transaction_response(response)?)?;
                } else {
                    write!(
                        writer,
                        "Serialized transaction for signing: {:?}",
                        serialized_unsigned_transaction
                    )?;
                }
            }
        }
        write!(f, "{}", writer.trim_end_matches('\n'))
    }
}

pub fn write_transaction_response(response: &ExecutedTransaction) -> Result<String, fmt::Error> {
    // we requested with for full_content, so the following content should be available.
    let success = response.effects.status().is_ok();
    let lines = vec![
        String::from("----- Transaction Digest ----"),
        response.transaction.digest().to_string(),
        String::from("\n----- Transaction Data ----"),
        serde_json::to_string_pretty(&response.transaction).unwrap(),
        String::from("----- Transaction Effects ----"),
        serde_json::to_string_pretty(&response.effects).unwrap(),
    ];
    let mut writer = String::new();
    for line in lines {
        let colorized_line = if success { line.green() } else { line.red() };
        writeln!(writer, "{}", colorized_line)?;
    }
    Ok(writer)
}

impl Debug for SuiValidatorCommandResponse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let string = serde_json::to_string_pretty(self);
        let s = match string {
            Ok(s) => s,
            Err(err) => format!("{err}").red().to_string(),
        };
        write!(f, "{}", s)
    }
}

impl SuiValidatorCommandResponse {
    pub fn print(&self, pretty: bool) {
        match self {
            // Don't print empty responses
            SuiValidatorCommandResponse::MakeValidatorInfo
            | SuiValidatorCommandResponse::DisplayMetadata => {}
            other => {
                let line = if pretty {
                    format!("{other}")
                } else {
                    format!("{:?}", other)
                };
                // Log line by line
                for line in line.lines() {
                    println!("{line}");
                }
            }
        }
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
pub enum ValidatorStatus {
    Active,
    Pending,
}

pub async fn get_validator_summary(
    client: &Client,
    validator_address: SuiAddress,
) -> anyhow::Result<Option<(ValidatorStatus, proto::Validator)>> {
    let system_state = client.get_system_state(None).await?;
    let mut status = None;
    let mut active_validators = system_state
        .validators()
        .active_validators()
        .iter()
        .map(|s| (s.address().to_owned(), s))
        .collect::<BTreeMap<_, _>>();
    let validator_info = if active_validators.contains_key(&validator_address.to_string()) {
        status = Some(ValidatorStatus::Active);
        Some(
            active_validators
                .remove(&validator_address.to_string())
                .unwrap()
                .to_owned(),
        )
    } else {
        // Check panding validators
        get_pending_candidate_summary(
            validator_address,
            client,
            system_state
                .validators()
                .pending_active_validators()
                .id()
                .parse()
                .unwrap(),
        )
        .await?
        .tap_some(|_s| status = Some(ValidatorStatus::Pending))

        // TODO also check candidate and inactive valdiators
    };
    if validator_info.is_none() {
        return Ok(None);
    }
    // status is safe unwrap because it has to be Some when the code recahes here
    // validator_info is safe to unwrap because of the above check
    Ok(Some((status.unwrap(), validator_info.unwrap())))
}

async fn display_metadata(
    client: &Client,
    validator_address: SuiAddress,
    json: bool,
) -> anyhow::Result<()> {
    match get_validator_summary(client, validator_address).await? {
        None => println!(
            "{} is not an active or pending Validator.",
            validator_address
        ),
        Some((status, info)) => {
            println!("{}'s valdiator status: {:?}", validator_address, status);
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("{:#?}", info);
            }
        }
    }
    Ok(())
}

async fn get_pending_candidate_summary(
    validator_address: SuiAddress,
    sui_client: &Client,
    pending_active_validators_id: ObjectID,
) -> anyhow::Result<Option<proto::Validator>> {
    let pending_validators = sui_client
        .get_dynamic_fields(pending_active_validators_id, None, None)
        .await?;
    for resp in pending_validators.dynamic_fields() {
        // We always expect an objectId from the response as one of data/error should be included.
        let object_id = resp.field_id();
        let field = resp.value().deserialize::<ValidatorV1>().map_err(|e| {
            anyhow::anyhow!(
                "Can't convert bcs bytes of object {} to ValidatorV1: {}",
                object_id,
                e,
            )
        })?;
        if field.verified_metadata().sui_address == validator_address {
            return Ok(Some(field.into()));
        }
    }
    Ok(None)
}

#[derive(Subcommand)]
#[clap(rename_all = "kebab-case")]
pub enum MetadataUpdate {
    /// Update name. Effectuate immediately.
    Name { name: String },
    /// Update description. Effectuate immediately.
    Description { description: String },
    /// Update Image URL. Effectuate immediately.
    ImageUrl { image_url: String },
    /// Update Project URL. Effectuate immediately.
    ProjectUrl { project_url: String },
    /// Update Network Address. Effectuate from next epoch.
    NetworkAddress { network_address: Multiaddr },
    /// Update Primary Address. Effectuate from next epoch.
    PrimaryAddress { primary_address: Multiaddr },
    /// Update Worker Address. Effectuate from next epoch.
    WorkerAddress { worker_address: Multiaddr },
    /// Update P2P Address. Effectuate from next epoch.
    P2pAddress { p2p_address: Multiaddr },
    /// Update Network Public Key. Effectuate from next epoch.
    NetworkPubKey {
        #[clap(name = "network-key-path")]
        file: PathBuf,
    },
    /// Update Worker Public Key. Effectuate from next epoch. If the file holds an Ed25519 +
    /// FN-DSA-512 key, the command stages its Ed25519 key.
    ///
    /// Consensus does not use an Ed25519 + FN-DSA-512 key registered for the old worker key once
    /// the new worker key takes effect. To sign with FN-DSA-512 again, register a key made from
    /// the new worker key with `pq-worker-pub-key` after the new worker key takes effect. A
    /// rotation back to the Ed25519 key of a registered Ed25519 + FN-DSA-512 key makes that key
    /// apply again, so the node must then load its file.
    WorkerPubKey {
        #[clap(name = "worker-key-path")]
        file: PathBuf,
    },
    /// Update Protocol Public Key and Proof and Possession. Effectuate from next epoch.
    ProtocolPubKey {
        #[clap(name = "protocol-key-path")]
        file: PathBuf,
    },
    /// Register the Ed25519 + FN-DSA-512 worker key in the file, which `make-pq-worker-key`
    /// makes from the current worker key, and its Proof of Possession. Effectuate from next
    /// epoch. Load the file as the worker key of the node before then, unless another
    /// Ed25519 + FN-DSA-512 key made from the current worker key is in effect or registered for
    /// the next epoch.
    ///
    /// Once the key takes effect, a node that does not hold it stops at consensus start. While
    /// another Ed25519 + FN-DSA-512 key made from the current worker key is in effect or
    /// registered for the next epoch, load the file after the epoch change in which this key
    /// takes effect instead, as for a worker key rotation. A key registered for the next epoch
    /// takes effect first if this registration executes in a later epoch.
    ///
    /// The command refuses while another worker key is staged. A registered key cannot be
    /// removed, so keep a backup of the file. To go back to the Ed25519 key alone, rotate the
    /// worker key. Registering the key that is already in effect fails on chain.
    PqWorkerPubKey {
        #[clap(name = "pq-worker-key-path")]
        file: PathBuf,
    },
    /// Register the ML-DSA-44 network key in the file, which `make-pq-network-key` makes, and its
    /// Proof of Possession. Effectuate from next epoch. Set `pq-network-key.ml-dsa-44.path` in the
    /// node config to a copy of the file and restart the node before then, unless another ML-DSA-44
    /// network key is in effect or registered for the next epoch.
    ///
    /// The user that runs the node must be able to read the copy. A node that cannot read it, or
    /// finds another kind of key in it, does not start.
    ///
    /// While another ML-DSA-44 network key is in effect or registered for the next epoch, load the
    /// file after the epoch change in which this key takes effect instead. Once a protocol version
    /// turns these keys on for consensus, consensus peers accept only the key in effect from this
    /// validator, so a node that does not hold it drops out of consensus.
    ///
    /// A registered key can be replaced but not removed, so keep a backup of the file. Rotating the
    /// network key does not retire it. The command refuses the key that is already in effect, so
    /// registering that key does not undo another registration.
    PqNetworkPubKey {
        #[clap(name = "pq-network-key-path")]
        file: PathBuf,
    },
}

async fn update_metadata(
    context: &mut WalletContext,
    metadata: MetadataUpdate,
    gas_budget: u64,
    serialize_unsigned_transaction: bool,
) -> anyhow::Result<(Option<ExecutedTransaction>, Option<String>)> {
    use ValidatorStatus::*;
    match metadata {
        MetadataUpdate::Name { name } => {
            let args = vec![CallArg::Pure(bcs::to_bytes(&name.into_bytes()).unwrap())];
            call_0x5(
                context,
                "update_validator_name",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::Description { description } => {
            let args = vec![CallArg::Pure(
                bcs::to_bytes(&description.into_bytes()).unwrap(),
            )];
            call_0x5(
                context,
                "update_validator_description",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::ImageUrl { image_url } => {
            let args = vec![CallArg::Pure(
                bcs::to_bytes(&image_url.into_bytes()).unwrap(),
            )];
            call_0x5(
                context,
                "update_validator_image_url",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::ProjectUrl { project_url } => {
            let args = vec![CallArg::Pure(
                bcs::to_bytes(&project_url.into_bytes()).unwrap(),
            )];
            call_0x5(
                context,
                "update_validator_project_url",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::NetworkAddress { network_address } => {
            // Check the network address to be in TCP.
            if !network_address.is_loosely_valid_tcp_addr() {
                bail!("Network address must be a TCP address");
            }
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            let args = vec![CallArg::Pure(bcs::to_bytes(&network_address).unwrap())];
            call_0x5(
                context,
                "update_validator_next_epoch_network_address",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::PrimaryAddress { primary_address } => {
            primary_address.to_anemo_address().map_err(|_| {
                anyhow!("Invalid primary address, it must look like `/[ip4,ip6,dns]/.../udp/port`")
            })?;
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            let args = vec![CallArg::Pure(bcs::to_bytes(&primary_address).unwrap())];
            call_0x5(
                context,
                "update_validator_next_epoch_primary_address",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::WorkerAddress { worker_address } => {
            worker_address.to_anemo_address().map_err(|_| {
                anyhow!("Invalid worker address, it must look like `/[ip4,ip6,dns]/.../udp/port`")
            })?;
            // Only an active validator can leave committee.
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            let args = vec![CallArg::Pure(bcs::to_bytes(&worker_address).unwrap())];
            call_0x5(
                context,
                "update_validator_next_epoch_worker_address",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::P2pAddress { p2p_address } => {
            p2p_address.to_anemo_address().map_err(|_| {
                anyhow!("Invalid p2p address, it must look like `/[ip4,ip6,dns]/.../udp/port`")
            })?;
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            let args = vec![CallArg::Pure(bcs::to_bytes(&p2p_address).unwrap())];
            call_0x5(
                context,
                "update_validator_next_epoch_p2p_address",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::NetworkPubKey { file } => {
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            let network_pub_key: NetworkPublicKey =
                read_network_keypair_from_file(file)?.public().clone();
            let args = vec![CallArg::Pure(
                bcs::to_bytes(&network_pub_key.as_bytes().to_vec()).unwrap(),
            )];
            call_0x5(
                context,
                "update_validator_next_epoch_network_pubkey",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::WorkerPubKey { file } => {
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            // The file can hold an Ed25519 + FN-DSA-512 worker key. The worker key on chain is
            // its Ed25519 half.
            let worker_pub_key: NetworkPublicKey = WorkerKeyPair::read_from_file(&file)?
                .ed25519()
                .public()
                .clone();
            let args = vec![CallArg::Pure(
                bcs::to_bytes(&worker_pub_key.as_bytes().to_vec()).unwrap(),
            )];
            call_0x5(
                context,
                "update_validator_next_epoch_worker_pubkey",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::ProtocolPubKey { file } => {
            let _status = check_status(context, HashSet::from([Pending, Active])).await?;
            let sui_address = context.active_address()?;
            let protocol_key_pair: AuthorityKeyPair = read_authority_keypair_from_file(file)?;
            let protocol_pub_key: AuthorityPublicKey = protocol_key_pair.public().clone();
            let pop = generate_proof_of_possession(&protocol_key_pair, sui_address);
            let args = vec![
                CallArg::Pure(
                    bcs::to_bytes(&AuthorityPublicKeyBytes::from_bytes(
                        protocol_pub_key.as_bytes(),
                    )?)
                    .unwrap(),
                ),
                CallArg::Pure(bcs::to_bytes(&pop.as_ref().to_vec()).unwrap()),
            ];
            call_0x5(
                context,
                "update_validator_next_epoch_protocol_pubkey",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::PqWorkerPubKey { file } => {
            let args = pq_worker_pubkey_args(context, &file).await?;
            call_0x5(
                context,
                "update_validator_next_epoch_pq_pubkey",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
        MetadataUpdate::PqNetworkPubKey { file } => {
            let args = pq_network_pubkey_args(context, &file).await?;
            call_0x5(
                context,
                "update_validator_next_epoch_pq_pubkey",
                args,
                gas_budget,
                serialize_unsigned_transaction,
            )
            .await
        }
    }
}

/// Returns the arguments of `update_validator_next_epoch_pq_pubkey` that register the Ed25519 +
/// FN-DSA-512 worker key in `file` for the active address. It fails if the file holds another
/// kind of key, the sender is not an active validator, the Ed25519 key is not the current worker
/// key, another worker key is staged, or a protocol feature that the registration needs is off.
async fn pq_worker_pubkey_args(context: &mut WalletContext, file: &Path) -> Result<Vec<CallArg>> {
    let worker_key = WorkerKeyPair::read_from_file(file)
        .with_context(|| format!("Cannot read worker key file {}", file.display()))?;
    let WorkerKeyPair::Ed25519FnDsa512(keypair) = worker_key else {
        bail!(
            "{} holds an Ed25519 key. Make an Ed25519 + FN-DSA-512 key from it with \
             `sui validator make-pq-worker-key`.",
            file.display()
        );
    };
    let sui_client = context.grpc_client()?;
    let validator_address = context.active_address()?;
    // The Move function that this command calls accepts active validators only.
    let Some((ValidatorStatus::Active, summary)) =
        get_validator_summary(&sui_client, validator_address).await?
    else {
        bail!("{validator_address} is not an active validator.");
    };
    // Consensus uses the key only in an epoch in which its Ed25519 half is the worker key of the
    // validator. With the current worker key and no other worker key staged, the node can load
    // the file at any time before the key takes effect, unless another Ed25519 + FN-DSA-512 key
    // made from the current worker key is in effect or registered for the next epoch. A file
    // made from a staged worker key could be loaded only after the epoch change, so the command
    // refuses it.
    let ed25519 = keypair.ed25519().public().as_bytes();
    let staged_worker_pubkey = summary.next_epoch_worker_public_key_opt();
    if summary.worker_public_key_opt() != Some(ed25519) {
        if staged_worker_pubkey == Some(ed25519) {
            bail!(
                "The Ed25519 key in {} is the worker key that {validator_address} has staged for \
                 the next epoch. Register the file after that key takes effect.",
                file.display()
            );
        }
        bail!(
            "The Ed25519 key in {} is not the worker key of {validator_address}. Make the file \
             from the current worker key file.",
            file.display()
        );
    }
    if staged_worker_pubkey.is_some_and(|staged| staged != ed25519) {
        bail!(
            "{validator_address} has another worker key staged for the next epoch. Once it takes \
             effect, make a file from it and register that file."
        );
    }
    check_pq_worker_key_features(&sui_client.get_protocol_config(None).await?)?;
    pq_pubkey_args(
        ValidatorPqPubkeyRole::Worker,
        &keypair.public(),
        &keypair.proof_of_possession(validator_address),
    )
}

/// Returns the arguments of `update_validator_next_epoch_pq_pubkey` that register the ML-DSA-44
/// network key in `file` for the active address, and prints the digest of the key. It fails if the
/// file holds another kind of key, the sender is not an active validator, the key is already in
/// effect, or the protocol feature that the registration needs is off.
async fn pq_network_pubkey_args(context: &mut WalletContext, file: &Path) -> Result<Vec<CallArg>> {
    let seed = SeedWithPath::read_from_file(file)
        .with_context(|| format!("Cannot read ML-DSA-44 network key file {}", file.display()))?;
    let sui_client = context.grpc_client()?;
    let validator_address = context.active_address()?;
    // The Move function that this command calls accepts active validators only.
    let Some((ValidatorStatus::Active, summary)) =
        get_validator_summary(&sui_client, validator_address).await?
    else {
        bail!("{validator_address} is not an active validator.");
    };
    check_protocol_features(
        &sui_client.get_protocol_config(None).await?,
        &["validator_pq_pubkeys"],
        "ML-DSA-44 network keys",
    )?;
    let role = ValidatorPqPubkeyRole::Network;
    let (public_key, proof_of_possession) =
        mldsa44_pubkey_with_proof_of_possession(&seed, role, validator_address);
    let digest = pq_pubkey_digest(&public_key);
    if is_pq_pubkey_in_effect(&sui_client, &summary, role, &public_key).await? {
        bail!(
            "The key in {}, with digest {digest}, is already in effect.",
            file.display()
        );
    }
    // Standard output holds the response, which can be JSON.
    eprintln!("Digest of the ML-DSA-44 network key: {digest}");
    pq_pubkey_args(role, &public_key, &proof_of_possession)
}

/// Whether `public_key` is the key that the validator with `summary` uses for `role` in this
/// epoch. A key that it registered for the next epoch does not count.
async fn is_pq_pubkey_in_effect(
    client: &Client,
    summary: &proto::Validator,
    role: ValidatorPqPubkeyRole,
    public_key: &ValidatorPqPublicKey,
) -> Result<bool> {
    let keys = client
        .get_dynamic_fields(summary.metadata_extra_fields().id().parse()?, None, None)
        .await?;
    // The name of the field is the Move struct `PqPubkeyKey { role, next_epoch }`.
    let name = bcs::to_bytes(&(role as u8, false))?;
    let value = bcs::to_bytes(&public_key.to_bytes())?;
    Ok(keys
        .dynamic_fields()
        .iter()
        .any(|field| field.name().value() == name && field.value().value() == value))
}

fn pq_pubkey_args(
    role: ValidatorPqPubkeyRole,
    public_key: &ValidatorPqPublicKey,
    proof_of_possession: &[u8],
) -> Result<Vec<CallArg>> {
    Ok(vec![
        CallArg::Pure(bcs::to_bytes(&(role as u8))?),
        CallArg::Pure(bcs::to_bytes(&public_key.to_bytes())?),
        CallArg::Pure(bcs::to_bytes(proof_of_possession)?),
    ])
}

/// Fails unless the protocol features that the registration of an Ed25519 + FN-DSA-512 worker
/// key needs are on in `protocol_config`.
pub(crate) fn check_pq_worker_key_features(protocol_config: &proto::ProtocolConfig) -> Result<()> {
    // The Move native that validates the key checks both flags.
    check_protocol_features(
        protocol_config,
        &["validator_pq_pubkeys", "consensus_pq_block_signatures"],
        "Ed25519 + FN-DSA-512 worker keys",
    )
}

/// Fails unless the protocol features `flags`, which the registration of `keys` needs, are on in
/// `protocol_config`.
fn check_protocol_features(
    protocol_config: &proto::ProtocolConfig,
    flags: &[&str],
    keys: &str,
) -> Result<()> {
    if protocol_config.configs.is_empty() && protocol_config.feature_flags.is_empty() {
        bail!("The RPC server returned no protocol config.");
    }
    for flag in flags {
        // `configs` replaces the deprecated `feature_flags`, which an older server fills alone.
        let enabled = match protocol_config.configs.get(*flag) {
            Some(value) => value.kind == Some(prost_types::value::Kind::BoolValue(true)),
            None => protocol_config.feature_flags.get(*flag) == Some(&true),
        };
        if !enabled {
            bail!("The network does not accept {keys}: the protocol feature {flag} is off.");
        }
    }
    Ok(())
}

async fn check_status(
    context: &mut WalletContext,
    allowed_status: HashSet<ValidatorStatus>,
) -> Result<ValidatorStatus> {
    let sui_client = context.grpc_client()?;
    let validator_address = context.active_address()?;
    let summary = get_validator_summary(&sui_client, validator_address).await?;
    if summary.is_none() {
        bail!("{validator_address} is not a Validator.");
    }
    let (status, _summary) = summary.unwrap();
    if allowed_status.contains(&status) {
        return Ok(status);
    }
    bail!(
        "Validator {validator_address} is {:?}, this operation is not supported in this tool or prohibited.",
        status
    )
}
