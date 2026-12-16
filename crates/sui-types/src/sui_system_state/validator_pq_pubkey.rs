// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum public keys of validators.
//!
//! A post-quantum public key is about 1.3 KB. The system state object holds the metadata of every
//! active validator and every staking transaction writes it, so these keys are not stored in it.
//! Each key is a dynamic field of the `extra_fields` bag of the validator's metadata.

use crate::MoveTypeTagTrait;
use crate::SUI_SYSTEM_ADDRESS;
use crate::base_types::{AuthorityName, SuiAddress};
use crate::crypto::{DefaultHash, VALIDATOR_MLDSA44_FLAG};
use crate::dynamic_field::DynamicFieldKey;
use crate::error::SuiResult;
use crate::storage::ObjectStore;
use crate::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use fastcrypto::traits::{Signer, ToFromBytes, VerifyingKey};
use fastcrypto_pq::mldsa44::{MLDSA44KeyPair, MLDSA44PublicKey, MLDSA44Signature};
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use std::collections::BTreeMap;
use std::fmt;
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

    /// The role with the value `value` of its Move constant, if this binary knows it.
    fn from_u8(value: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|role| *role as u8 == value)
    }
}

/// A post-quantum public key of a validator. Its byte encoding is `flag || public key bytes`, so
/// that validators can move to another scheme one at a time.
///
/// The variants are the schemes that a validator can register for a role. The Move native that
/// validates a registration parses the key with this type, and every execution version shares
/// it, so a change of the variants changes execution results. Once a protocol version that a
/// release branch holds turns on `validator_pq_pubkeys`, a change needs a protocol feature flag
/// that the native passes in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValidatorPqPublicKey {
    MLDSA44(MLDSA44PublicKey),
}

impl ValidatorPqPublicKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        let (flag, key_bytes) = bytes.split_first().ok_or(FastCryptoError::InvalidInput)?;
        if *flag == VALIDATOR_MLDSA44_FLAG {
            MLDSA44PublicKey::from_bytes(key_bytes).map(Self::MLDSA44)
        } else {
            Err(FastCryptoError::InvalidInput)
        }
    }

    /// Parses the bytes of a key that `validator` registered for `role`. A node can hold a key
    /// that this binary cannot parse, for example a key of a scheme that another binary accepts.
    /// The node runs without that key: this logs an error and returns `None`.
    fn from_bytes_or_skip(
        bytes: &[u8],
        validator: &dyn fmt::Display,
        role: ValidatorPqPubkeyRole,
    ) -> Option<Self> {
        let pubkey = Self::from_bytes(bytes).ok();
        if pubkey.is_none() {
            error!(
                "Validator {validator} has a post-quantum public key for role {role:?} that \
                 cannot be parsed, {}",
                Self::describe_bytes(bytes)
            );
        }
        pubkey
    }

    /// Describes the stored bytes of a key in the log line of a key that the node skips.
    fn describe_bytes(bytes: &[u8]) -> String {
        let scheme_flag = bytes
            .first()
            .map_or("none".to_string(), |flag| format!("{flag:#04x}"));
        format!("scheme flag {scheme_flag}, {} bytes", bytes.len())
    }

    fn scheme_name(&self) -> &'static str {
        match self {
            Self::MLDSA44(_) => "MLDSA44",
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::MLDSA44(key) => {
                let mut bytes = vec![VALIDATOR_MLDSA44_FLAG];
                bytes.extend_from_slice(key.as_ref());
                bytes
            }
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
            Self::MLDSA44(key) => {
                key.verify(&digest, &MLDSA44Signature::from_bytes(proof_of_possession)?)
            }
        }
    }
}

/// The post-quantum public keys that the validators of a committee use in an epoch, by
/// validator and role. A validator has no entry for a role that it has no key for.
///
/// The stored form is a map from the validator and the value of the Move constant of the role
/// to the byte encoding of the key, so that stored data does not depend on the order of the
/// variants of the Rust types.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CommitteePqPublicKeys(
    BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>,
);

impl CommitteePqPublicKeys {
    pub fn get(
        &self,
        authority: &AuthorityName,
        role: ValidatorPqPubkeyRole,
    ) -> Option<&ValidatorPqPublicKey> {
        self.0.get(&(*authority, role))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>>
    for CommitteePqPublicKeys
{
    fn from(
        pubkeys: BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>,
    ) -> Self {
        Self(pubkeys)
    }
}

impl Serialize for CommitteePqPublicKeys {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|((authority, role), pubkey)| ((authority, *role as u8), pubkey.to_bytes())),
        )
    }
}

// A node can open a database that another binary wrote, so a stored entry can have a role or a
// key that this binary does not know. Such an entry is left out, as it is when the keys are
// read from the chain, and the node runs the epoch without that key. The result is empty if
// this binary knows none of the stored entries.
impl<'de> Deserialize<'de> for CommitteePqPublicKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = BTreeMap::<(AuthorityName, u8), Vec<u8>>::deserialize(deserializer)?;
        Ok(Self(
            stored
                .into_iter()
                .filter_map(|((authority, role_value), bytes)| {
                    let Some(role) = ValidatorPqPubkeyRole::from_u8(role_value) else {
                        error!(
                            "Validator {authority} has a post-quantum public key for unknown \
                             role {role_value}, {}",
                            ValidatorPqPublicKey::describe_bytes(&bytes)
                        );
                        return None;
                    };
                    let pubkey =
                        ValidatorPqPublicKey::from_bytes_or_skip(&bytes, &authority, role)?;
                    Some(((authority, role), pubkey))
                })
                .collect(),
        ))
    }
}

// A post-quantum public key is about 1.3 KB, and the node logs the epoch start state.
impl fmt::Debug for CommitteePqPublicKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.0
                    .iter()
                    .map(|((authority, role), pubkey)| (authority, role, pubkey.scheme_name())),
            )
            .finish()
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
    keypair: &MLDSA44KeyPair,
    role: ValidatorPqPubkeyRole,
    sui_address: SuiAddress,
) -> MLDSA44Signature {
    use fastcrypto::traits::KeyPair as _;
    let pubkey = ValidatorPqPublicKey::MLDSA44(keypair.public().clone());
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

/// Reads the post-quantum public keys that the validator with `metadata` uses, one for each
/// role that it registered a key for.
///
/// The keys are the latest objects of `object_store`. The epoch change replaces the current key
/// with the staged key, so the result belongs to the epoch of `metadata` only if no transaction
/// executes between the read of the system state and this read. A node takes the keys of the
/// committee from `EpochStartSystemState`.
///
/// A key that this binary cannot parse is left out, so a role without a key in the result can
/// have a key on chain.
pub(crate) fn get_validator_pq_public_keys(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
) -> SuiResult<Vec<(ValidatorPqPubkeyRole, ValidatorPqPublicKey)>> {
    let mut pubkeys = vec![];
    // The bag of a validator without post-quantum public keys is empty. The check avoids the
    // lookups for that validator.
    if metadata.extra_fields.size == 0 {
        return Ok(pubkeys);
    }
    for role in ValidatorPqPubkeyRole::ALL {
        if let Some(pubkey) = read_pq_public_key(object_store, metadata, role, false)? {
            pubkeys.push((role, pubkey));
        }
    }
    Ok(pubkeys)
}

/// Reads the post-quantum public key that the validator with `metadata` uses for `role`. `None`
/// means that the validator registered no key for `role`, or that this binary cannot parse the
/// stored key.
#[cfg(feature = "testing")]
pub fn get_validator_pq_public_key(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
    role: ValidatorPqPubkeyRole,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    read_pq_public_key(object_store, metadata, role, false)
}

/// Reads the post-quantum public key that the validator with `metadata` staged for `role`. The
/// validator does not use this key before the next epoch.
#[cfg(feature = "testing")]
pub fn get_validator_next_epoch_pq_public_key(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
    role: ValidatorPqPubkeyRole,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    read_pq_public_key(object_store, metadata, role, true)
}

/// Reads one key from the latest objects of `object_store`. `None` means that the validator
/// registered no key for `role`, or that this binary cannot parse the stored key. A key field
/// that does not decode is an error.
fn read_pq_public_key(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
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
    .into_unbounded_id()?
    .load_object(object_store) else {
        return Ok(None);
    };
    let bytes: Vec<u8> = field.load_value()?;
    Ok(ValidatorPqPublicKey::from_bytes_or_skip(
        &bytes,
        &metadata.sui_address,
        role,
    ))
}

/// The dynamic field of the bag `extra_fields` that holds `value` as the key that a validator
/// uses for `role`. The value of a registered key is the byte encoding of the key.
#[cfg(any(test, feature = "testing"))]
pub fn pq_public_key_field_for_testing<V>(
    extra_fields: crate::base_types::ObjectID,
    role: ValidatorPqPubkeyRole,
    value: V,
) -> crate::object::Object
where
    V: Serialize + serde::de::DeserializeOwned + MoveTypeTagTrait,
{
    use crate::base_types::{MoveObjectType, SequenceNumber, TransactionDigest};
    use crate::dynamic_field::DynamicFieldInfo;
    use crate::object::{MoveObject, Object, Owner};

    let key = PqPubkeyKey {
        role: role as u8,
        next_epoch: false,
    };
    let field = DynamicFieldKey(extra_fields, key, PqPubkeyKey::get_type_tag())
        .into_field(value)
        .unwrap()
        .into_inner();
    let type_ = MoveObjectType::from(DynamicFieldInfo::dynamic_field_type(
        PqPubkeyKey::get_type_tag(),
        V::get_type_tag(),
    ));
    // SAFETY: A dynamic field does not have public transfer.
    let move_object = unsafe {
        MoveObject::new_from_execution_with_limit(
            type_,
            false,
            SequenceNumber::from_u64(1),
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
