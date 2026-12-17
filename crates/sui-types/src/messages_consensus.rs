// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::base_types::{AuthorityName, ConsensusObjectSequenceKey, ObjectRef, TransactionDigest};
use crate::base_types::{ConciseableName, ObjectID, SequenceNumber};
use crate::committee::EpochId;
use crate::digests::{AdditionalConsensusStateDigest, ConsensusCommitDigest};
use crate::error::{SuiError, SuiErrorKind};
use crate::execution::ExecutionTimeObservationKey;
use crate::messages_checkpoint::{
    CheckpointDigest, CheckpointSequenceNumber, CheckpointSignatureMessage,
    CheckpointSignatureMessageV3,
};
use crate::supported_protocol_versions::{
    Chain, SupportedProtocolVersions, SupportedProtocolVersionsWithHashes,
};
use crate::transaction::{CertifiedTransaction, PlainTransactionWithClaims, Transaction};
use crate::transaction_deny_rules::{TransactionDenyRules, TransactionDenyRulesV1};
use byteorder::{BigEndian, ReadBytesExt};
use bytes::Bytes;
use consensus_types::block::{BlockRef, PING_TRANSACTION_INDEX, TransactionIndex};
use fastcrypto::error::FastCryptoResult;
use fastcrypto::groups::bls12381;
use fastcrypto_threshold::dkg_v1;
use fastcrypto_zkp::bn254::zk_login::{JWK, JwkId};
use mysten_common::debug_fatal;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The index of an authority in the consensus committee.
/// The value should be the same in Sui committee.
pub type AuthorityIndex = u32;

// TODO: Switch to using consensus_types::block::Round?
/// Consensus round number in u64 instead of u32 for compatibility with Narwhal.
pub type Round = u64;

// TODO: Switch to using consensus_types::block::BlockTimestampMs?
/// Non-decreasing timestamp produced by consensus in ms.
pub type TimestampMs = u64;

/// The position of a transaction in consensus.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ConsensusPosition {
    // Epoch of the consensus instance.
    pub epoch: EpochId,
    // Block containing a transaction.
    pub block: BlockRef,
    // Index of the transaction in the block.
    pub index: TransactionIndex,
}

impl ConsensusPosition {
    pub fn into_raw(self) -> Result<Bytes, SuiError> {
        bcs::to_bytes(&self)
            .map_err(|e| {
                SuiErrorKind::GrpcMessageSerializeError {
                    type_info: "ConsensusPosition".to_string(),
                    error: e.to_string(),
                }
                .into()
            })
            .map(Bytes::from)
    }

    // We reserve the max index for the "ping" transaction. This transaction is not included in the block, but we are
    // simulating by assuming its position in the block as the max index.
    pub fn ping(epoch: EpochId, block: BlockRef) -> Self {
        Self {
            epoch,
            block,
            index: PING_TRANSACTION_INDEX,
        }
    }
}

impl TryFrom<&[u8]> for ConsensusPosition {
    type Error = SuiError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        bcs::from_bytes(bytes).map_err(|e| {
            SuiErrorKind::GrpcMessageDeserializeError {
                type_info: "ConsensusPosition".to_string(),
                error: e.to_string(),
            }
            .into()
        })
    }
}

impl std::fmt::Display for ConsensusPosition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "P(E{}, {}, {})", self.epoch, self.block, self.index)
    }
}

impl std::fmt::Debug for ConsensusPosition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "P(E{}, {:?}, {})", self.epoch, self.block, self.index)
    }
}

/// Only commit_timestamp_ms is passed to the move call currently.
/// However we include epoch and round to make sure each ConsensusCommitPrologue has a unique tx digest.
#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct ConsensusCommitPrologue {
    /// Epoch of the commit prologue transaction
    pub epoch: u64,
    /// Consensus round of the commit. Using u64 for compatibility.
    pub round: u64,
    /// Unix timestamp from consensus commit.
    pub commit_timestamp_ms: TimestampMs,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct ConsensusCommitPrologueV2 {
    /// Epoch of the commit prologue transaction
    pub epoch: u64,
    /// Consensus round of the commit
    pub round: u64,
    /// Unix timestamp from consensus commit.
    pub commit_timestamp_ms: TimestampMs,
    /// Digest of consensus output
    pub consensus_commit_digest: ConsensusCommitDigest,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize, JsonSchema)]
pub enum ConsensusDeterminedVersionAssignments {
    // Cancelled transaction version assignment.
    CancelledTransactions(Vec<(TransactionDigest, Vec<(ObjectID, SequenceNumber)>)>),
    CancelledTransactionsV2(
        Vec<(
            TransactionDigest,
            Vec<(ConsensusObjectSequenceKey, SequenceNumber)>,
        )>,
    ),
}

impl ConsensusDeterminedVersionAssignments {
    pub fn empty_for_testing() -> Self {
        Self::CancelledTransactions(Vec::new())
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct ConsensusCommitPrologueV3 {
    /// Epoch of the commit prologue transaction
    pub epoch: u64,
    /// Consensus round of the commit
    pub round: u64,
    /// The sub DAG index of the consensus commit. This field will be populated if there
    /// are multiple consensus commits per round.
    pub sub_dag_index: Option<u64>,
    /// Unix timestamp from consensus commit.
    pub commit_timestamp_ms: TimestampMs,
    /// Digest of consensus output
    pub consensus_commit_digest: ConsensusCommitDigest,
    /// Stores consensus handler determined shared object version assignments.
    pub consensus_determined_version_assignments: ConsensusDeterminedVersionAssignments,
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct ConsensusCommitPrologueV4 {
    /// Epoch of the commit prologue transaction
    pub epoch: u64,
    /// Consensus round of the commit
    pub round: u64,
    /// The sub DAG index of the consensus commit. This field will be populated if there
    /// are multiple consensus commits per round.
    pub sub_dag_index: Option<u64>,
    /// Unix timestamp from consensus commit.
    pub commit_timestamp_ms: TimestampMs,
    /// Digest of consensus output
    pub consensus_commit_digest: ConsensusCommitDigest,
    /// Stores consensus handler determined shared object version assignments.
    pub consensus_determined_version_assignments: ConsensusDeterminedVersionAssignments,
    /// Digest of any additional state computed by the consensus handler.
    /// Used to detect forking bugs as early as possible.
    pub additional_state_digest: AdditionalConsensusStateDigest,
}

// In practice, JWKs are about 500 bytes of json each, plus a bit more for the ID.
// 4096 should give us plenty of space for any imaginable JWK while preventing DoSes.
static MAX_TOTAL_JWK_SIZE: usize = 4096;

pub fn check_total_jwk_size(id: &JwkId, jwk: &JWK) -> bool {
    id.iss.len() + id.kid.len() + jwk.kty.len() + jwk.alg.len() + jwk.e.len() + jwk.n.len()
        <= MAX_TOTAL_JWK_SIZE
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ConsensusTransaction {
    /// Encodes an u64 unique tracking id to allow us trace a message between Sui and consensus.
    /// Use an byte array instead of u64 to ensure stable serialization.
    pub tracking_id: [u8; 8],
    pub kind: ConsensusTransactionKind,
}

impl ConsensusTransaction {
    /// Displays a ConsensusTransaction created locally by the validator, for example during submission to consensus.
    pub fn local_display(&self) -> String {
        match &self.kind {
            ConsensusTransactionKind::CertifiedTransaction(cert) => {
                format!("Certified({})", cert.digest())
            }
            ConsensusTransactionKind::CheckpointSignature(data) => {
                format!(
                    "CkptSig({}, {})",
                    data.summary.sequence_number,
                    data.summary.digest()
                )
            }
            ConsensusTransactionKind::CheckpointSignatureV2(data) => {
                format!(
                    "CkptSigV2({}, {})",
                    data.summary.sequence_number,
                    data.summary.digest()
                )
            }
            ConsensusTransactionKind::CheckpointSignatureV3(data) => {
                format!("CkptSigV3({}, {})", data.sequence_number, data.digest)
            }
            ConsensusTransactionKind::EndOfPublish(..) => "EOP".to_string(),
            ConsensusTransactionKind::CapabilityNotification(..) => "Cap".to_string(),
            ConsensusTransactionKind::CapabilityNotificationV2(..) => "CapV2".to_string(),
            ConsensusTransactionKind::NewJWKFetched(..) => "NewJWKFetched".to_string(),
            ConsensusTransactionKind::RandomnessStateUpdate(..) => "RandStateUpdate".to_string(),
            ConsensusTransactionKind::RandomnessDkgMessage(..) => "RandDkg".to_string(),
            ConsensusTransactionKind::RandomnessDkgConfirmation(..) => "RandDkgConf".to_string(),
            ConsensusTransactionKind::ExecutionTimeObservation(..) => "ExecTimeOb".to_string(),
            ConsensusTransactionKind::UserTransaction(tx) => {
                format!("User({})", tx.digest())
            }
            ConsensusTransactionKind::UserTransactionV2(tx) => {
                format!("UserV2({})", tx.tx().digest())
            }
            ConsensusTransactionKind::UpdateTransactionDenyConfig(msg) => {
                format!(
                    "UpdateDenyConfig({}, gen={})",
                    msg.authority().concise(),
                    msg.generation()
                )
            }
        }
    }
}

// Serialized ordinally - always append to end of enum
#[derive(Serialize, Deserialize, Clone, Hash, PartialEq, Eq, Ord, PartialOrd)]
pub enum ConsensusTransactionKey {
    Certificate(TransactionDigest),
    // V1: dedup by authority + sequence only (no digest)
    CheckpointSignature(AuthorityName, CheckpointSequenceNumber),
    EndOfPublish(AuthorityName),
    CapabilityNotification(AuthorityName, u64 /* generation */),
    // Key must include both id and jwk, because honest validators could be given multiple jwks for
    // the same id by malfunctioning providers.
    NewJWKFetched(Box<(AuthorityName, JwkId, JWK)>),
    RandomnessDkgMessage(AuthorityName),
    RandomnessDkgConfirmation(AuthorityName),
    ExecutionTimeObservation(AuthorityName, u64 /* generation */),
    // V2: dedup by authority + sequence + digest
    CheckpointSignatureV2(AuthorityName, CheckpointSequenceNumber, CheckpointDigest),
    // Deprecated.
    RandomnessStateUpdate,
    /// `(authority, generation)` — supersede by strictly-increasing generation.
    UpdateTransactionDenyConfig(AuthorityName, u64),
    // V3: dedup by authority + sequence + digest
    CheckpointSignatureV3(AuthorityName, CheckpointSequenceNumber, CheckpointDigest),
}

impl Debug for ConsensusTransactionKey {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Certificate(digest) => write!(f, "Certificate({:?})", digest),
            Self::CheckpointSignature(name, seq) => {
                write!(f, "CheckpointSignature({:?}, {:?})", name.concise(), seq)
            }
            Self::CheckpointSignatureV2(name, seq, digest) => write!(
                f,
                "CheckpointSignatureV2({:?}, {:?}, {:?})",
                name.concise(),
                seq,
                digest
            ),
            Self::CheckpointSignatureV3(name, seq, digest) => write!(
                f,
                "CheckpointSignatureV3({:?}, {:?}, {:?})",
                name.concise(),
                seq,
                digest
            ),
            Self::EndOfPublish(name) => write!(f, "EndOfPublish({:?})", name.concise()),
            Self::CapabilityNotification(name, generation) => write!(
                f,
                "CapabilityNotification({:?}, {:?})",
                name.concise(),
                generation
            ),
            Self::NewJWKFetched(key) => {
                let (authority, id, jwk) = &**key;
                write!(
                    f,
                    "NewJWKFetched({:?}, {:?}, {:?})",
                    authority.concise(),
                    id,
                    jwk
                )
            }
            Self::RandomnessDkgMessage(name) => {
                write!(f, "RandomnessDkgMessage({:?})", name.concise())
            }
            Self::RandomnessDkgConfirmation(name) => {
                write!(f, "RandomnessDkgConfirmation({:?})", name.concise())
            }
            Self::ExecutionTimeObservation(name, generation) => {
                write!(
                    f,
                    "ExecutionTimeObservation({:?}, {generation:?})",
                    name.concise()
                )
            }
            Self::RandomnessStateUpdate => {
                write!(f, "RandomnessStateUpdate")
            }
            Self::UpdateTransactionDenyConfig(name, generation) => write!(
                f,
                "UpdateTransactionDenyConfig({:?}, {generation:?})",
                name.concise()
            ),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Hash, Debug, PartialEq, Eq)]
pub enum SharedTransactionDenyConfig {
    V1(SharedTransactionDenyConfigV1),
    V2(SharedTransactionDenyConfigV2),
}

impl SharedTransactionDenyConfig {
    /// Upper bound on how far (in ms) a generation may run ahead of a receiving
    /// validator's wall clock before the update is ignored rather than applied.
    pub const MAX_GENERATION_FUTURE_DRIFT_MS: u64 = 60_000;

    pub fn authority(&self) -> AuthorityName {
        match self {
            Self::V1(inner) => inner.authority,
            Self::V2(inner) => inner.authority,
        }
    }

    pub fn version(&self) -> u64 {
        match self {
            Self::V1(_) => 1,
            Self::V2(_) => 2,
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::V1(inner) => inner.generation,
            Self::V2(inner) => inner.generation,
        }
    }

    pub fn rules(&self) -> Option<Cow<'_, TransactionDenyRules>> {
        match self {
            Self::V1(inner) => inner.rules.clone().map(|rules| Cow::Owned(rules.into())),
            Self::V2(inner) => inner.rules.as_ref().map(Cow::Borrowed),
        }
    }

    pub fn is_withdrawal(&self) -> bool {
        match self {
            Self::V1(inner) => inner.rules.is_none(),
            Self::V2(inner) => inner.rules.is_none(),
        }
    }

    /// Reject rules that are too large to share via consensus.
    pub fn check_share_limits(&self) -> Result<(), String> {
        match self {
            Self::V1(inner) => inner
                .rules
                .as_ref()
                .map_or(Ok(()), |rules| rules.check_share_limits()),
            Self::V2(inner) => inner
                .rules
                .as_ref()
                .map_or(Ok(()), |rules| rules.check_share_limits()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Hash, Debug, PartialEq, Eq)]
pub struct SharedTransactionDenyConfigV1 {
    /// Originating authority — must match consensus transaction source.
    pub authority: AuthorityName,
    /// Generation: ms since epoch (matches `CapabilityNotificationV2`). The receiver
    /// only accepts updates with strictly greater generation than the last accepted
    /// for that authority.
    pub generation: u64,
    /// `Some(rules)` = recommendation; `None` = withdraw a previous recommendation.
    pub rules: Option<TransactionDenyRulesV1>,
}

/// Adds `denied_signature_schemes` to the rules of V1.
#[derive(Serialize, Deserialize, Clone, Hash, Debug, PartialEq, Eq)]
pub struct SharedTransactionDenyConfigV2 {
    /// See `SharedTransactionDenyConfigV1::authority`.
    pub authority: AuthorityName,
    /// See `SharedTransactionDenyConfigV1::generation`.
    pub generation: u64,
    /// See `SharedTransactionDenyConfigV1::rules`.
    pub rules: Option<TransactionDenyRules>,
}

/// Deprecated in favor of AuthorityCapabilitiesV2
/// Used to advertise capabilities of each authority via consensus. This allows validators to
/// negotiate the creation of the ChangeEpoch transaction.
#[derive(Serialize, Deserialize, Clone, Hash)]
pub struct AuthorityCapabilitiesV1 {
    /// Originating authority - must match consensus transaction source.
    pub authority: AuthorityName,
    /// Generation number set by sending authority. Used to determine which of multiple
    /// AuthorityCapabilities messages from the same authority is the most recent.
    ///
    /// (Currently, we just set this to the current time in milliseconds since the epoch, but this
    /// should not be interpreted as a timestamp.)
    pub generation: u64,

    /// ProtocolVersions that the authority supports.
    pub supported_protocol_versions: SupportedProtocolVersions,

    /// The ObjectRefs of all versions of system packages that the validator possesses.
    /// Used to determine whether to do a framework/movestdlib upgrade.
    pub available_system_packages: Vec<ObjectRef>,
}

impl Debug for AuthorityCapabilitiesV1 {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityCapabilities")
            .field("authority", &self.authority.concise())
            .field("generation", &self.generation)
            .field(
                "supported_protocol_versions",
                &self.supported_protocol_versions,
            )
            .field("available_system_packages", &self.available_system_packages)
            .finish()
    }
}

/// Used to advertise capabilities of each authority via consensus. This allows validators to
/// negotiate the creation of the ChangeEpoch transaction.
#[derive(Serialize, Deserialize, Clone, Hash)]
pub struct AuthorityCapabilitiesV2 {
    /// Originating authority - must match transaction source authority from consensus.
    pub authority: AuthorityName,
    /// Generation number set by sending authority. Used to determine which of multiple
    /// AuthorityCapabilities messages from the same authority is the most recent.
    ///
    /// (Currently, we just set this to the current time in milliseconds since the epoch, but this
    /// should not be interpreted as a timestamp.)
    pub generation: u64,

    /// ProtocolVersions that the authority supports.
    pub supported_protocol_versions: SupportedProtocolVersionsWithHashes,

    /// The ObjectRefs of all versions of system packages that the validator possesses.
    /// Used to determine whether to do a framework/movestdlib upgrade.
    pub available_system_packages: Vec<ObjectRef>,
}

impl Debug for AuthorityCapabilitiesV2 {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorityCapabilities")
            .field("authority", &self.authority.concise())
            .field("generation", &self.generation)
            .field(
                "supported_protocol_versions",
                &self.supported_protocol_versions,
            )
            .field("available_system_packages", &self.available_system_packages)
            .finish()
    }
}

impl AuthorityCapabilitiesV2 {
    pub fn new(
        authority: AuthorityName,
        chain: Chain,
        supported_protocol_versions: SupportedProtocolVersions,
        available_system_packages: Vec<ObjectRef>,
    ) -> Self {
        let generation = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Sui did not exist prior to 1970")
            .as_millis()
            .try_into()
            .expect("This build of sui is not supported in the year 500,000,000");
        Self {
            authority,
            generation,
            supported_protocol_versions:
                SupportedProtocolVersionsWithHashes::from_supported_versions(
                    supported_protocol_versions,
                    chain,
                ),
            available_system_packages,
        }
    }
}

/// Used to share estimates of transaction execution times with other validators for
/// congestion control.
#[derive(Debug, Default, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct ExecutionTimeObservation {
    /// Originating authority - must match transaction source authority from consensus.
    pub authority: AuthorityName,
    /// Generation number set by sending authority. Used to determine which of multiple
    /// ExecutionTimeObservation messages from the same authority is the most recent.
    pub generation: u64,

    /// Estimated execution durations by key.
    pub estimates: Vec<(ExecutionTimeObservationKey, Duration)>,
}

impl ExecutionTimeObservation {
    pub fn new(
        authority: AuthorityName,
        generation: u64,
        estimates: Vec<(ExecutionTimeObservationKey, Duration)>,
    ) -> Self {
        Self {
            authority,
            generation,
            estimates,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum ConsensusTransactionKind {
    CertifiedTransaction(Box<CertifiedTransaction>),
    CheckpointSignature(Box<CheckpointSignatureMessage>), // deprecated, use CheckpointSignatureV2
    EndOfPublish(AuthorityName),

    CapabilityNotification(AuthorityCapabilitiesV1), // deprecated, use CapabilityNotificationV2

    NewJWKFetched(AuthorityName, JwkId, JWK),
    RandomnessStateUpdate(u64, Vec<u8>), // deprecated
    // DKG is used to generate keys for use in the random beacon protocol.
    // `RandomnessDkgMessage` is sent out at start-of-epoch to initiate the process.
    // Contents are a serialized `fastcrypto_threshold::dkg::Message`.
    RandomnessDkgMessage(AuthorityName, Vec<u8>),
    // `RandomnessDkgConfirmation` is the second DKG message, sent as soon as a threshold amount of
    // `RandomnessDkgMessages` have been received locally, to complete the key generation process.
    // Contents are a serialized `fastcrypto_threshold::dkg::Confirmation`.
    RandomnessDkgConfirmation(AuthorityName, Vec<u8>),

    CapabilityNotificationV2(AuthorityCapabilitiesV2),

    UserTransaction(Box<Transaction>),

    ExecutionTimeObservation(ExecutionTimeObservation),
    // V2: dedup by authority + sequence + digest
    CheckpointSignatureV2(Box<CheckpointSignatureMessage>),

    // UserTransactionV2 commits to verified claims about the transaction:
    // - AddressAliases: specific object versions used for signature verification
    // - ImmutableInputObjects: object IDs that are immutable (to avoid locking them)
    UserTransactionV2(Box<PlainTransactionWithClaims>),

    /// Recommended `TransactionDenyConfig` settings broadcast by an authority for peers
    /// to use. Application of recommended rules by receiving validators is opt-in.
    UpdateTransactionDenyConfig(Box<SharedTransactionDenyConfig>),

    /// Like V2, but has the digest of the checkpoint summary and not the summary.
    CheckpointSignatureV3(Box<CheckpointSignatureMessageV3>),
}

impl ConsensusTransactionKind {
    pub fn as_user_transaction(&self) -> Option<&Transaction> {
        match self {
            ConsensusTransactionKind::UserTransactionV2(tx) => Some(tx.tx()),
            _ => None,
        }
    }

    pub fn into_user_transaction(self) -> Option<Transaction> {
        match self {
            ConsensusTransactionKind::UserTransactionV2(tx) => Some(tx.into_tx()),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::large_enum_variant)]
pub enum VersionedDkgMessage {
    V0(), // deprecated
    V1(dkg_v1::Message<bls12381::G2Element, bls12381::G2Element>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VersionedDkgConfirmation {
    V0(), // deprecated
    V1(dkg_v1::Confirmation<bls12381::G2Element>),
}

impl Debug for VersionedDkgMessage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            VersionedDkgMessage::V0() => write!(f, "Deprecated VersionedDkgMessage version 0"),
            VersionedDkgMessage::V1(msg) => write!(
                f,
                "DKG V1 Message with sender={}, vss_pk.degree={}, encrypted_shares.len()={}",
                msg.sender,
                msg.vss_pk.degree(),
                msg.encrypted_shares.len(),
            ),
        }
    }
}

impl VersionedDkgMessage {
    pub fn sender(&self) -> u16 {
        match self {
            VersionedDkgMessage::V0() => panic!("BUG: invalid VersionedDkgMessage version"),
            VersionedDkgMessage::V1(msg) => msg.sender,
        }
    }

    pub fn create(
        dkg_version: u64,
        party: &dkg_v1::Party<bls12381::G2Element, bls12381::G2Element>,
    ) -> FastCryptoResult<VersionedDkgMessage> {
        assert_eq!(dkg_version, 1, "BUG: invalid DKG version");
        let msg = party.create_message(&mut rand::thread_rng())?;
        Ok(VersionedDkgMessage::V1(msg))
    }

    pub fn unwrap_v1(self) -> dkg_v1::Message<bls12381::G2Element, bls12381::G2Element> {
        match self {
            VersionedDkgMessage::V1(msg) => msg,
            _ => panic!("BUG: expected V1 message"),
        }
    }

    pub fn is_valid_version(&self, dkg_version: u64) -> bool {
        matches!((self, dkg_version), (VersionedDkgMessage::V1(_), 1))
    }
}

impl VersionedDkgConfirmation {
    pub fn sender(&self) -> u16 {
        match self {
            VersionedDkgConfirmation::V0() => {
                panic!("BUG: invalid VersionedDkgConfirmation version")
            }
            VersionedDkgConfirmation::V1(msg) => msg.sender,
        }
    }

    pub fn num_of_complaints(&self) -> usize {
        match self {
            VersionedDkgConfirmation::V0() => {
                panic!("BUG: invalid VersionedDkgConfirmation version")
            }
            VersionedDkgConfirmation::V1(msg) => msg.complaints.len(),
        }
    }

    pub fn as_v1(&self) -> Option<&dkg_v1::Confirmation<bls12381::G2Element>> {
        match self {
            VersionedDkgConfirmation::V1(msg) => Some(msg),
            _ => None,
        }
    }

    pub fn is_valid_version(&self, dkg_version: u64) -> bool {
        matches!((self, dkg_version), (VersionedDkgConfirmation::V1(_), 1))
    }
}

impl ConsensusTransaction {
    pub fn new_user_transaction_v2_message(
        authority: &AuthorityName,
        tx: PlainTransactionWithClaims,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        let tx_digest = tx.tx().digest();
        tx_digest.hash(&mut hasher);
        authority.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::UserTransactionV2(Box::new(tx)),
        }
    }

    pub fn new_checkpoint_signature_message_v2(data: CheckpointSignatureMessage) -> Self {
        let mut hasher = DefaultHasher::new();
        data.summary.auth_sig().signature.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::CheckpointSignatureV2(Box::new(data)),
        }
    }

    pub fn new_checkpoint_signature_message_v3(data: CheckpointSignatureMessageV3) -> Self {
        let mut hasher = DefaultHasher::new();
        data.bls_sig.signature.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::CheckpointSignatureV3(Box::new(data)),
        }
    }

    pub fn new_end_of_publish(authority: AuthorityName) -> Self {
        let mut hasher = DefaultHasher::new();
        authority.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::EndOfPublish(authority),
        }
    }

    pub fn new_capability_notification_v2(capabilities: AuthorityCapabilitiesV2) -> Self {
        let mut hasher = DefaultHasher::new();
        capabilities.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::CapabilityNotificationV2(capabilities),
        }
    }

    pub fn new_jwk_fetched(authority: AuthorityName, id: JwkId, jwk: JWK) -> Self {
        let mut hasher = DefaultHasher::new();
        id.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::NewJWKFetched(authority, id, jwk),
        }
    }

    pub fn new_randomness_dkg_message(
        authority: AuthorityName,
        versioned_message: &VersionedDkgMessage,
    ) -> Self {
        let message =
            bcs::to_bytes(versioned_message).expect("message serialization should not fail");
        let mut hasher = DefaultHasher::new();
        message.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::RandomnessDkgMessage(authority, message),
        }
    }
    pub fn new_randomness_dkg_confirmation(
        authority: AuthorityName,
        versioned_confirmation: &VersionedDkgConfirmation,
    ) -> Self {
        let confirmation =
            bcs::to_bytes(versioned_confirmation).expect("message serialization should not fail");
        let mut hasher = DefaultHasher::new();
        confirmation.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::RandomnessDkgConfirmation(authority, confirmation),
        }
    }

    pub fn new_execution_time_observation(observation: ExecutionTimeObservation) -> Self {
        let mut hasher = DefaultHasher::new();
        observation.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::ExecutionTimeObservation(observation),
        }
    }

    pub fn new_update_transaction_deny_config(msg: SharedTransactionDenyConfig) -> Self {
        let mut hasher = DefaultHasher::new();
        msg.hash(&mut hasher);
        let tracking_id = hasher.finish().to_le_bytes();
        Self {
            tracking_id,
            kind: ConsensusTransactionKind::UpdateTransactionDenyConfig(Box::new(msg)),
        }
    }

    pub fn get_tracking_id(&self) -> u64 {
        (&self.tracking_id[..])
            .read_u64::<BigEndian>()
            .unwrap_or_default()
    }

    pub fn key(&self) -> ConsensusTransactionKey {
        match &self.kind {
            ConsensusTransactionKind::CertifiedTransaction(cert) => {
                ConsensusTransactionKey::Certificate(*cert.digest())
            }
            ConsensusTransactionKind::CheckpointSignature(data) => {
                ConsensusTransactionKey::CheckpointSignature(
                    data.summary.auth_sig().authority,
                    data.summary.sequence_number,
                )
            }
            ConsensusTransactionKind::CheckpointSignatureV2(data) => {
                ConsensusTransactionKey::CheckpointSignatureV2(
                    data.summary.auth_sig().authority,
                    data.summary.sequence_number,
                    *data.summary.digest(),
                )
            }
            ConsensusTransactionKind::CheckpointSignatureV3(data) => {
                ConsensusTransactionKey::CheckpointSignatureV3(
                    data.bls_sig.authority,
                    data.sequence_number,
                    data.digest,
                )
            }
            ConsensusTransactionKind::EndOfPublish(authority) => {
                ConsensusTransactionKey::EndOfPublish(*authority)
            }
            ConsensusTransactionKind::CapabilityNotification(cap) => {
                ConsensusTransactionKey::CapabilityNotification(cap.authority, cap.generation)
            }
            ConsensusTransactionKind::CapabilityNotificationV2(cap) => {
                ConsensusTransactionKey::CapabilityNotification(cap.authority, cap.generation)
            }
            ConsensusTransactionKind::NewJWKFetched(authority, id, key) => {
                ConsensusTransactionKey::NewJWKFetched(Box::new((
                    *authority,
                    id.clone(),
                    key.clone(),
                )))
            }
            ConsensusTransactionKind::RandomnessStateUpdate(_, _) => {
                debug_fatal!(
                    "there should never be a RandomnessStateUpdate with SequencedConsensusTransactionKind::External"
                );
                ConsensusTransactionKey::RandomnessStateUpdate
            }
            ConsensusTransactionKind::RandomnessDkgMessage(authority, _) => {
                ConsensusTransactionKey::RandomnessDkgMessage(*authority)
            }
            ConsensusTransactionKind::RandomnessDkgConfirmation(authority, _) => {
                ConsensusTransactionKey::RandomnessDkgConfirmation(*authority)
            }
            ConsensusTransactionKind::UserTransaction(tx) => {
                // Use the same key format as ConsensusTransactionKind::CertifiedTransaction,
                // because existing usages of ConsensusTransactionKey should not differentiate
                // between CertifiedTransaction and UserTransaction.
                ConsensusTransactionKey::Certificate(*tx.digest())
            }
            ConsensusTransactionKind::UserTransactionV2(tx) => {
                // Use the same key format as ConsensusTransactionKind::CertifiedTransaction,
                // because existing usages of ConsensusTransactionKey should not differentiate
                // between CertifiedTransaction and UserTransactionV2.
                ConsensusTransactionKey::Certificate(*tx.tx().digest())
            }
            ConsensusTransactionKind::ExecutionTimeObservation(msg) => {
                ConsensusTransactionKey::ExecutionTimeObservation(msg.authority, msg.generation)
            }
            ConsensusTransactionKind::UpdateTransactionDenyConfig(msg) => {
                ConsensusTransactionKey::UpdateTransactionDenyConfig(
                    msg.authority(),
                    msg.generation(),
                )
            }
        }
    }

    pub fn is_dkg(&self) -> bool {
        matches!(
            self.kind,
            ConsensusTransactionKind::RandomnessDkgMessage(_, _)
                | ConsensusTransactionKind::RandomnessDkgConfirmation(_, _)
        )
    }

    pub fn is_user_transaction(&self) -> bool {
        // CertifiedTransaction and UserTransaction are unused and not accepted now.
        matches!(self.kind, ConsensusTransactionKind::UserTransactionV2(_))
    }

    pub fn is_end_of_publish(&self) -> bool {
        matches!(self.kind, ConsensusTransactionKind::EndOfPublish(_))
    }
}

#[test]
fn test_shared_transaction_deny_config_bcs_roundtrip() {
    use crate::base_types::{ObjectID, SuiAddress};
    use crate::transaction_deny_rules::TransactionDenyRules;
    use std::collections::BTreeSet;

    let authority = AuthorityName::new([7u8; 96]);
    let mut rules = TransactionDenyRules::default();
    rules.object_deny_list.insert(ObjectID::new([1u8; 32]));
    rules.object_deny_list.insert(ObjectID::new([2u8; 32]));
    rules
        .address_deny_list
        .insert(SuiAddress::from_bytes([3u8; 32]).unwrap());
    rules.user_transaction_disabled = true;
    let mut providers: BTreeSet<String> = BTreeSet::new();
    providers.insert("Google".to_string());
    rules.zklogin_disabled_providers = providers;
    rules
        .denied_signature_schemes
        .insert(crate::crypto::SignatureScheme::Secp256r1.into());

    let msg = SharedTransactionDenyConfig::V2(SharedTransactionDenyConfigV2 {
        authority,
        generation: 12345,
        rules: Some(rules),
    });
    let consensus_tx = ConsensusTransaction::new_update_transaction_deny_config(msg.clone());

    // Round-trip the full ConsensusTransaction wire format. This is exactly what
    // mysticeti_adapter sends and consensus_validator parses on receive.
    let bytes = bcs::to_bytes(&consensus_tx).unwrap();
    let decoded: ConsensusTransaction = bcs::from_bytes(&bytes).unwrap();
    assert_eq!(decoded.tracking_id, consensus_tx.tracking_id);
    let decoded_msg = match decoded.kind {
        ConsensusTransactionKind::UpdateTransactionDenyConfig(m) => *m,
        other => panic!("unexpected kind: {other:?}"),
    };
    assert_eq!(decoded_msg, msg);

    // The dedup key must be (authority, generation), letting receivers ignore
    // out-of-order replays of older generations from the same authority.
    let key = consensus_tx.key();
    match key {
        ConsensusTransactionKey::UpdateTransactionDenyConfig(name, generation) => {
            assert_eq!(name, authority);
            assert_eq!(generation, 12345);
        }
        other => panic!("unexpected key: {other:?}"),
    }
}

#[test]
fn test_shared_transaction_deny_config_withdrawal_bcs_roundtrip() {
    let authority = AuthorityName::new([9u8; 96]);
    let msg = SharedTransactionDenyConfig::V1(SharedTransactionDenyConfigV1 {
        authority,
        generation: 99,
        rules: None,
    });
    let consensus_tx = ConsensusTransaction::new_update_transaction_deny_config(msg.clone());
    let bytes = bcs::to_bytes(&consensus_tx).unwrap();
    let decoded: ConsensusTransaction = bcs::from_bytes(&bytes).unwrap();
    let decoded_msg = match decoded.kind {
        ConsensusTransactionKind::UpdateTransactionDenyConfig(m) => *m,
        other => panic!("unexpected kind: {other:?}"),
    };
    assert_eq!(decoded_msg, msg);
    assert!(decoded_msg.rules().is_none());
}

#[test]
fn test_jwk_compatibility() {
    // Ensure that the JWK and JwkId structs in fastcrypto do not change formats.
    // If this test breaks DO NOT JUST UPDATE THE EXPECTED BYTES. Instead, add a local JWK or
    // JwkId struct that mirrors the fastcrypto struct, use it in AuthenticatorStateUpdate, and
    // add Into/From as necessary.
    let jwk = JWK {
        kty: "a".to_string(),
        e: "b".to_string(),
        n: "c".to_string(),
        alg: "d".to_string(),
    };

    let expected_jwk_bytes = vec![1, 97, 1, 98, 1, 99, 1, 100];
    let jwk_bcs = bcs::to_bytes(&jwk).unwrap();
    assert_eq!(jwk_bcs, expected_jwk_bytes);

    let id = JwkId {
        iss: "abc".to_string(),
        kid: "def".to_string(),
    };

    let expected_id_bytes = vec![3, 97, 98, 99, 3, 100, 101, 102];
    let id_bcs = bcs::to_bytes(&id).unwrap();
    assert_eq!(id_bcs, expected_id_bytes);
}
