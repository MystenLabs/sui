// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum public keys of validators.
//!
//! A post-quantum public key is about 2 KB. The system state object holds the metadata of every
//! active validator and every staking transaction writes it, so these keys are not stored in it.
//! Each key is a dynamic field of the `extra_fields` bag of the validator's metadata.

use crate::MoveTypeTagTrait;
use crate::SUI_SYSTEM_ADDRESS;
use crate::base_types::{SequenceNumber, SuiAddress};
use crate::crypto::{DefaultHash, SignatureScheme};
use crate::dynamic_field::DynamicFieldKey;
use crate::error::{SuiErrorKind, SuiResult};
use crate::storage::RuntimeObjectResolver;
use crate::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;
use crate::sui_system_state::sui_system_state_inner_v1::{ValidatorMetadataV1, ValidatorV1};
use crate::sui_system_state::{SuiSystemState, SuiSystemStateTrait};
use consensus_config::PqPublicKey;
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use fastcrypto::traits::{Signer, ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa65::{MLDSA65KeyPair, MLDSA65PublicKey, MLDSA65Signature};
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use serde::{Deserialize, Serialize};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use std::collections::BTreeMap;
use sui_protocol_config::{Chain, ProtocolConfig, ProtocolVersion};
use tracing::error;

const VALIDATOR_MODULE_NAME: &IdentStr = ident_str!("validator");
const PQ_PUBKEY_KEY_STRUCT_NAME: &IdentStr = ident_str!("PqPubkeyKey");

/// What a validator uses a post-quantum public key for. The values are the role constants of
/// `sui_system::validator`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ValidatorPqPubkeyRole {
    /// Signs on behalf of the validator, for example checkpoints.
    Protocol = 0,
    /// Authenticates the TLS connections of the validator.
    Network = 1,
    /// Signs the consensus blocks of the validator.
    Worker = 2,
}

/// A post-quantum public key of a validator. Its byte encoding is
/// `SignatureScheme::flag() || public key bytes`, so that validators can move to another scheme
/// one at a time.
// TODO(CORE-207): Accept ML-DSA-44 keys for the network role. The TLS certificates of the nodes
// use ML-DSA-44.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValidatorPqPublicKey {
    MLDSA65(MLDSA65PublicKey),
}

impl ValidatorPqPublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        let (flag, key_bytes) = bytes.split_first().ok_or(FastCryptoError::InvalidInput)?;
        if *flag == SignatureScheme::MLDSA65.flag() {
            MLDSA65PublicKey::from_bytes(key_bytes).map(Self::MLDSA65)
        } else {
            Err(FastCryptoError::InvalidInput)
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::MLDSA65(key) => {
                let mut bytes = vec![SignatureScheme::MLDSA65.flag()];
                bytes.extend_from_slice(key.as_ref());
                bytes
            }
        }
    }

    pub fn scheme(&self) -> SignatureScheme {
        match self {
            Self::MLDSA65(_) => SignatureScheme::MLDSA65,
        }
    }

    /// Verifies that `proof_of_possession` is a signature of this key over the proof of
    /// possession digest of `role` and `sui_address`.
    pub fn verify_proof_of_possession(
        &self,
        role: u8,
        sui_address: SuiAddress,
        proof_of_possession: &[u8],
    ) -> Result<(), FastCryptoError> {
        let digest = proof_of_possession_digest(role, &self.to_bytes(), sui_address);
        match self {
            Self::MLDSA65(key) => {
                key.verify(&digest, &MLDSA65Signature::from_bytes(proof_of_possession)?)
            }
        }
    }
}

/// The message that a proof of possession signs. It names the role and the validator, so the
/// proof registers the key for one role of one validator only.
fn proof_of_possession_digest(role: u8, pubkey_bytes: &[u8], sui_address: SuiAddress) -> [u8; 32] {
    let mut msg = vec![role];
    msg.extend_from_slice(pubkey_bytes);
    msg.extend_from_slice(sui_address.as_ref());
    let mut hasher = DefaultHash::default();
    bcs::serialize_into(
        &mut hasher,
        &IntentMessage::new(Intent::sui_app(IntentScope::ProofOfPossession), msg),
    )
    .expect("Message serialization should not fail");
    hasher.finalize().digest
}

/// Creates the proof that the validator with address `sui_address` holds `keypair`, which it
/// registers for `role`.
pub fn generate_pq_proof_of_possession(
    keypair: &MLDSA65KeyPair,
    role: ValidatorPqPubkeyRole,
    sui_address: SuiAddress,
) -> MLDSA65Signature {
    use fastcrypto::traits::KeyPair as _;
    let pubkey = ValidatorPqPublicKey::MLDSA65(keypair.public().clone());
    keypair.sign(&proof_of_possession_digest(
        role as u8,
        &pubkey.to_bytes(),
        sui_address,
    ))
}

/// Why a validator cannot register a post-quantum public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PqPubkeyRegistrationError {
    InvalidPubkey,
    InvalidProofOfPossession,
}

/// Verifies the public key and the proof of possession that a validator registers.
pub fn verify_pq_pubkey_registration(
    role: u8,
    pubkey: &[u8],
    proof_of_possession: &[u8],
    sui_address: SuiAddress,
) -> Result<ValidatorPqPublicKey, PqPubkeyRegistrationError> {
    let pubkey = ValidatorPqPublicKey::from_bytes(pubkey)
        .map_err(|_| PqPubkeyRegistrationError::InvalidPubkey)?;
    pubkey
        .verify_proof_of_possession(role, sui_address, proof_of_possession)
        .map_err(|_| PqPubkeyRegistrationError::InvalidProofOfPossession)?;
    Ok(pubkey)
}

/// Rust version of the Move type `sui_system::validator::PqPubkeyKey`.
#[derive(Debug, Serialize, Deserialize, Clone)]
struct PqPubkeyKey {
    role: u8,
    next_epoch: bool,
}

impl MoveTypeTagTrait for PqPubkeyKey {
    fn get_type_tag() -> TypeTag {
        TypeTag::Struct(Box::new(StructTag {
            address: SUI_SYSTEM_ADDRESS,
            module: VALIDATOR_MODULE_NAME.to_owned(),
            name: PQ_PUBKEY_KEY_STRUCT_NAME.to_owned(),
            type_params: vec![],
        }))
    }
}

/// Reads the post-quantum public key that the validator with `metadata` uses for `role`.
///
/// The key is read as of `system_state_object_version`, a version of the Sui system state object
/// (not the version of its inner type). The epoch change replaces the current key with the staged
/// key, so the latest key can belong to a later epoch than the system state that the caller
/// holds. The node must still hold the objects of that version: the result is not defined for a
/// version that the pruner removed.
// TODO: Store the keys of the committee in `EpochStartSystemState`. This function then reads them
// once at the start of the epoch, and the node reads them from there.
pub fn get_validator_pq_public_key(
    object_resolver: &dyn RuntimeObjectResolver,
    metadata: &ValidatorMetadataV1,
    system_state_object_version: SequenceNumber,
    role: ValidatorPqPubkeyRole,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    read_pq_public_key(
        object_resolver,
        metadata,
        system_state_object_version,
        role,
        false,
    )
}

/// Reads the post-quantum public key that the validator with `metadata` staged for `role`. The
/// validator does not use this key before the next epoch.
#[cfg(feature = "testing")]
pub fn get_validator_next_epoch_pq_public_key(
    object_resolver: &dyn RuntimeObjectResolver,
    metadata: &ValidatorMetadataV1,
    system_state_object_version: SequenceNumber,
    role: ValidatorPqPubkeyRole,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    read_pq_public_key(
        object_resolver,
        metadata,
        system_state_object_version,
        role,
        true,
    )
}

fn read_pq_public_key(
    object_resolver: &dyn RuntimeObjectResolver,
    metadata: &ValidatorMetadataV1,
    system_state_object_version: SequenceNumber,
    role: ValidatorPqPubkeyRole,
    next_epoch: bool,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    let key = PqPubkeyKey {
        role: role as u8,
        next_epoch,
    };
    let Some(field) = DynamicFieldKey(
        metadata.extra_fields.id.id.bytes,
        key,
        PqPubkeyKey::get_type_tag(),
    )
    .into_id_with_bound(system_state_object_version)?
    .load_object(object_resolver)?
    else {
        return Ok(None);
    };
    let bytes: Vec<u8> = field.load_value()?;
    let pubkey = ValidatorPqPublicKey::from_bytes(&bytes).map_err(|_| {
        SuiErrorKind::SuiSystemStateReadError(format!(
            "Unsupported post-quantum public key of role {role:?}"
        ))
    })?;
    Ok(Some(pubkey))
}

/// Builds the epoch start state of the epoch that `system_state` starts. If the epoch's protocol
/// version enables post-quantum block witnesses, the state holds the [`ValidatorPqPubkeyRole::Protocol`]
/// keys of the active validators, which sign the witnesses. Otherwise it is an
/// `EpochStartSystemState::V1`, which binaries without post-quantum support can read from the
/// database after a rollback.
///
/// `system_state_object_version` is the version of the Sui system state object that holds
/// `system_state`. A key that cannot be read is skipped with an error log: the witnesses of that
/// validator are then not verified, and nothing else changes.
pub fn epoch_start_state_with_pq_keys(
    system_state: SuiSystemState,
    object_resolver: &dyn RuntimeObjectResolver,
    system_state_object_version: SequenceNumber,
    chain: Chain,
) -> EpochStartSystemState {
    let witnesses_enabled = ProtocolConfig::get_for_version_if_supported(
        ProtocolVersion::new(system_state.protocol_version()),
        chain,
    )
    .is_some_and(|config| config.consensus_pq_block_witnesses());
    if !witnesses_enabled {
        return system_state.into_epoch_start_state();
    }
    let validators: &[ValidatorV1] = match &system_state {
        SuiSystemState::V1(state) => &state.validators.active_validators,
        SuiSystemState::V2(state) => &state.validators.active_validators,
        #[cfg(msim)]
        _ => &[],
    };
    let mut pq_keys = BTreeMap::new();
    for validator in validators {
        let metadata = &validator.metadata;
        let key = get_validator_pq_public_key(
            object_resolver,
            metadata,
            system_state_object_version,
            ValidatorPqPubkeyRole::Protocol,
        )
        .and_then(|key| {
            key.map(|key| {
                PqPublicKey::from_bytes(&key.to_bytes())
                    .map_err(|e| SuiErrorKind::SuiSystemStateReadError(format!("{e:?}")).into())
            })
            .transpose()
        });
        match key {
            Ok(Some(key)) => {
                pq_keys.insert(metadata.sui_address, key);
            }
            Ok(None) => {}
            Err(e) => error!(
                "Cannot read the post-quantum key of validator {}: {e:?}",
                metadata.sui_address
            ),
        }
    }
    system_state.into_epoch_start_state().with_pq_keys(pq_keys)
}

#[cfg(test)]
#[path = "../unit_tests/validator_pq_pubkey_tests.rs"]
mod validator_pq_pubkey_tests;
