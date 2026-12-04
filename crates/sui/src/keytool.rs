// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0
use crate::zklogin_commands_util::{perform_zk_login_test_tx, read_cli_line};
use anyhow::{anyhow, bail, ensure};
use aws_sdk_kms::{
    Client as KmsClient,
    primitives::Blob,
    types::{MessageType, SigningAlgorithmSpec},
};
use bip32::DerivationPath;
use clap::*;
use fastcrypto::ed25519::Ed25519KeyPair;
use fastcrypto::encoding::{Base64, Encoding, Hex};
use fastcrypto::hash::HashFunction;
use fastcrypto::jwt_utils::parse_and_validate_jwt;
use fastcrypto::secp256k1::recoverable::Secp256k1Sig;
use fastcrypto::traits::{KeyPair, ToFromBytes};
use fastcrypto_zkp::bn254::utils::{
    gen_address_seed, get_nonce, get_oidc_url, get_proof, get_test_issuer_jwt_token,
    get_token_exchange_url,
};
use fastcrypto_zkp::bn254::zk_login::{JWK, JwkId};
use fastcrypto_zkp::bn254::zk_login::{OIDCProvider, ZkLoginInputs, fetch_jwks};
use fastcrypto_zkp::bn254::zk_login_api::ZkLoginEnv;
use imbl::hashmap::HashMap as ImHashMap;
use inquire::{InquireError, Password, PasswordDisplayMode};
use json_to_table::{Orientation, json_to_table};
use mysten_common::ZipDebugEqIteratorExt;
use num_bigint::BigUint;
use rand::Rng;
use rand::SeedableRng;
use rand::rngs::StdRng;
use serde::Serialize;
use serde_json::json;
use shared_crypto::intent::{Intent, IntentMessage, IntentScope, PersonalMessage};
use std::fmt::{Debug, Display, Formatter};
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use sui_keys::encryption::{
    KEYSTORE_PASSWORD_ENV_VAR, NEW_KEYSTORE_PASSWORD_ENV_VAR, password_from_env,
};
use sui_keys::key_derive::generate_new_key;
use sui_keys::key_identity::KeyIdentity;
use sui_keys::keypair_file::{
    read_authority_keypair_from_file, read_keypair_from_file, write_authority_keypair_to_file,
    write_keypair_to_file,
};
use sui_keys::keystore::{AccountKeystore, FileBasedKeystore, Keystore};
use sui_sdk::wallet_context::WalletContext;
use sui_types::base_types::SuiAddress;
use sui_types::committee::EpochId;
use sui_types::crypto::{DefaultHash, PublicKey};
use sui_types::crypto::{
    EncodeDecodeBase64, Signature, SignatureScheme, SuiKeyPair, ZkLoginPublicIdentifier,
    get_authority_key_pair,
};
use sui_types::error::SuiResult;
use sui_types::multisig::{MultiSig, MultiSigPublicKey, ThresholdUnit, WeightUnit};
use sui_types::multisig_legacy::{MultiSigLegacy, MultiSigPublicKeyLegacy};
use sui_types::signature::{GenericSignature, VerifyParams};
use sui_types::signature_verification::VerifiedDigestCache;
use sui_types::transaction::{TransactionData, TransactionDataAPI};
use sui_types::zk_login_authenticator::ZkLoginAuthenticator;
use tabled::builder::Builder;
use tabled::settings::Rotate;
use tabled::settings::{Modify, Width, object::Rows};
use tracing::info;
use zeroize::Zeroizing;
#[cfg(test)]
#[path = "unit_tests/keytool_tests.rs"]
mod keytool_tests;

/// The number of times a command asks for a new password and its confirmation before it fails.
const MAX_NEW_PASSWORD_ATTEMPTS: usize = 3;

#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
#[clap(rename_all = "kebab-case")]
pub enum KeyToolCommand {
    /// Update an old alias to a new one.
    /// If a new alias is not provided, a random one will be generated.
    #[clap(name = "update-alias")]
    Alias {
        old_alias: String,
        /// The alias must start with a letter and can contain only letters, digits, dots, hyphens (-), or underscores (_).
        new_alias: Option<String>,
    },
    /// Change the password of an encrypted keystore.
    ///
    /// The command reads the current password from SUI_KEYSTORE_PASSWORD and the new one from
    /// SUI_KEYSTORE_NEW_PASSWORD. If a variable is not set, the command asks for its password,
    /// and it asks twice for the new one.
    ChangePassword,
    /// Convert private key in Hex or Base64 to new format (Bech32
    /// encoded 33 byte flag || private key starting with "suiprivkey").
    /// Hex private key format import and export are both deprecated in
    /// Sui Wallet and Sui CLI Keystore. Use `sui keytool import` if you
    /// wish to import a key to Sui Keystore.
    Convert { value: String },
    /// Given a Base64 encoded transaction bytes, decode its components. If a signature is provided,
    /// verify the signature against the transaction and output the result.
    DecodeOrVerifyTx {
        #[clap(long)]
        tx_bytes: String,
        #[clap(long)]
        sig: Option<GenericSignature>,
        #[clap(long, default_value = "0")]
        cur_epoch: u64,
    },
    /// Given a Base64 encoded MultiSig signature, decode its components.
    /// If tx_bytes is passed in, verify the multisig.
    DecodeMultiSig {
        #[clap(long)]
        multisig: MultiSig,
        #[clap(long)]
        tx_bytes: Option<String>,
        #[clap(long, default_value = "0")]
        cur_epoch: u64,
    },
    /// Decrypt an encrypted keystore, so that it stores the private keys in plaintext again.
    ///
    /// The command reads the password from SUI_KEYSTORE_PASSWORD, or asks for it if that variable
    /// is not set.
    Decrypt,
    /// Encrypt the private keys in the keystore with a password.
    ///
    /// The keystore file then stores the private keys encrypted with AES-256-GCM, under a key
    /// that Argon2id derives from the password. Commands that need a private key, such as the
    /// commands that sign transactions, read the password from SUI_KEYSTORE_PASSWORD, or ask for
    /// it if that variable is not set. Commands that only need addresses or public keys work
    /// without the password.
    ///
    /// The command reads the new password from SUI_KEYSTORE_PASSWORD, or asks twice for it if that
    /// variable is not set. If you lose the password, you can recover the keys only from their
    /// recovery phrases. Copies of the keystore that were made before this command, such as
    /// backups, still contain the private keys in plaintext.
    Encrypt,
    /// Generate a new keypair with key scheme flag {ed25519 | secp256k1 | secp256r1 | mldsa65}
    /// with optional derivation path, default to m/44'/784'/0'/0'/0' for ed25519 or
    /// m/54'/784'/0'/0/0 for secp256k1 or m/74'/784'/0'/0/0 for secp256r1 or
    /// m/94'/784'/0'/0'/0' for mldsa65. Word length can be { word12 | word15 | word18 |
    /// word21 | word24} default to word12 if not specified.
    ///
    /// The keypair file is output to the current directory. The content of the file is
    /// a Base64 encoded string of 33-byte `flag || privkey`.
    ///
    /// Use `sui client new-address` if you want to generate and save the key into sui.keystore.
    Generate {
        key_scheme: SignatureScheme,
        derivation_path: Option<DerivationPath>,
        word_length: Option<String>,
    },

    /// Add a new key to Sui CLI Keystore using either the input mnemonic phrase or a Bech32 encoded 33-byte
    /// `flag || privkey` starting with "suiprivkey", the key scheme flag {ed25519 | secp256k1 | secp256r1 | mldsa65}
    /// and an optional derivation path, default to m/44'/784'/0'/0'/0' for ed25519 or m/54'/784'/0'/0/0
    /// for secp256k1 or m/74'/784'/0'/0/0 for secp256r1 or m/94'/784'/0'/0'/0' for mldsa65. Supports
    /// mnemonic phrase of word length 12, 15, 18, 21, 24. Set an alias for the key with the --alias flag.
    /// If no alias is provided, the tool will automatically generate one.
    Import {
        /// Sets an alias for this address. The alias must start with a letter and can contain only letters, digits, hyphens (-), or underscores (_).
        #[clap(long)]
        alias: Option<String>,
        input_string: String,
        key_scheme: SignatureScheme,
        derivation_path: Option<DerivationPath>,
    },
    /// Output the private key of the given key identity in Sui CLI Keystore as Bech32
    /// encoded string starting with `suiprivkey`.
    Export {
        #[clap(long)]
        key_identity: KeyIdentity,
    },
    /// List all keys by its Sui address, Base64 encoded public key, key scheme name in
    /// sui.keystore.
    List {
        /// Sort by alias
        #[clap(long, short = 's')]
        sort_by_alias: bool,
    },
    /// This reads the content at the provided file path. The accepted format can be
    /// [enum SuiKeyPair] (Base64 encoded of 33-byte `flag || privkey`) or `type AuthorityKeyPair`
    /// (Base64 encoded `privkey`). This prints out the account keypair as Base64 encoded `flag || privkey`,
    /// the network keypair, worker keypair, protocol keypair as Base64 encoded `privkey`.
    LoadKeypair { file: PathBuf },
    /// To MultiSig Sui Address. Pass in a list of all public keys `flag || pk` in Base64.
    /// See `keytool list` for example public keys.
    MultiSigAddress {
        #[clap(long)]
        threshold: ThresholdUnit,
        #[clap(long, num_args(1..))]
        pks: Vec<PublicKey>,
        #[clap(long, num_args(1..))]
        weights: Vec<WeightUnit>,
    },
    /// Provides a list of participating signatures (`flag || sig || pk` encoded in Base64),
    /// threshold, a list of all public keys and a list of their weights that define the
    /// MultiSig address. Returns a valid MultiSig signature and its sender address. The
    /// result can be used as signature field for `sui client execute-signed-tx`. The sum
    /// of weights of all signatures must be >= the threshold.
    ///
    /// The `sigs` may be given in any order.
    MultiSigCombinePartialSig {
        #[clap(long, num_args(1..))]
        sigs: Vec<GenericSignature>,
        #[clap(long, num_args(1..))]
        pks: Vec<PublicKey>,
        #[clap(long, num_args(1..))]
        weights: Vec<WeightUnit>,
        #[clap(long)]
        threshold: ThresholdUnit,
    },
    MultiSigCombinePartialSigLegacy {
        #[clap(long, num_args(1..))]
        sigs: Vec<GenericSignature>,
        #[clap(long, num_args(1..))]
        pks: Vec<PublicKey>,
        #[clap(long, num_args(1..))]
        weights: Vec<WeightUnit>,
        #[clap(long)]
        threshold: ThresholdUnit,
    },

    /// Read the content at the provided file path. The accepted format can be
    /// [enum SuiKeyPair] (Base64 encoded of 33-byte `flag || privkey`) or `type AuthorityKeyPair`
    /// (Base64 encoded `privkey`). It prints its Base64 encoded public key and the key scheme flag.
    Show { file: PathBuf },
    /// Create signature using the private key for the given address (or its alias) in sui keystore.
    /// Any signature commits to a [struct IntentMessage] consisting of the Base64 encoded
    /// of the BCS serialized transaction bytes itself and its intent. If intent is absent,
    /// default will be used.
    Sign {
        #[clap(long)]
        address: KeyIdentity,
        #[clap(long)]
        data: String,
        #[clap(long)]
        intent: Option<Intent>,
    },
    /// Creates a signature by leveraging AWS KMS. Pass in a key-id to leverage Amazon
    /// KMS to sign a message and the base64 pubkey.
    /// Generate PubKey from pem using MystenLabs/base64pemkey
    /// Any signature commits to a [struct IntentMessage] consisting of the Base64 encoded
    /// of the BCS serialized transaction bytes itself and its intent. If intent is absent,
    /// default will be used.
    SignKMS {
        #[clap(long)]
        data: String,
        #[clap(long)]
        keyid: String,
        #[clap(long)]
        intent: Option<Intent>,
        #[clap(long)]
        base64pk: String,
    },
    /// This takes [enum SuiKeyPair] of Base64 encoded of 33-byte `flag || privkey`). It
    /// outputs the keypair into a file at the current directory where the address is the filename,
    /// and prints out its Sui address, Base64 encoded public key, the key scheme, and the key scheme flag.
    Unpack { keypair: String },

    /// Given the max_epoch, generate an OAuth url, ask user to paste the redirect with id_token, call salt server, then call the prover server,
    /// create a test transaction, use the ephemeral key to sign and execute it by assembling to a serialized zkLogin signature.
    ZkLoginSignAndExecuteTx {
        #[clap(long)]
        max_epoch: EpochId,
        #[clap(long, default_value = "devnet")]
        network: String,
        #[clap(long, default_value = "false")]
        fixed: bool, // if true, use a fixed kp generated from [0; 32] seed.
        #[clap(long, default_value = "false")]
        test_multisig: bool, // if true, use a multisig address with zklogin and a traditional kp.
        #[clap(long, default_value = "false")]
        sign_with_sk: bool, // if true, execute tx with the traditional sig (in the multisig), otherwise with the zklogin sig.
    },

    /// A workaround to the above command because sometimes token pasting does not work (for Facebook). All the inputs required here are printed from the command above.
    ZkLoginEnterToken {
        #[clap(long)]
        parsed_token: String,
        #[clap(long)]
        max_epoch: EpochId,
        #[clap(long)]
        jwt_randomness: String,
        #[clap(long)]
        kp_bigint: String,
        #[clap(long)]
        ephemeral_key_identifier: SuiAddress,
        #[clap(long, default_value = "devnet")]
        network: String,
        #[clap(long, default_value = "false")]
        test_multisig: bool,
        #[clap(long, default_value = "false")]
        sign_with_sk: bool,
    },

    /// Given a zkLogin signature, parse it if valid. If `bytes` provided,
    /// parse it as either as TransactionData or PersonalMessage based on `intent_scope`.
    /// It verifies the zkLogin signature based its latest JWK fetched.
    /// Example request: sui keytool zk-login-sig-verify --sig $SERIALIZED_ZKLOGIN_SIG --bytes $BYTES --intent-scope 0 --network devnet --curr-epoch 10
    ZkLoginSigVerify {
        /// The Base64 of the serialized zkLogin signature.
        #[clap(long)]
        sig: String,
        /// The Base64 of the BCS encoded TransactionData or PersonalMessage.
        #[clap(long)]
        bytes: Option<String>,
        /// Either 0 for TransactionData or 3 for PersonalMessage.
        #[clap(long)]
        intent_scope: u8,
        /// The current epoch for the network to verify the signature's max_epoch against.
        #[clap(long)]
        cur_epoch: Option<EpochId>,
        /// The network to verify the signature for, determines ZkLoginEnv.
        #[clap(long, default_value = "devnet")]
        network: String,
    },

    /// TESTING ONLY: Generate a fixed ephemeral key and its JWT token with test issuer. Produce a zklogin signature for the given data and max epoch.
    /// e.g. sui keytool zk-login-insecure-sign-personal-message --data "hello" --max-epoch 5
    ZkLoginInsecureSignPersonalMessage {
        /// The base64 encoded string of the message to sign, without the intent message wrapping.
        #[clap(long)]
        data: String,
        /// The max epoch used for the zklogin signature validity.
        #[clap(long)]
        max_epoch: EpochId,
    },
}

// Command Output types
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AliasUpdate {
    old_alias: String,
    new_alias: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedMultiSig {
    public_base64_key: String,
    sig_base64: String,
    weight: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodedMultiSigOutput {
    multisig_address: SuiAddress,
    participating_keys_signatures: Vec<DecodedMultiSig>,
    pub_keys: Vec<MultiSigOutput>,
    threshold: usize,
    sig_verify_result: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DecodeOrVerifyTxOutput {
    tx: TransactionData,
    result: Option<SuiResult>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Key {
    alias: Option<String>,
    sui_address: SuiAddress,
    public_base64_key: String,
    key_scheme: String,
    flag: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    mnemonic: Option<String>,
    peer_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedKey {
    exported_private_key: String,
    key: Key,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeystoreEncryption {
    keystore_path: Option<PathBuf>,
    encrypted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeypairData {
    account_keypair: String,
    network_keypair: Option<String>,
    worker_keypair: Option<String>,
    key_scheme: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigAddress {
    multisig_address: String,
    multisig: Vec<MultiSigOutput>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigCombinePartialSig {
    multisig_address: SuiAddress,
    multisig_parsed: GenericSignature,
    multisig_serialized: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigCombinePartialSigLegacyOutput {
    multisig_address: SuiAddress,
    multisig_legacy_parsed: GenericSignature,
    multisig_legacy_serialized: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiSigOutput {
    address: SuiAddress,
    public_base64_key: String,
    weight: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertOutput {
    bech32_with_flag: String, // latest Sui Keystore and Sui Wallet import/export format
    base64_with_flag: String, // Sui Keystore storage format
    hex_without_flag: String, // Legacy Sui Wallet format
    scheme: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrivateKeyBase64 {
    base64: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializedSig {
    serialized_sig_base64: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignData {
    sui_address: SuiAddress,
    // Base64 encoded string of serialized transaction data.
    raw_tx_data: String,
    // Intent struct used, see [struct Intent] for field definitions.
    intent: Intent,
    // Base64 encoded [struct IntentMessage] consisting of (intent || message)
    // where message can be `TransactionData` etc.
    raw_intent_msg: String,
    // Base64 encoded blake2b hash of the intent message, this is what the signature commits to.
    digest: String,
    // Base64 encoded `flag || signature || pubkey` for a complete
    // serialized Sui signature to be send for executing the transaction.
    sui_signature: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ZkLoginSignAndExecuteTx {
    tx_digest: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ZkLoginSigVerifyResponse {
    data: Option<String>,
    iss: String,
    address_seed: String,
    kid: String,
    parsed: String,
    jwks: Option<String>,
    res: Option<SuiResult>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ZkLoginInsecureSignPersonalMessage {
    sig: String,
    bytes: String,
    address: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum CommandOutput {
    Alias(AliasUpdate),
    Convert(ConvertOutput),
    DecodeMultiSig(DecodedMultiSigOutput),
    DecodeOrVerifyTx(DecodeOrVerifyTxOutput),
    Error(String),
    Generate(Key),
    Import(Key),
    Export(ExportedKey),
    KeystoreEncryption(KeystoreEncryption),
    List(Vec<Key>),
    LoadKeypair(KeypairData),
    MultiSigAddress(MultiSigAddress),
    MultiSigCombinePartialSig(MultiSigCombinePartialSig),
    MultiSigCombinePartialSigLegacy(MultiSigCombinePartialSigLegacyOutput),
    PrivateKeyBase64(PrivateKeyBase64),
    Show(Key),
    Sign(SignData),
    SignKMS(SerializedSig),
    ZkLoginSignAndExecuteTx(ZkLoginSignAndExecuteTx),
    ZkLoginInsecureSignPersonalMessage(ZkLoginInsecureSignPersonalMessage),
    ZkLoginSigVerify(ZkLoginSigVerifyResponse),
}

impl KeyToolCommand {
    pub async fn execute(
        self,
        context: &mut WalletContext,
    ) -> Result<CommandOutput, anyhow::Error> {
        Ok(match self {
            KeyToolCommand::Alias {
                old_alias,
                new_alias,
            } => {
                let keystore: &mut Keystore =
                    context.get_keystore_by_identity_mut(&KeyIdentity::Alias(old_alias.clone()))?;
                let new_alias = keystore
                    .update_alias(&old_alias, new_alias.as_deref())
                    .await?;
                CommandOutput::Alias(AliasUpdate {
                    old_alias,
                    new_alias,
                })
            }
            KeyToolCommand::ChangePassword => {
                let keystore = file_keystore(&mut context.config.keystore)?;
                ensure!(
                    keystore.is_encrypted(),
                    "The keystore at {} is not encrypted. Use `sui keytool encrypt` to encrypt it",
                    display_path(keystore)
                );
                // The current password is asked for before the new one.
                keystore.ensure_unlocked().await?;
                let password = read_new_password(
                    "New password for the keystore:",
                    NEW_KEYSTORE_PASSWORD_ENV_VAR,
                )?;
                keystore.change_password(&password).await?;
                CommandOutput::KeystoreEncryption(KeystoreEncryption::new(keystore))
            }
            KeyToolCommand::Convert { value } => {
                let result = convert_private_key_to_bech32(value)?;
                CommandOutput::Convert(result)
            }

            KeyToolCommand::DecodeMultiSig {
                multisig,
                tx_bytes,
                cur_epoch,
            } => {
                let pks = multisig.get_pk().pubkeys();
                let sigs = multisig.get_sigs();
                let bitmap = multisig.get_indices()?;
                let address = SuiAddress::from(multisig.get_pk());

                let pub_keys = pks
                    .iter()
                    .map(|(pk, w)| MultiSigOutput {
                        address: (pk).into(),
                        public_base64_key: pk.encode_base64(),
                        weight: *w,
                    })
                    .collect::<Vec<MultiSigOutput>>();

                let threshold = *multisig.get_pk().threshold() as usize;

                let mut output = DecodedMultiSigOutput {
                    multisig_address: address,
                    participating_keys_signatures: vec![],
                    pub_keys,
                    threshold,
                    sig_verify_result: "".to_string(),
                };

                for (sig, i) in sigs.iter().zip_debug_eq(bitmap) {
                    let (pk, w) = pks
                        .get(i as usize)
                        .ok_or(anyhow!("Invalid public keys index".to_string()))?;
                    output.participating_keys_signatures.push(DecodedMultiSig {
                        public_base64_key: pk.encode_base64().clone(),
                        sig_base64: Base64::encode(sig.as_ref()),
                        weight: w.to_string(),
                    })
                }

                if let Some(tx_bytes) = tx_bytes {
                    let tx_bytes = Base64::decode(&tx_bytes)
                        .map_err(|e| anyhow!("Invalid base64 tx bytes: {:?}", e))?;
                    let tx_data: TransactionData = bcs::from_bytes(&tx_bytes)?;
                    // Aliases live on chain, so a multisig that signs as one cannot be confirmed here.
                    let is_signer = tx_data.required_signers().contains(&address);
                    let s = GenericSignature::MultiSig(multisig);
                    let res = s.verify_authenticator(
                        &IntentMessage::new(Intent::sui_transaction(), tx_data),
                        address,
                        cur_epoch,
                        &VerifyParams::default(),
                        Arc::new(VerifiedDigestCache::new_empty()),
                    );

                    match res {
                        Ok(()) if !is_signer => {
                            output.sig_verify_result = format!(
                                "The signature is valid, but {address} is not the sender or gas \
                                 owner of this transaction. It counts only if {address} is an \
                                 address alias of one of them."
                            )
                        }
                        Ok(()) => output.sig_verify_result = "OK".to_string(),
                        Err(e) => output.sig_verify_result = format!("{:?}", e),
                    };
                };

                CommandOutput::DecodeMultiSig(output)
            }

            KeyToolCommand::DecodeOrVerifyTx {
                tx_bytes,
                sig,
                cur_epoch,
            } => {
                let tx_bytes = Base64::decode(&tx_bytes)
                    .map_err(|e| anyhow!("Invalid base64 key: {:?}", e))?;
                let tx_data: TransactionData = bcs::from_bytes(&tx_bytes)?;
                match sig {
                    None => CommandOutput::DecodeOrVerifyTx(DecodeOrVerifyTxOutput {
                        tx: tx_data,
                        result: None,
                    }),
                    Some(s) => {
                        let res = s.verify_authenticator(
                            &IntentMessage::new(Intent::sui_transaction(), tx_data.clone()),
                            tx_data.sender(),
                            cur_epoch,
                            &VerifyParams::default(),
                            Arc::new(VerifiedDigestCache::new_empty()),
                        );
                        CommandOutput::DecodeOrVerifyTx(DecodeOrVerifyTxOutput {
                            tx: tx_data,
                            result: Some(res),
                        })
                    }
                }
            }
            KeyToolCommand::Decrypt => {
                let keystore = file_keystore(&mut context.config.keystore)?;
                ensure!(
                    keystore.is_encrypted(),
                    "The keystore at {} is not encrypted",
                    display_path(keystore)
                );
                keystore.decrypt().await?;
                CommandOutput::KeystoreEncryption(KeystoreEncryption::new(keystore))
            }
            KeyToolCommand::Encrypt => {
                let keystore = file_keystore(&mut context.config.keystore)?;
                ensure!(
                    !keystore.is_encrypted(),
                    "The keystore at {} is already encrypted. Use `sui keytool change-password` \
                     to change its password",
                    display_path(keystore)
                );
                let password =
                    read_new_password("Password for the keystore:", KEYSTORE_PASSWORD_ENV_VAR)?;
                keystore.encrypt(&password).await?;
                CommandOutput::KeystoreEncryption(KeystoreEncryption::new(keystore))
            }
            KeyToolCommand::Generate {
                key_scheme,
                derivation_path,
                word_length,
            } => match key_scheme {
                SignatureScheme::BLS12381 => {
                    let (sui_address, kp) = get_authority_key_pair();
                    let file_name = format!("bls-{sui_address}.key");
                    write_authority_keypair_to_file(&kp, file_name)?;
                    CommandOutput::Generate(Key {
                        alias: None,
                        sui_address,
                        public_base64_key: kp.public().encode_base64(),
                        key_scheme: key_scheme.to_string(),
                        flag: SignatureScheme::BLS12381.flag(),
                        mnemonic: None,
                        peer_id: None,
                    })
                }
                _ => {
                    let (sui_address, skp, _scheme, phrase) =
                        generate_new_key(key_scheme, derivation_path, word_length)?;
                    let file = format!("{sui_address}.key");
                    write_keypair_to_file(&skp, file)?;
                    let mut key = Key::from(&skp);
                    key.mnemonic = Some(phrase);
                    CommandOutput::Generate(key)
                }
            },

            KeyToolCommand::Import {
                alias,
                input_string,
                key_scheme,
                derivation_path,
            } => {
                if Hex::decode(&input_string).is_ok() {
                    return Err(anyhow!(
                        "Sui Keystore and Sui Wallet no longer support importing
                    private key as Hex, if you are sure your private key is encoded in Hex, use
                    `sui keytool convert $HEX` to convert first then import the Bech32 encoded
                    private key starting with `suiprivkey`."
                    ));
                }

                match SuiKeyPair::decode(&input_string) {
                    Ok(skp) => {
                        info!("Importing Bech32 encoded private key to keystore");
                        let mut key = Key::from(&skp);
                        context.config.keystore.import(alias.clone(), skp).await?;

                        let alias = match alias {
                            Some(x) => x,
                            None => context.config.keystore.get_alias(&key.sui_address)?,
                        };

                        key.alias = Some(alias);
                        CommandOutput::Import(key)
                    }
                    Err(_) => {
                        info!("Importing mneomonics to keystore");
                        let sui_address = context
                            .config
                            .keystore
                            .import_from_mnemonic(
                                &input_string,
                                key_scheme,
                                derivation_path,
                                alias.clone(),
                            )
                            .await?;
                        let skp = context.config.keystore.export(&sui_address)?;
                        let mut key = Key::from(skp);

                        let alias = match alias {
                            Some(x) => x,
                            None => context.config.keystore.get_alias(&key.sui_address)?,
                        };

                        key.alias = Some(alias);
                        CommandOutput::Import(key)
                    }
                }
            }
            KeyToolCommand::Export { key_identity } => {
                let address = context.config.keystore.get_by_identity(&key_identity)?;
                let skp = context.config.keystore.export(&address)?;
                let mut key = Key::from(skp);
                key.alias = context.config.keystore.get_alias(&key.sui_address).ok();
                let key = ExportedKey {
                    exported_private_key: skp
                        .encode()
                        .map_err(|_| anyhow!("Cannot decode keypair"))?,
                    key,
                };
                CommandOutput::Export(key)
            }
            KeyToolCommand::List { sort_by_alias } => {
                let external_keys = context
                    .config
                    .external_keys
                    .as_ref()
                    .map(|k| k.entries())
                    .unwrap_or_default()
                    .into_iter();

                let mut keys: Vec<Key> = context
                    .config
                    .keystore
                    .entries()
                    .into_iter()
                    .chain(external_keys)
                    .map(|pk| {
                        let mut key = Key::from(pk);
                        key.alias = context.config.keystore.get_alias(&key.sui_address).ok();
                        key
                    })
                    .collect::<Vec<Key>>();
                if sort_by_alias {
                    keys.sort_unstable();
                }
                CommandOutput::List(keys)
            }

            KeyToolCommand::LoadKeypair { file } => {
                let output = match read_keypair_from_file(&file) {
                    Ok(keypair) => {
                        // Account keypair is encoded with the key scheme flag {},
                        // and network and worker keypair are not.
                        let network_worker_keypair = match &keypair {
                            SuiKeyPair::Ed25519(kp) => kp.encode_base64(),
                            SuiKeyPair::Secp256k1(kp) => kp.encode_base64(),
                            SuiKeyPair::Secp256r1(kp) => kp.encode_base64(),
                            SuiKeyPair::MLDSA65(kp) => kp.encode_base64(),
                        };
                        KeypairData {
                            account_keypair: keypair.encode_base64(),
                            network_keypair: Some(network_worker_keypair.clone()),
                            worker_keypair: Some(network_worker_keypair),
                            key_scheme: keypair.public().scheme().to_string(),
                        }
                    }
                    Err(_) => {
                        // Authority keypair file is not stored with the flag, it will try read as BLS keypair..
                        match read_authority_keypair_from_file(&file) {
                            Ok(keypair) => KeypairData {
                                account_keypair: keypair.encode_base64(),
                                network_keypair: None,
                                worker_keypair: None,
                                key_scheme: SignatureScheme::BLS12381.to_string(),
                            },
                            Err(e) => {
                                return Err(anyhow!(format!(
                                    "Failed to read keypair at path {:?} err: {:?}",
                                    file, e
                                )));
                            }
                        }
                    }
                };
                CommandOutput::LoadKeypair(output)
            }

            KeyToolCommand::MultiSigAddress {
                threshold,
                pks,
                weights,
            } => {
                let multisig_pk = MultiSigPublicKey::new(pks.clone(), weights.clone(), threshold)?;
                let address: SuiAddress = (&multisig_pk).into();
                let mut output = MultiSigAddress {
                    multisig_address: address.to_string(),
                    multisig: vec![],
                };

                for (pk, w) in pks.into_iter().zip_debug_eq(weights) {
                    output.multisig.push(MultiSigOutput {
                        address: Into::<SuiAddress>::into(&pk),
                        public_base64_key: pk.encode_base64(),
                        weight: w,
                    });
                }
                CommandOutput::MultiSigAddress(output)
            }

            KeyToolCommand::MultiSigCombinePartialSig {
                sigs,
                pks,
                weights,
                threshold,
            } => {
                let multisig_pk = MultiSigPublicKey::new(pks, weights, threshold)?;
                let address: SuiAddress = (&multisig_pk).into();
                let multisig = MultiSig::combine(sigs, multisig_pk)?;
                let generic_sig: GenericSignature = multisig.into();
                let multisig_serialized = generic_sig.encode_base64();
                CommandOutput::MultiSigCombinePartialSig(MultiSigCombinePartialSig {
                    multisig_address: address,
                    multisig_parsed: generic_sig,
                    multisig_serialized,
                })
            }

            KeyToolCommand::MultiSigCombinePartialSigLegacy {
                sigs,
                pks,
                weights,
                threshold,
            } => {
                let multisig_pk_legacy =
                    MultiSigPublicKeyLegacy::new(pks.clone(), weights.clone(), threshold)?;
                let multisig_pk = MultiSigPublicKey::new(pks, weights, threshold)?;
                let address: SuiAddress = (&multisig_pk).into();
                let multisig = MultiSigLegacy::combine(sigs, multisig_pk_legacy)?;
                let generic_sig: GenericSignature = multisig.into();
                let multisig_legacy_serialized = generic_sig.encode_base64();

                CommandOutput::MultiSigCombinePartialSigLegacy(
                    MultiSigCombinePartialSigLegacyOutput {
                        multisig_address: address,
                        multisig_legacy_parsed: generic_sig,
                        multisig_legacy_serialized,
                    },
                )
            }

            KeyToolCommand::Show { file } => {
                let res = read_keypair_from_file(&file);
                match res {
                    Ok(skp) => {
                        let key = Key::from(&skp);
                        CommandOutput::Show(key)
                    }
                    Err(_) => match read_authority_keypair_from_file(&file) {
                        Ok(keypair) => {
                            let public_base64_key = keypair.public().encode_base64();
                            CommandOutput::Show(Key {
                                alias: None, // alias does not get stored in key files
                                sui_address: (keypair.public()).into(),
                                public_base64_key,
                                key_scheme: SignatureScheme::BLS12381.to_string(),
                                flag: SignatureScheme::BLS12381.flag(),
                                peer_id: None,
                                mnemonic: None,
                            })
                        }
                        Err(e) => CommandOutput::Error(format!(
                            "Failed to read keypair at path {:?}, err: {e}",
                            file
                        )),
                    },
                }
            }

            KeyToolCommand::Sign {
                address,
                data,
                intent,
            } => {
                let address = context.get_identity_address(Some(address))?;
                let intent = intent.unwrap_or_else(Intent::sui_transaction);
                let intent_clone = intent.clone();
                let msg: TransactionData =
                    bcs::from_bytes(&Base64::decode(&data).map_err(|e| {
                        anyhow!("Cannot deserialize data as TransactionData {:?}", e)
                    })?)?;
                let intent_msg = IntentMessage::new(intent, msg);
                let raw_intent_msg: String = Base64::encode(bcs::to_bytes(&intent_msg)?);
                let mut hasher = DefaultHash::default();
                bcs::serialize_into(&mut hasher, &intent_msg)?;
                let digest = hasher.finalize().digest;
                let sui_signature = context
                    .sign_secure(&address.into(), &intent_msg.value, intent_msg.intent)
                    .await?;
                CommandOutput::Sign(SignData {
                    sui_address: address,
                    raw_tx_data: data,
                    intent: intent_clone,
                    raw_intent_msg,
                    digest: Base64::encode(digest),
                    sui_signature: sui_signature.encode_base64(),
                })
            }

            KeyToolCommand::SignKMS {
                data,
                keyid,
                intent,
                base64pk,
            } => {
                // Currently only supports secp256k1 keys
                let pk_owner = PublicKey::decode_base64(&base64pk)
                    .map_err(|e| anyhow!("Invalid base64 key: {:?}", e))?;
                let address_owner = SuiAddress::from(&pk_owner);
                info!("Address For Corresponding KMS Key: {}", address_owner);
                info!("Raw tx_bytes to execute: {}", data);
                let intent = intent.unwrap_or_else(Intent::sui_transaction);
                info!("Intent: {:?}", intent);
                let msg: TransactionData =
                    bcs::from_bytes(&Base64::decode(&data).map_err(|e| {
                        anyhow!("Cannot deserialize data as TransactionData {:?}", e)
                    })?)?;
                let intent_msg = IntentMessage::new(intent, msg);
                info!(
                    "Raw intent message: {:?}",
                    Base64::encode(bcs::to_bytes(&intent_msg)?)
                );
                let mut hasher = DefaultHash::default();
                bcs::serialize_into(&mut hasher, &intent_msg)?;
                let digest = hasher.finalize().digest;
                info!("Digest to sign: {:?}", Base64::encode(digest));

                // Set up the KMS client in default region.
                let config = aws_config::load_from_env().await;
                let kms = KmsClient::new(&config);

                // Sign the message, normalize the signature and then compacts it
                // serialize_compact is loaded as bytes for Secp256k1Signature
                let response = kms
                    .sign()
                    .key_id(keyid)
                    .message_type(MessageType::Raw)
                    .message(Blob::new(digest))
                    .signing_algorithm(SigningAlgorithmSpec::EcdsaSha256)
                    .send()
                    .await?;
                let sig_bytes_der = response
                    .signature
                    .expect("Requires Asymmetric Key Generated in KMS");

                let mut external_sig = Secp256k1Sig::from_der(sig_bytes_der.as_ref())?;
                external_sig.normalize_s();
                let sig_compact = external_sig.serialize_compact();

                let mut serialized_sig = vec![SignatureScheme::Secp256k1.flag()];
                serialized_sig.extend_from_slice(&sig_compact);
                serialized_sig.extend_from_slice(pk_owner.as_ref());
                let serialized_sig = Base64::encode(&serialized_sig);
                CommandOutput::SignKMS(SerializedSig {
                    serialized_sig_base64: serialized_sig,
                })
            }

            KeyToolCommand::Unpack { keypair } => {
                let keypair = SuiKeyPair::decode_base64(&keypair)
                    .map_err(|_| anyhow!("Invalid Base64 encode keypair"))?;

                let key = Key::from(&keypair);
                let path_str = format!("{}.key", key.sui_address).to_lowercase();
                let path = Path::new(&path_str);
                let out_str = format!(
                    "address: {}\nkeypair: {}\nflag: {}",
                    key.sui_address,
                    keypair.encode_base64(),
                    key.flag
                );
                fs::write(path, out_str).unwrap();
                CommandOutput::Show(key)
            }

            KeyToolCommand::ZkLoginInsecureSignPersonalMessage { data, max_epoch } => {
                let msg = PersonalMessage {
                    message: data.as_bytes().to_vec(),
                };
                let sub = "1";
                let user_salt = "1";
                let intent_msg = IntentMessage::new(Intent::personal_message(), msg.clone());

                // set up keypair, nonce with max_epoch
                let skp =
                    SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])));
                let jwt_randomness = BigUint::from_bytes_be(&[0; 32]).to_string();
                let mut eph_pk_bytes = vec![0x00];
                eph_pk_bytes.extend(skp.public().as_ref());
                let kp_bigint = BigUint::from_bytes_be(&eph_pk_bytes).to_string();
                let nonce = get_nonce(&eph_pk_bytes, max_epoch, &jwt_randomness).unwrap();

                // call test issuer to get jwt token.
                let client = reqwest::Client::new();
                let parsed_token = get_test_issuer_jwt_token(
                    &client,
                    &nonce,
                    &OIDCProvider::TestIssuer.get_config().iss,
                    sub,
                )
                .await
                .unwrap()
                .jwt;

                // call prover-dev for zklogin inputs
                let reader = get_proof(
                    &parsed_token,
                    max_epoch,
                    &jwt_randomness,
                    &kp_bigint,
                    user_salt,
                    "https://prover-dev.mystenlabs.com/v1",
                )
                .await
                .unwrap();
                let (_, aud, _) = parse_and_validate_jwt(&parsed_token).unwrap();
                let address_seed = gen_address_seed(user_salt, "sub", sub, &aud).unwrap();
                let zk_login_inputs =
                    ZkLoginInputs::from_reader(reader, &address_seed.to_string()).unwrap();
                let pk = PublicKey::ZkLogin(
                    ZkLoginPublicIdentifier::new(
                        zk_login_inputs.get_iss(),
                        zk_login_inputs.get_address_seed(),
                    )
                    .unwrap(),
                );
                let address = SuiAddress::from(&pk);
                // sign with ephemeral key and combine with zklogin inputs to generic signature
                let s = Signature::new_secure(&intent_msg, &skp);
                let sig = GenericSignature::ZkLoginAuthenticator(ZkLoginAuthenticator::new(
                    zk_login_inputs,
                    max_epoch,
                    s,
                ));
                CommandOutput::ZkLoginInsecureSignPersonalMessage(
                    ZkLoginInsecureSignPersonalMessage {
                        sig: Base64::encode(sig.as_bytes()),
                        bytes: Base64::encode(data.as_bytes()),
                        address: address.to_string(),
                    },
                )
            }
            KeyToolCommand::ZkLoginSignAndExecuteTx {
                max_epoch,
                network,
                fixed,
                test_multisig,
                sign_with_sk,
            } => {
                let skp = if fixed {
                    SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut StdRng::from_seed([0; 32])))
                } else {
                    SuiKeyPair::Ed25519(Ed25519KeyPair::generate(&mut rand::thread_rng()))
                };
                println!("Ephemeral keypair: {:?}", skp.encode());
                let pk = skp.public();
                let ephemeral_key_identifier: SuiAddress = (&skp.public()).into();
                println!("Ephemeral key identifier: {ephemeral_key_identifier}");
                context.config.keystore.import(None, skp).await?;

                let mut eph_pk_bytes = vec![pk.flag()];
                eph_pk_bytes.extend(pk.as_ref());
                let kp_bigint = BigUint::from_bytes_be(&eph_pk_bytes);
                println!("Ephemeral pubkey (BigInt): {:?}", kp_bigint);

                let jwt_randomness = if fixed {
                    "100681567828351849884072155819400689117".to_string()
                } else {
                    let random_bytes = rand::thread_rng().r#gen::<[u8; 16]>();
                    let jwt_random_bytes = BigUint::from_bytes_be(&random_bytes);
                    jwt_random_bytes.to_string()
                };
                println!("Jwt randomness: {jwt_randomness}");
                let url = get_oidc_url(
                    OIDCProvider::Google,
                    &eph_pk_bytes,
                    max_epoch,
                    "25769832374-famecqrhe2gkebt5fvqms2263046lj96.apps.googleusercontent.com",
                    "https://sui.io/",
                    &jwt_randomness,
                )?;
                let url_2 = get_oidc_url(
                    OIDCProvider::Twitch,
                    &eph_pk_bytes,
                    max_epoch,
                    "rs1bh065i9ya4ydvifixl4kss0uhpt",
                    "https://sui.io/",
                    &jwt_randomness,
                )?;
                let url_3 = get_oidc_url(
                    OIDCProvider::Facebook,
                    &eph_pk_bytes,
                    max_epoch,
                    "233307156352917",
                    "https://sui.io/",
                    &jwt_randomness,
                )?;
                let url_4 = get_oidc_url(
                    OIDCProvider::Kakao,
                    &eph_pk_bytes,
                    max_epoch,
                    "aa6bddf393b54d4e0d42ae0014edfd2f",
                    "https://sui.io/",
                    &jwt_randomness,
                )?;
                let url_5 = get_token_exchange_url(
                    OIDCProvider::Kakao,
                    "aa6bddf393b54d4e0d42ae0014edfd2f",
                    "https://sui.io/",
                    "$YOUR_AUTH_CODE",
                    "", // not needed
                )?;
                let url_6 = get_oidc_url(
                    OIDCProvider::Apple,
                    &eph_pk_bytes,
                    max_epoch,
                    "nl.digkas.wallet.client",
                    "https://sui.io/",
                    &jwt_randomness,
                )?;
                let url_7 = get_oidc_url(
                    OIDCProvider::Slack,
                    &eph_pk_bytes,
                    max_epoch,
                    "2426087588661.5742457039348",
                    "https://sui.io/",
                    &jwt_randomness,
                )?;
                let url_8 = get_token_exchange_url(
                    OIDCProvider::Slack,
                    "2426087588661.5742457039348",
                    "https://sui.io/",
                    "$YOUR_AUTH_CODE",
                    "39b955a118f2f21110939bf3dff1de90",
                )?;
                let url_9 = get_oidc_url(
                    OIDCProvider::AwsTenant((
                        "us-east-1".to_string(),
                        "zklogin-example".to_string(),
                    )),
                    &eph_pk_bytes,
                    max_epoch,
                    "6c56t7re6ekgmv23o7to8r0sic",
                    "https://www.sui.io/",
                    &jwt_randomness,
                )?;
                let url_10 = get_oidc_url(
                    OIDCProvider::Microsoft,
                    &eph_pk_bytes,
                    max_epoch,
                    "2e3e87cb-bf24-4399-ab98-48343d457124",
                    "https://www.sui.io",
                    &jwt_randomness,
                )?;
                let url_11 = get_oidc_url(
                    OIDCProvider::KarrierOne,
                    &eph_pk_bytes,
                    max_epoch,
                    "kns-dev",
                    "https://sui.io/", // placeholder
                    &jwt_randomness,
                )?;
                let url_12 = get_oidc_url(
                    OIDCProvider::Credenza3,
                    &eph_pk_bytes,
                    max_epoch,
                    "65954ec5d03dba0198ac343a",
                    "https://example.com/callback",
                    &jwt_randomness,
                )?;
                let url_14 = get_oidc_url(
                    OIDCProvider::Arden,
                    &eph_pk_bytes,
                    max_epoch,
                    "2e3i87cb-bf24-4399-ab98-48343d457124",
                    "https://www.sui.io",
                    &jwt_randomness,
                )?;
                let url_15 = get_oidc_url(
                    OIDCProvider::AwsTenant(("eu-west-3".to_string(), "trace".to_string())),
                    &eph_pk_bytes,
                    max_epoch,
                    "trace-dev",
                    "https://trace.fan",
                    &jwt_randomness,
                )?;
                let url_16 = get_oidc_url(
                    OIDCProvider::EveFrontier,
                    &eph_pk_bytes,
                    max_epoch,
                    "583ebc6d-abd8-4057-8c77-78405628e42d",
                    "https://www.sui.io",
                    &jwt_randomness,
                )?;
                let url_17 = get_oidc_url(
                    OIDCProvider::TestEveFrontier,
                    &eph_pk_bytes,
                    max_epoch,
                    "c8815001-f950-4147-905e-4833d904cd38",
                    "https://www.sui.io",
                    &jwt_randomness,
                )?;
                let url_18 = get_oidc_url(
                    OIDCProvider::AwsTenant(("ap-southeast-1".to_string(), "decot".to_string())),
                    &eph_pk_bytes,
                    max_epoch,
                    "42e9pih2409ktfhmkmo2ipup2h",
                    "https://www.sui.io",
                    &jwt_randomness,
                )?;
                let url_19 = get_oidc_url(
                    OIDCProvider::AwsTenant(("eu-north-1".to_string(), "gammaprime".to_string())),
                    &eph_pk_bytes,
                    max_epoch,
                    "gammaprime-dev",
                    "https://www.sui.io/",
                    &jwt_randomness,
                )?;
                let url_20 = get_oidc_url(
                    OIDCProvider::AwsTenant((
                        "eu-north-1".to_string(),
                        "test-gammaprime".to_string(),
                    )),
                    &eph_pk_bytes,
                    max_epoch,
                    "test-gammaprime-dev",
                    "https://www.sui.io/",
                    &jwt_randomness,
                )?;
                // This is only for CLI testing. If frontend apps will be built, no need to add anything here.
                println!("Visit URL (Google): {url}");
                println!("Visit URL (Twitch): {url_2}");
                println!("Visit URL (Facebook): {url_3}");
                println!("Visit URL (Kakao): {url_4}");
                println!("Token exchange URL (Kakao): {url_5}");
                println!("Visit URL (Apple): {url_6}");
                println!("Visit URL (Slack): {url_7}");
                println!("Token exchange URL (Slack): {url_8}");

                println!("Visit URL (AWS): {url_9}");
                println!("Visit URL (Microsoft): {url_10}");
                println!("Visit URL (KarrierOne): {url_11}");
                println!("Visit URL (Credenza3): {url_12}");
                println!("Visit URL (Arden): {url_14}");
                println!("Visit URL (AWS - Trace): {url_15}");
                println!("Visit URL (EveFrontier): {url_16}");
                println!("Visit URL (TestEveFrontier): {url_17}");
                println!("Visit URL (AWS - Decot): {url_18}");
                println!("Visit URL (AWS - Gamma Prime): {url_19}");
                println!("Visit URL (AWS - Test Gamma Prime): {url_20}");
                println!(
                    "Finish login and paste the entire URL here (e.g. https://sui.io/#id_token=...):"
                );

                let parsed_token = read_cli_line()?;
                let tx_digest = perform_zk_login_test_tx(
                    &parsed_token,
                    max_epoch,
                    &jwt_randomness,
                    &kp_bigint.to_string(),
                    ephemeral_key_identifier,
                    &mut context.config.keystore,
                    &network,
                    test_multisig,
                    sign_with_sk,
                )
                .await?;
                CommandOutput::ZkLoginSignAndExecuteTx(ZkLoginSignAndExecuteTx { tx_digest })
            }
            KeyToolCommand::ZkLoginEnterToken {
                parsed_token,
                max_epoch,
                jwt_randomness,
                kp_bigint,
                ephemeral_key_identifier,
                network,
                test_multisig,
                sign_with_sk,
            } => {
                let tx_digest = perform_zk_login_test_tx(
                    &parsed_token,
                    max_epoch,
                    &jwt_randomness,
                    &kp_bigint,
                    ephemeral_key_identifier,
                    &mut context.config.keystore,
                    &network,
                    test_multisig,
                    sign_with_sk,
                )
                .await?;
                CommandOutput::ZkLoginSignAndExecuteTx(ZkLoginSignAndExecuteTx { tx_digest })
            }

            KeyToolCommand::ZkLoginSigVerify {
                sig,
                bytes,
                intent_scope,
                cur_epoch,
                network,
            } => {
                match GenericSignature::from_bytes(
                    &Base64::decode(&sig).map_err(|e| anyhow!("Invalid base64 sig: {:?}", e))?,
                )? {
                    GenericSignature::ZkLoginAuthenticator(zk) => {
                        if bytes.is_none() || cur_epoch.is_none() {
                            return Ok(CommandOutput::ZkLoginSigVerify(ZkLoginSigVerifyResponse {
                                data: None,
                                parsed: serde_json::to_string(&zk)?,
                                iss: zk.inputs.get_iss().to_owned(),
                                kid: zk.inputs.get_kid().to_owned(),
                                address_seed: zk.inputs.get_address_seed().to_string(),
                                res: None,
                                jwks: None,
                            }));
                        }

                        let client = reqwest::Client::new();
                        let provider = OIDCProvider::from_iss(zk.get_iss())
                            .map_err(|_| anyhow!("Invalid iss"))?;
                        let jwks = fetch_jwks(&provider, &client, true).await?;
                        let parsed: ImHashMap<JwkId, JWK> = jwks.clone().into_iter().collect();
                        let env = match network.as_str() {
                            "devnet" | "localnet" => ZkLoginEnv::Test,
                            "mainnet" | "testnet" => ZkLoginEnv::Prod,
                            _ => return Err(anyhow!("Invalid network")),
                        };
                        let verify_params = VerifyParams::new(
                            parsed,
                            vec![],
                            env,
                            1, // migration mode, try v2 then v1
                            true,
                            true,
                            true,
                            Some(2),
                            true,
                            true,
                        );

                        let (serialized, res) = match IntentScope::try_from(intent_scope)
                            .map_err(|_| anyhow!("Invalid scope"))?
                        {
                            IntentScope::TransactionData => {
                                let tx_data: TransactionData = bcs::from_bytes(
                                    &Base64::decode(&bytes.unwrap())
                                        .map_err(|e| anyhow!("Invalid base64 tx data: {:?}", e))?,
                                )?;

                                let sig = GenericSignature::ZkLoginAuthenticator(zk.clone());
                                let res = sig.verify_authenticator(
                                    &IntentMessage::new(Intent::sui_transaction(), tx_data.clone()),
                                    tx_data.execution_parts().1,
                                    cur_epoch.unwrap(),
                                    &verify_params,
                                    Arc::new(VerifiedDigestCache::new_empty()),
                                );
                                (serde_json::to_string(&tx_data)?, res)
                            }
                            IntentScope::PersonalMessage => {
                                let data = PersonalMessage {
                                    message: Base64::decode(&bytes.unwrap()).map_err(|e| {
                                        anyhow!("Invalid base64 personal message data: {:?}", e)
                                    })?,
                                };

                                let sig = GenericSignature::ZkLoginAuthenticator(zk.clone());
                                let res = sig.verify_authenticator(
                                    &IntentMessage::new(Intent::personal_message(), data.clone()),
                                    (&zk).try_into()?,
                                    cur_epoch.unwrap(),
                                    &verify_params,
                                    Arc::new(VerifiedDigestCache::new_empty()),
                                );
                                (serde_json::to_string(&data)?, res)
                            }
                            _ => return Err(anyhow!("Invalid intent scope")),
                        };
                        CommandOutput::ZkLoginSigVerify(ZkLoginSigVerifyResponse {
                            data: Some(serialized),
                            parsed: serde_json::to_string(&zk)?,
                            iss: zk.inputs.get_iss().to_owned(),
                            kid: zk.inputs.get_kid().to_owned(),
                            address_seed: zk.inputs.get_address_seed().to_string(),
                            jwks: Some(serde_json::to_string(&jwks)?),
                            res: Some(res),
                        })
                    }
                    _ => CommandOutput::Error("Not a zkLogin signature".to_string()),
                }
            }
        })
    }
}

impl From<&SuiKeyPair> for Key {
    fn from(skp: &SuiKeyPair) -> Self {
        Key::from(skp.public())
    }
}

impl From<PublicKey> for Key {
    fn from(pk: PublicKey) -> Self {
        Key {
            alias: None, // this is retrieved later
            sui_address: SuiAddress::from(&pk),
            public_base64_key: pk.encode_base64(),
            key_scheme: pk.scheme().to_string(),
            mnemonic: None,
            flag: pk.flag(),
            peer_id: anemo_styling(&pk),
        }
    }
}

impl Key {
    pub(crate) fn with_mnemonic(mut self, mnemonic: Option<String>) -> Self {
        self.mnemonic = mnemonic;
        self
    }
}

impl Display for CommandOutput {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            CommandOutput::Alias(update) => {
                write!(
                    formatter,
                    "Old alias {} was updated to {}",
                    update.old_alias, update.new_alias
                )
            }
            // Sign needs to be manually built because we need to wrap the very long
            // rawTxData string and rawIntentMsg strings into multiple rows due to
            // their lengths, which we cannot do with a JsonTable
            CommandOutput::Sign(data) => {
                let intent_table = json_to_table(&json!(&data.intent))
                    .with(tabled::settings::Style::rounded().horizontals([]))
                    .to_string();

                let sui_signature = if uses_mldsa65(&data.sui_signature) {
                    abbreviate(&data.sui_signature, "signature")
                } else {
                    data.sui_signature.clone()
                };

                let mut builder = Builder::default();
                builder
                    .set_header([
                        "suiSignature",
                        "digest",
                        "rawIntentMsg",
                        "intent",
                        "rawTxData",
                        "suiAddress",
                    ])
                    .push_record([
                        &sui_signature,
                        &data.digest,
                        &data.raw_intent_msg,
                        &intent_table,
                        &data.raw_tx_data,
                        &data.sui_address.to_string(),
                    ]);
                let mut table = builder.build();
                table.with(Rotate::Left);
                table.with(tabled::settings::Style::rounded().horizontals([]));
                table.with(Modify::new(Rows::new(0..)).with(Width::wrap(160).keep_words()));
                write!(formatter, "{}", table)
            }
            _ => {
                let mut json_obj = json![self];
                abbreviate_mldsa65(&mut json_obj);
                let mut table = json_to_table(&json_obj);
                let style = tabled::settings::Style::rounded().horizontals([]);
                table.with(style);
                table.array_orientation(Orientation::Column);
                write!(formatter, "{}", table)
            }
        }
    }
}

// A base64 ML-DSA-65 public key is 2,604 chars vs. 44 for Ed25519, and a signature is 4,412
// vs. 88. In the table the cell wraps into many lines and every other cell in the row is padded
// to match, so for that scheme the pretty view shows only the ends. `--json` shows all of it.
const ABBREVIATED_EDGE: usize = 16;

fn abbreviate(encoded: &str, what: &str) -> String {
    format!(
        "{}...{} ({} chars, add --json for the full {what})",
        &encoded[..ABBREVIATED_EDGE],
        &encoded[encoded.len() - ABBREVIATED_EDGE..],
        encoded.len()
    )
}

/// Whether a serialized signature is an ML-DSA-65 one, or a multisig with an ML-DSA-65 member.
fn uses_mldsa65(serialized_sig: &str) -> bool {
    match GenericSignature::decode_base64(serialized_sig) {
        Ok(GenericSignature::MultiSig(multisig)) => multisig.uses_mldsa65(),
        Ok(GenericSignature::MultiSigLegacy(multisig)) => multisig.uses_mldsa65(),
        Ok(sig) => sig.is_mldsa65(),
        Err(_) => false,
    }
}

pub(crate) fn abbreviate_mldsa65(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            let mldsa65_key = map
                .get("publicBase64Key")
                .and_then(|pk| pk.as_str())
                .is_some_and(|pk| {
                    matches!(PublicKey::decode_base64(pk), Ok(PublicKey::MLDSA65(_)))
                });
            for (key, inner) in map.iter_mut() {
                let serde_json::Value::String(encoded) = inner else {
                    abbreviate_mldsa65(inner);
                    continue;
                };
                match key.as_str() {
                    "publicBase64Key" if mldsa65_key => *encoded = abbreviate(encoded, "key"),
                    // The signature of a multisig member, next to the member's public key.
                    "sigBase64" if mldsa65_key => *encoded = abbreviate(encoded, "signature"),
                    "multisigParsed"
                    | "multisigSerialized"
                    | "multisigLegacyParsed"
                    | "multisigLegacySerialized"
                        if uses_mldsa65(encoded) =>
                    {
                        *encoded = abbreviate(encoded, "signature")
                    }
                    _ => {}
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(abbreviate_mldsa65),
        _ => {}
    }
}

impl CommandOutput {
    pub fn print(&self, pretty: bool) {
        let line = if pretty {
            format!("{self}")
        } else {
            format!("{:?}", self)
        };
        // Log line by line
        for line in line.lines() {
            // Logs write to a file on the side.  Print to stdout and also log to file, for tests to pass.
            println!("{line}");
            info!("{line}")
        }
    }
}

// when --json flag is used, any output result is transformed into a JSON pretty string and sent to std output
impl Debug for CommandOutput {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match serde_json::to_string_pretty(self) {
            Ok(json) => write!(f, "{json}"),
            Err(err) => write!(f, "Error serializing JSON: {err}"),
        }
    }
}

/// Converts legacy formatted private key to 33 bytes bech32 encoded private key or vice versa.
/// It can handle:
/// 1) Hex encoded 32 byte private key (assumes scheme is Ed25519), this is the legacy wallet format
/// 2) Base64 encoded 32 bytes private key (assumes scheme is Ed25519)
/// 3) Base64 encoded 33 bytes private key with flag.
/// 4) Bech32 encoded 33 bytes private key with flag.
fn convert_private_key_to_bech32(value: String) -> Result<ConvertOutput, anyhow::Error> {
    let skp = match SuiKeyPair::decode(&value) {
        Ok(s) => s,
        Err(_) => match Hex::decode(&value) {
            Ok(decoded) => {
                if decoded.len() != 32 {
                    return Err(anyhow!(format!(
                        "Invalid private key length, expected 32 but got {}",
                        decoded.len()
                    )));
                }
                SuiKeyPair::Ed25519(Ed25519KeyPair::from_bytes(&decoded)?)
            }
            Err(_) => match SuiKeyPair::decode_base64(&value) {
                Ok(skp) => skp,
                Err(_) => match Ed25519KeyPair::decode_base64(&value) {
                    Ok(kp) => SuiKeyPair::Ed25519(kp),
                    Err(_) => return Err(anyhow!("Invalid private key encoding")),
                },
            },
        },
    };

    Ok(ConvertOutput {
        bech32_with_flag: skp.encode().map_err(|_| anyhow!("Cannot encode keypair"))?,
        base64_with_flag: skp.encode_base64(),
        hex_without_flag: Hex::encode(&skp.to_bytes()[1..]),
        scheme: skp.public().scheme().to_string(),
    })
}

fn anemo_styling(pk: &PublicKey) -> Option<String> {
    if let PublicKey::Ed25519(public_key) = pk {
        Some(anemo::PeerId(public_key.0).to_string())
    } else {
        None
    }
}

impl KeystoreEncryption {
    fn new(keystore: &FileBasedKeystore) -> Self {
        Self {
            keystore_path: keystore.path().map(Path::to_path_buf),
            encrypted: keystore.is_encrypted(),
        }
    }
}

/// Asks for the password of an encrypted keystore, given the message to show. It returns
/// `Ok(None)` if stdin or stderr is not a terminal. The `sui` binary registers it with
/// [`sui_keys::encryption::set_password_prompt`].
pub fn prompt_for_keystore_password(message: &str) -> Result<Option<String>, anyhow::Error> {
    if !is_interactive() {
        return Ok(None);
    }
    match password_prompt(message).prompt() {
        Ok(password) => Ok(Some(password)),
        Err(InquireError::NotTTY) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Reads a new keystore password from the environment variable `env_var` or, if it is not set,
/// asks for it twice with `message`.
fn read_new_password(message: &str, env_var: &str) -> Result<Zeroizing<String>, anyhow::Error> {
    if let Some(password) = password_from_env(env_var)? {
        // A value read from a file can end with a line break, which the password prompt cannot
        // accept, so a password with one could only ever be entered through the environment.
        ensure!(
            !password.contains(['\n', '\r']),
            "The password in {env_var} contains a line break, which cannot be typed at the \
             password prompt. Remove the line break from {env_var}"
        );
        return Ok(password);
    }
    ensure!(
        is_interactive(),
        "Set the {env_var} environment variable to the new password, or run the command in an \
         interactive terminal"
    );
    // The confirmation of `inquire::Password` keeps the hidden first answer after a mismatch, so
    // a password typed again is appended to it. Separate prompts start empty.
    for _ in 0..MAX_NEW_PASSWORD_ATTEMPTS {
        let password = Zeroizing::new(
            password_prompt(message)
                .with_validator(inquire::required!("The password cannot be empty."))
                .with_help_message(
                    "If you lose this password, you can recover the keys only from their \
                     recovery phrases",
                )
                .prompt()?,
        );
        let confirmation =
            Zeroizing::new(password_prompt("Enter the same password again:").prompt()?);
        if password == confirmation {
            return Ok(password);
        }
        eprintln!("The passwords don't match.");
    }
    bail!("The passwords don't match")
}

/// Returns a prompt that does not show the password as it is typed and does not ask for it twice.
fn password_prompt(message: &str) -> Password<'_> {
    Password::new(message)
        .with_display_mode(PasswordDisplayMode::Hidden)
        .without_confirmation()
}

/// Returns whether the CLI can prompt the user. A prompt reads from stdin and writes to stderr.
fn is_interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn file_keystore(keystore: &mut Keystore) -> Result<&mut FileBasedKeystore, anyhow::Error> {
    match keystore {
        Keystore::File(keystore) => Ok(keystore),
        _ => bail!("Only a file-based keystore supports password encryption"),
    }
}

fn display_path(keystore: &FileBasedKeystore) -> String {
    keystore
        .path()
        .map(|path| path.display().to_string())
        .unwrap_or_default()
}
