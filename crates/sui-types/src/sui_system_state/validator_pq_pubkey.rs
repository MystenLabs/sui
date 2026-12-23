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
use crate::crypto::{DefaultHash, VALIDATOR_ED25519_FNDSA512_FLAG, VALIDATOR_MLDSA44_FLAG};
use crate::dynamic_field::DynamicFieldKey;
use crate::error::SuiResult;
use crate::storage::ObjectStore;
use crate::sui_system_state::sui_system_state_inner_v1::ValidatorMetadataV1;
use fastcrypto::ed25519::{
    ED25519_PRIVATE_KEY_LENGTH, ED25519_PUBLIC_KEY_LENGTH, ED25519_SIGNATURE_LENGTH,
    Ed25519KeyPair, Ed25519PublicKey, Ed25519Signature,
};
use fastcrypto::encoding::{Base64, Encoding};
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::HashFunction;
use fastcrypto::traits::{KeyPair, Signer, ToFromBytes, VerifyingKey};
use fastcrypto_pq::fndsa512::{FNDSA512KeyPair, FNDSA512PublicKey, FNDSA512Signature};
use fastcrypto_pq::mldsa44::{MLDSA44KeyPair, MLDSA44PublicKey, MLDSA44Signature};
use move_core_types::ident_str;
use move_core_types::identifier::IdentStr;
use move_core_types::language_storage::{StructTag, TypeTag};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};
use std::collections::BTreeMap;
use std::fmt;
use tracing::error;
use zeroize::Zeroizing;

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
// A node holds a few of these keys per validator, so the size of the variants does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ValidatorPqPublicKey {
    MLDSA44(MLDSA44PublicKey),
    /// A key of the Worker role only. The validator signs each of its consensus blocks with
    /// both keys while the Ed25519 key is its worker key. The encoding is
    /// `flag || Ed25519 public key || FN-DSA-512 public key`.
    Ed25519FnDsa512(Ed25519PublicKey, FNDSA512PublicKey),
}

impl ValidatorPqPublicKey {
    /// The ML-DSA-44 public key made from the 32-byte `seed`.
    pub fn from_mldsa44_seed(seed: &[u8; 32]) -> Self {
        let keypair = MLDSA44KeyPair::from_bytes(seed).expect("a seed is any 32 bytes");
        Self::MLDSA44(keypair.public().clone())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FastCryptoError> {
        let (flag, key_bytes) = bytes.split_first().ok_or(FastCryptoError::InvalidInput)?;
        match *flag {
            VALIDATOR_MLDSA44_FLAG => MLDSA44PublicKey::from_bytes(key_bytes).map(Self::MLDSA44),
            VALIDATOR_ED25519_FNDSA512_FLAG => {
                let (ed25519, fndsa512) = key_bytes
                    .split_at_checked(ED25519_PUBLIC_KEY_LENGTH)
                    .ok_or(FastCryptoError::InvalidInput)?;
                Ok(Self::Ed25519FnDsa512(
                    Ed25519PublicKey::from_bytes(ed25519)?,
                    FNDSA512PublicKey::from_bytes(fndsa512)?,
                ))
            }
            _ => Err(FastCryptoError::InvalidInput),
        }
    }

    /// Parses the bytes of a key that `validator` registered for `role`. A node can hold a key
    /// that this binary cannot parse, for example a key of a scheme that another binary accepts.
    /// This logs an error and returns `None`, and the caller keeps the bytes.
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

    fn describe_bytes(bytes: &[u8]) -> String {
        let scheme_flag = bytes
            .first()
            .map_or("none".to_string(), |flag| format!("{flag:#04x}"));
        format!("scheme flag {scheme_flag}, {} bytes", bytes.len())
    }

    fn scheme_name(&self) -> &'static str {
        match self {
            Self::MLDSA44(_) => "MLDSA44",
            Self::Ed25519FnDsa512(..) => "Ed25519FnDsa512",
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        match self {
            Self::MLDSA44(key) => [&[VALIDATOR_MLDSA44_FLAG], key.as_ref()].concat(),
            Self::Ed25519FnDsa512(ed25519, fndsa512) => [
                &[VALIDATOR_ED25519_FNDSA512_FLAG],
                ed25519.as_ref(),
                fndsa512.as_ref(),
            ]
            .concat(),
        }
    }

    /// Verifies that `proof_of_possession` is a signature of this key over the proof of
    /// possession digest of `role` and `sui_address`. The proof for an Ed25519 + FN-DSA-512 key
    /// is the Ed25519 signature followed by the FN-DSA-512 signature.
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
            Self::Ed25519FnDsa512(ed25519, fndsa512) => {
                let (ed25519_signature, fndsa512_signature) = proof_of_possession
                    .split_at_checked(ED25519_SIGNATURE_LENGTH)
                    .ok_or(FastCryptoError::InvalidInput)?;
                ed25519.verify(&digest, &Ed25519Signature::from_bytes(ed25519_signature)?)?;
                fndsa512.verify(&digest, &FNDSA512Signature::from_bytes(fndsa512_signature)?)
            }
        }
    }
}

/// The private key of a validator's Ed25519 + FN-DSA-512 Worker key. The worker key file of a
/// node can hold this key in place of an Ed25519 key.
pub struct Ed25519FnDsa512KeyPair {
    ed25519: Ed25519KeyPair,
    fndsa512: FNDSA512KeyPair,
}

impl Ed25519FnDsa512KeyPair {
    pub fn new(ed25519: Ed25519KeyPair, fndsa512: FNDSA512KeyPair) -> Self {
        Self { ed25519, fndsa512 }
    }

    /// Generates an FN-DSA-512 key to go with `ed25519`, which must be the worker key of the
    /// validator: consensus ignores a key whose Ed25519 half is not. The node can load the new
    /// key file before the key is on record, since it signs with the Ed25519 key alone until
    /// then, unless another key made from the same worker key is in effect or registered for the
    /// next epoch: once that key is in effect, the node stops at consensus start until it loads
    /// the key on record.
    pub fn generate_with<R: fastcrypto::traits::AllowedRng>(
        ed25519: Ed25519KeyPair,
        rng: &mut R,
    ) -> Self {
        Self::new(ed25519, FNDSA512KeyPair::generate(rng))
    }

    pub fn ed25519(&self) -> &Ed25519KeyPair {
        &self.ed25519
    }

    pub fn fndsa512(&self) -> &FNDSA512KeyPair {
        &self.fndsa512
    }

    pub fn public(&self) -> ValidatorPqPublicKey {
        ValidatorPqPublicKey::Ed25519FnDsa512(
            self.ed25519.public().clone(),
            self.fndsa512.public().clone(),
        )
    }

    /// Creates the proof that the validator with address `sui_address` holds this key, which
    /// it registers for the Worker role.
    pub fn proof_of_possession(&self, sui_address: SuiAddress) -> Vec<u8> {
        let digest = proof_of_possession_digest(
            ValidatorPqPubkeyRole::Worker as u8,
            &self.public().to_bytes(),
            sui_address,
        );
        let ed25519_signature: Ed25519Signature = self.ed25519.sign(&digest);
        let fndsa512_signature: FNDSA512Signature = self.fndsa512.sign(&digest);
        [ed25519_signature.as_ref(), fndsa512_signature.as_ref()].concat()
    }

    /// Base64 of `flag || Ed25519 private key || FN-DSA-512 private key`. The flag is the one of
    /// the public key, so this does not parse as a `SuiKeyPair`.
    pub fn encode_base64(&self) -> String {
        let ed25519 = self.ed25519.copy().private();
        let bytes = Zeroizing::new(
            [
                &[VALIDATOR_ED25519_FNDSA512_FLAG],
                ed25519.as_ref(),
                self.fndsa512.as_ref(),
            ]
            .concat(),
        );
        Base64::encode(&*bytes)
    }

    pub fn decode_base64(value: &str) -> Result<Self, FastCryptoError> {
        let bytes = Zeroizing::new(Base64::decode(value)?);
        let (flag, key_bytes) = bytes.split_first().ok_or(FastCryptoError::InvalidInput)?;
        if *flag != VALIDATOR_ED25519_FNDSA512_FLAG {
            return Err(FastCryptoError::InvalidInput);
        }
        let (ed25519, fndsa512) = key_bytes
            .split_at_checked(ED25519_PRIVATE_KEY_LENGTH)
            .ok_or(FastCryptoError::InvalidInput)?;
        Ok(Self::new(
            Ed25519KeyPair::from_bytes(ed25519)?,
            FNDSA512KeyPair::from_bytes(fndsa512)?,
        ))
    }

    pub fn copy(&self) -> Self {
        Self::new(self.ed25519.copy(), self.fndsa512.copy())
    }
}

// By hand so that the private key never gets printed.
impl fmt::Debug for Ed25519FnDsa512KeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ed25519FnDsa512KeyPair(..)")
    }
}

/// The post-quantum public keys that the validators of a committee use in an epoch, by
/// validator and role. A validator has no entry for a role that it has no key for.
///
/// The stored form is a map from the validator and the value of the Move constant of the role
/// to the byte encoding of the key, so that stored data does not depend on the order of the
/// variants of the Rust types.
///
/// A key on record can have a role or a scheme that this binary does not know, for example
/// because another binary stored the state. Such a key is kept as bytes, so that the stored
/// state does not lose it, and `get` does not return it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CommitteePqPublicKeys {
    keys: BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>,
    unparsed: BTreeMap<(AuthorityName, u8), Vec<u8>>,
}

impl CommitteePqPublicKeys {
    /// `keys` and `unparsed` must not both have an entry for one validator and role.
    pub(crate) fn new(
        keys: BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>,
        unparsed: BTreeMap<(AuthorityName, u8), Vec<u8>>,
    ) -> Self {
        debug_assert!(
            keys.keys()
                .all(|(authority, role)| !unparsed.contains_key(&(*authority, *role as u8)))
        );
        Self { keys, unparsed }
    }

    pub fn get(
        &self,
        authority: &AuthorityName,
        role: ValidatorPqPubkeyRole,
    ) -> Option<&ValidatorPqPublicKey> {
        self.keys.get(&(*authority, role))
    }

    /// Whether `authority` has a key on record for `role` that this binary cannot parse.
    pub fn has_unparsed(&self, authority: &AuthorityName, role: ValidatorPqPubkeyRole) -> bool {
        self.unparsed.contains_key(&(*authority, role as u8))
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.unparsed.is_empty()
    }
}

impl From<BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>>
    for CommitteePqPublicKeys
{
    fn from(keys: BTreeMap<(AuthorityName, ValidatorPqPubkeyRole), ValidatorPqPublicKey>) -> Self {
        Self::new(keys, BTreeMap::new())
    }
}

impl Serialize for CommitteePqPublicKeys {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut stored: BTreeMap<(AuthorityName, u8), Vec<u8>> = self.unparsed.clone();
        stored.extend(
            self.keys
                .iter()
                .map(|((authority, role), pubkey)| ((*authority, *role as u8), pubkey.to_bytes())),
        );
        stored.serialize(serializer)
    }
}

// A node can open a database that another binary wrote, so a stored entry can have a role or a
// key that this binary does not know. Such an entry is kept as bytes, as it is when the keys
// are read from the chain.
impl<'de> Deserialize<'de> for CommitteePqPublicKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = BTreeMap::<(AuthorityName, u8), Vec<u8>>::deserialize(deserializer)?;
        let mut keys = BTreeMap::new();
        let mut unparsed = BTreeMap::new();
        for ((authority, role_value), bytes) in stored {
            let Some(role) = ValidatorPqPubkeyRole::from_u8(role_value) else {
                error!(
                    "Validator {authority} has a post-quantum public key for unknown role \
                     {role_value}, {}",
                    ValidatorPqPublicKey::describe_bytes(&bytes)
                );
                unparsed.insert((authority, role_value), bytes);
                continue;
            };
            match ValidatorPqPublicKey::from_bytes_or_skip(&bytes, &authority, role) {
                Some(pubkey) => {
                    keys.insert((authority, role), pubkey);
                }
                None => {
                    unparsed.insert((authority, role_value), bytes);
                }
            }
        }
        Ok(Self::new(keys, unparsed))
    }
}

// A post-quantum public key is about 1.3 KB, and the node logs the epoch start state.
impl fmt::Debug for CommitteePqPublicKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unparsed = self
            .unparsed
            .iter()
            .map(|((authority, role_value), bytes)| {
                (
                    authority,
                    format!("role {role_value}"),
                    ValidatorPqPublicKey::describe_bytes(bytes),
                )
            });
        f.debug_list()
            .entries(self.keys.iter().map(|((authority, role), pubkey)| {
                (
                    authority,
                    format!("{role:?}"),
                    pubkey.scheme_name().to_string(),
                )
            }))
            .entries(unparsed)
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

/// The ML-DSA-44 public key made from the 32-byte `seed`, and the proof that the validator with
/// address `sui_address` holds it, which it registers for `role`. A node config holds its
/// ML-DSA-44 network key as such a seed.
pub fn mldsa44_pubkey_with_proof_of_possession(
    seed: &[u8; 32],
    role: ValidatorPqPubkeyRole,
    sui_address: SuiAddress,
) -> (ValidatorPqPublicKey, Vec<u8>) {
    use fastcrypto::traits::{KeyPair as _, ToFromBytes as _};
    let keypair = MLDSA44KeyPair::from_bytes(seed).expect("a seed is any 32 bytes");
    let proof_of_possession = generate_pq_proof_of_possession(&keypair, role, sui_address);
    (
        ValidatorPqPublicKey::MLDSA44(keypair.public().clone()),
        proof_of_possession.as_ref().to_vec(),
    )
}

/// Why a validator cannot register a post-quantum public key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PqPubkeyRegistrationError {
    InvalidPubkey,
    InvalidProofOfPossession,
}

/// Verifies the public key and the proof of possession that a validator registers. An
/// Ed25519 + FN-DSA-512 key is valid only for the Worker role, and only with
/// `allow_ed25519_fndsa512`.
pub fn verify_pq_pubkey_registration(
    role: u8,
    pubkey: &[u8],
    proof_of_possession: &[u8],
    sui_address: SuiAddress,
    allow_ed25519_fndsa512: bool,
) -> Result<ValidatorPqPublicKey, PqPubkeyRegistrationError> {
    let pubkey = ValidatorPqPublicKey::from_bytes(pubkey)
        .map_err(|_| PqPubkeyRegistrationError::InvalidPubkey)?;
    if matches!(pubkey, ValidatorPqPublicKey::Ed25519FnDsa512(..))
        && (!allow_ed25519_fndsa512 || role != ValidatorPqPubkeyRole::Worker as u8)
    {
        return Err(PqPubkeyRegistrationError::InvalidPubkey);
    }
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

/// A key on record, or the stored bytes of a key on record that this binary cannot parse.
pub(crate) type KeyOnRecord = Result<ValidatorPqPublicKey, Vec<u8>>;

/// Reads the post-quantum public keys that the validator with `metadata` uses, one for each
/// role that it registered a key for.
///
/// The keys are the latest objects of `object_store`. The epoch change replaces the current key
/// with the staged key, so the result belongs to the epoch of `metadata` only if no transaction
/// executes between the read of the system state and this read. A node takes the keys of the
/// committee from `EpochStartSystemState`.
///
/// A key that this binary cannot parse comes back as its stored bytes.
pub(crate) fn get_validator_pq_public_keys(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
) -> SuiResult<Vec<(ValidatorPqPubkeyRole, KeyOnRecord)>> {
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
    Ok(read_pq_public_key(object_store, metadata, role, false)?.and_then(Result::ok))
}

/// Reads the post-quantum public key that the validator with `metadata` staged for `role`. The
/// validator does not use this key before the next epoch.
#[cfg(feature = "testing")]
pub fn get_validator_next_epoch_pq_public_key(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
    role: ValidatorPqPubkeyRole,
) -> SuiResult<Option<ValidatorPqPublicKey>> {
    Ok(read_pq_public_key(object_store, metadata, role, true)?.and_then(Result::ok))
}

/// Reads one key from the latest objects of `object_store`. `None` means that the validator
/// registered no key for `role`, and `Err` holds the bytes of a stored key that this binary
/// cannot parse. A key field that does not decode is an error.
fn read_pq_public_key(
    object_store: &dyn ObjectStore,
    metadata: &ValidatorMetadataV1,
    role: ValidatorPqPubkeyRole,
    next_epoch: bool,
) -> SuiResult<Option<KeyOnRecord>> {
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
    Ok(Some(
        ValidatorPqPublicKey::from_bytes_or_skip(&bytes, &metadata.sui_address, role).ok_or(bytes),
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
