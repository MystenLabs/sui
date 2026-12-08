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
use crate::error::SuiResult;
use crate::storage::RuntimeObjectResolver;
use crate::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use fastcrypto::traits::{Signer, ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa65::{MLDSA65KeyPair, MLDSA65PublicKey, MLDSA65Signature};
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use tracing::error;

const VALIDATOR_MODULE_NAME: &IdentStr = ident_str!("validator");
const PQ_PUBKEY_KEY_STRUCT_NAME: &IdentStr = ident_str!("PqPubkeyKey");

/// What a validator uses a post-quantum public key for. The values are the role constants of
/// `sui_system::validator`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ValidatorPqPubkeyRole {
    /// Signs on behalf of the validator, for example checkpoints.
    Protocol = 0,
    /// Authenticates the TLS connections of the validator.
    Network = 1,
    /// Signs the consensus blocks of the validator.
    Worker = 2,
}

impl ValidatorPqPubkeyRole {
    pub const ALL: [Self; 3] = [Self::Protocol, Self::Network, Self::Worker];
}

// The serialized role is the value of its Move constant, so that stored data does not depend on
// the order of the variants.
impl Serialize for ValidatorPqPubkeyRole {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        (*self as u8).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ValidatorPqPubkeyRole {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u8::deserialize(deserializer)?;
        Self::ALL
            .into_iter()
            .find(|role| *role as u8 == value)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown role {value}")))
    }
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

impl Serialize for ValidatorPqPublicKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_bytes().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ValidatorPqPublicKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = Vec::<u8>::deserialize(deserializer)?;
        Self::from_bytes(&bytes).map_err(serde::de::Error::custom)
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

/// Reads the post-quantum public keys that the validator with `metadata` uses, for every role
/// that it has a key for.
///
/// The keys are read as of `system_state_object_version`, a version of the Sui system state
/// object (not the version of its inner type). The epoch change replaces the current key with
/// the staged key, so the latest key can belong to a later epoch than the system state that the
/// caller holds. The node must still hold the objects of that version: the result is not
/// defined for a version that the pruner removed.
///
/// A node reads the keys of the committee once for each epoch, when it builds the
/// `EpochStartSystemState` of the epoch. Code that needs a key during the epoch reads it from
/// that state.
///
/// An error means that the caller does not know the keys of the validator: the store could not
/// be read, or it holds a key field that this validator's bag does not own or that does not
/// decode.
pub(crate) fn get_validator_pq_public_keys(
    object_resolver: &dyn RuntimeObjectResolver,
    metadata: &ValidatorMetadataV1,
    system_state_object_version: SequenceNumber,
) -> SuiResult<Vec<(ValidatorPqPubkeyRole, ValidatorPqPublicKey)>> {
    let mut pubkeys = vec![];
    // The bag of a validator without post-quantum public keys is empty. The check avoids the
    // lookups for that validator.
    if metadata.extra_fields.size == 0 {
        return Ok(pubkeys);
    }
    for role in ValidatorPqPubkeyRole::ALL {
        if let Some(pubkey) = read_pq_public_key(
            object_resolver,
            metadata,
            system_state_object_version,
            role,
            false,
        )? {
            pubkeys.push((role, pubkey));
        }
    }
    Ok(pubkeys)
}

/// Reads the post-quantum public key that the validator with `metadata` uses for `role`, as of
/// `system_state_object_version`.
#[cfg(feature = "testing")]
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

/// Reads one key. A key whose stored bytes this binary cannot parse reads as no key, for
/// example a key of a scheme that the binary does not know. An error means that the store
/// could not be read, or that it holds a key field that the bag does not own or that does not
/// decode.
fn read_pq_public_key(
    object_resolver: &dyn RuntimeObjectResolver,
    metadata: &ValidatorMetadataV1,
    system_state_object_version: SequenceNumber,
    role: ValidatorPqPubkeyRole,
    next_epoch: bool,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    let Some(bytes) = read_pq_public_key_bytes(
        object_resolver,
        metadata,
        system_state_object_version,
        role,
        next_epoch,
    )?
    else {
        return Ok(None);
    };
    let pubkey = ValidatorPqPublicKey::from_bytes(&bytes).ok();
    if pubkey.is_none() {
        error!(
            "Validator {} has an unsupported post-quantum public key for role {:?}",
            metadata.sui_address, role
        );
    }
    Ok(pubkey)
}

/// Reads the stored bytes of a post-quantum public key: the flag of its scheme and the key.
fn read_pq_public_key_bytes(
    object_resolver: &dyn RuntimeObjectResolver,
    metadata: &ValidatorMetadataV1,
    system_state_object_version: SequenceNumber,
    role: ValidatorPqPubkeyRole,
    next_epoch: bool,
) -> SuiResult<Option<Vec<u8>>> {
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
    field.load_value().map(Some)
}

/// The dynamic field of the bag `extra_fields` that holds `pubkey_bytes` as the key that a
/// validator uses for `role`, written at `version`.
#[cfg(any(test, feature = "testing"))]
pub fn pq_public_key_field_for_testing(
    extra_fields: crate::base_types::ObjectID,
    role: ValidatorPqPubkeyRole,
    version: SequenceNumber,
    pubkey_bytes: Vec<u8>,
) -> crate::object::Object {
    use crate::base_types::{MoveObjectType, TransactionDigest};
    use crate::dynamic_field::DynamicFieldInfo;
    use crate::object::{MoveObject, Object, Owner};

    let key = PqPubkeyKey {
        role: role as u8,
        next_epoch: false,
    };
    let field = DynamicFieldKey(extra_fields, key, PqPubkeyKey::get_type_tag())
        .into_field(pubkey_bytes)
        .unwrap()
        .into_inner();
    let type_ = MoveObjectType::from(DynamicFieldInfo::dynamic_field_type(
        PqPubkeyKey::get_type_tag(),
        Vec::<u8>::get_type_tag(),
    ));
    let move_object = unsafe {
        MoveObject::new_from_execution_with_limit(
            type_,
            false,
            version,
            bcs::to_bytes(&field).unwrap(),
            u64::MAX,
        )
    }
    .unwrap();
    Object::new_move(
        move_object,
        Owner::ObjectOwner(extra_fields.into()),
        TransactionDigest::genesis_marker(),
    )
}

#[cfg(test)]
#[path = "../unit_tests/validator_pq_pubkey_tests.rs"]
mod validator_pq_pubkey_tests;
