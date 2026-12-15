// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum public keys of validators.
//!
//! A post-quantum public key is 1 KB to 2 KB. The system state object holds the metadata of every
//! active validator and every staking transaction writes it, so these keys are not stored in it.
//! Each key is a dynamic field of the `extra_fields` bag of the validator's metadata.

use crate::MoveTypeTagTrait;
use crate::SUI_SYSTEM_ADDRESS;
use crate::base_types::{SequenceNumber, SuiAddress};
use crate::crypto::{DefaultHash, SignatureScheme};
use crate::dynamic_field::DynamicFieldKey;
use crate::error::{SuiErrorKind, SuiResult};
use crate::storage::RuntimeObjectResolver;
use crate::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use fastcrypto::traits::{KeyPair, ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa44::{MLDSA44PublicKey, MLDSA44Signature};
use fastcrypto_pq::mldsa65::{MLDSA65PublicKey, MLDSA65Signature};
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use serde::{Deserialize, Serialize};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use tracing::warn;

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

/// The flag of ML-DSA-44 in the byte encoding of `ValidatorPqPublicKey`. ML-DSA-44 is not a
/// signature scheme of accounts, so `SignatureScheme` does not have it, and no `SignatureScheme`
/// can have this flag.
const MLDSA44_FLAG: u8 = 0x0a;

/// A post-quantum public key of a validator. Its byte encoding is `flag || public key bytes`, so
/// that validators can move to another scheme one at a time. The flag of ML-DSA-65 is
/// `SignatureScheme::MLDSA65.flag()`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValidatorPqPublicKey {
    MLDSA65(Box<MLDSA65PublicKey>),
    MLDSA44(Box<MLDSA44PublicKey>),
}

impl ValidatorPqPublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        let (flag, key_bytes) = bytes.split_first().ok_or(FastCryptoError::InvalidInput)?;
        if *flag == SignatureScheme::MLDSA65.flag() {
            MLDSA65PublicKey::from_bytes(key_bytes).map(Self::from)
        } else if *flag == MLDSA44_FLAG {
            MLDSA44PublicKey::from_bytes(key_bytes).map(Self::from)
        } else {
            Err(FastCryptoError::InvalidInput)
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let (flag, key_bytes) = match self {
            Self::MLDSA65(key) => (SignatureScheme::MLDSA65.flag(), key.as_bytes()),
            Self::MLDSA44(key) => (MLDSA44_FLAG, key.as_bytes()),
        };
        let mut bytes = vec![flag];
        bytes.extend_from_slice(key_bytes);
        bytes
    }

    /// Whether a validator can register this key for `role`. A role accepts the keys of one
    /// scheme. That scheme is ML-DSA-44 for the network role, because the network stack verifies
    /// TLS certificates of ML-DSA-44 keys only. It is ML-DSA-65 for the other roles.
    ///
    /// The Move native that validates a registration calls this, and every execution version
    /// shares this function, so a change to the rule changes execution results. Once a protocol
    /// version that a release branch holds turns on `validator_pq_pubkeys`, a change needs a
    /// protocol feature flag that the native passes in.
    fn is_accepted_for_role(&self, role: u8) -> bool {
        let role_uses_mldsa44 = role == ValidatorPqPubkeyRole::Network as u8;
        match self {
            Self::MLDSA65(_) => !role_uses_mldsa44,
            Self::MLDSA44(_) => role_uses_mldsa44,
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
            Self::MLDSA44(key) => {
                key.verify(&digest, &MLDSA44Signature::from_bytes(proof_of_possession)?)
            }
        }
    }
}

impl From<MLDSA65PublicKey> for ValidatorPqPublicKey {
    fn from(key: MLDSA65PublicKey) -> Self {
        Self::MLDSA65(Box::new(key))
    }
}

impl From<MLDSA44PublicKey> for ValidatorPqPublicKey {
    fn from(key: MLDSA44PublicKey) -> Self {
        Self::MLDSA44(Box::new(key))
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
pub fn generate_pq_proof_of_possession<K: KeyPair>(
    keypair: &K,
    role: ValidatorPqPubkeyRole,
    sui_address: SuiAddress,
) -> K::Sig
where
    ValidatorPqPublicKey: From<K::PubKey>,
{
    let pubkey = ValidatorPqPublicKey::from(keypair.public().clone());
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
        .ok()
        .filter(|pubkey| pubkey.is_accepted_for_role(role))
        .ok_or(PqPubkeyRegistrationError::InvalidPubkey)?;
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
///
/// The key of the network role is an ML-DSA-44 key, and the key of another role is an ML-DSA-65
/// key. A validator that registered a key of another scheme for `role`, with a binary that
/// accepted it, has no key for `role`.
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
    stored_pq_public_key(role, &bytes)
}

/// Parses the bytes that the registry stores for `role`. Returns `None` for a key of a scheme
/// that `role` does not accept.
fn stored_pq_public_key(
    role: ValidatorPqPubkeyRole,
    bytes: &[u8],
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    let pubkey = ValidatorPqPublicKey::from_bytes(bytes).map_err(|_| {
        SuiErrorKind::SuiSystemStateReadError(format!(
            "Unsupported post-quantum public key of role {role:?}"
        ))
    })?;
    if !pubkey.is_accepted_for_role(role as u8) {
        warn!(
            "Ignoring the post-quantum public key of role {role:?}: the role does not accept its scheme"
        );
        return Ok(None);
    }
    Ok(Some(pubkey))
}

#[cfg(test)]
#[path = "../unit_tests/validator_pq_pubkey_tests.rs"]
mod validator_pq_pubkey_tests;
