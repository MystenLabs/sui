// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{fmt, hash::Hash, ops::Deref, sync::Arc};

use bytes::Bytes;
use consensus_config::{
    Authority, AuthorityIndex, DefaultHashFunction, Epoch, PqProtocolKeySignature, ProtocolKeyPair,
    ProtocolKeySignature,
};
use consensus_types::block::{BlockDigest, BlockRef, BlockTimestampMs, Round, TransactionIndex};
use enum_dispatch::enum_dispatch;
use fastcrypto::{error::FastCryptoError, hash::HashFunction};
use itertools::Itertools as _;
use serde::{Deserialize, Serialize};
use shared_crypto::intent::{Intent, IntentMessage, IntentScope};

use crate::{
    commit::CommitVote,
    context::Context,
    ensure,
    error::{ConsensusError, ConsensusResult},
};

pub(crate) const GENESIS_ROUND: Round = 0;

/// Sui transaction in serialised bytes
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize, Default, Debug)]
pub struct Transaction {
    data: Bytes,
}

impl Transaction {
    pub fn new(data: Vec<u8>) -> Self {
        Self { data: data.into() }
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    pub fn into_data(self) -> Bytes {
        self.data
    }
}
/// Votes on transactions in a specific block.
/// Reject votes are explicit. The rest of transactions in the block receive implicit accept votes.
// TODO: look into making fields `pub`.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct BlockTransactionVotes {
    pub(crate) block_ref: BlockRef,
    pub(crate) rejects: Vec<TransactionIndex>,
}

/// Maximum number of transaction vote targets in a V3 block. The proposer and the block verifier
/// must use the same limit, which bounds the cost of block verification and vote tracking.
pub(crate) fn max_transaction_vote_targets(context: &Context) -> usize {
    context.protocol_config.gc_depth().max(1) as usize * context.committee.size()
}

/// A block includes references to previous round blocks and transactions that the authority
/// considers valid.
/// Well behaved authorities produce at most one block per round, but malicious authorities can
/// equivocate.
#[allow(private_interfaces)]
#[derive(Clone, Deserialize, Serialize)]
#[enum_dispatch(BlockAPI)]
pub enum Block {
    V1(BlockV1),
    V2(BlockV2),
    V3(BlockV3),
}

/// What local state holds at a slot. Callers of the ancestor resolver need only tell
/// these three apart, so nothing materialises the full candidate list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotDigest {
    Absent,
    Unique(BlockDigest),
    Equivocated,
}

impl Block {
    /// Returns this block with its ancestors replaced.
    pub(crate) fn with_ancestors(mut self, ancestors: Vec<BlockRef>) -> Self {
        match &mut self {
            Block::V1(block) => block.ancestors = ancestors,
            Block::V2(block) => block.ancestors = ancestors,
            Block::V3(block) => block.ancestors = ancestors,
        }
        self
    }
}

#[allow(private_interfaces)]
#[enum_dispatch]
pub trait BlockAPI {
    fn epoch(&self) -> Epoch;
    fn round(&self) -> Round;
    fn author(&self) -> AuthorityIndex;
    fn slot(&self) -> Slot;
    fn timestamp_ms(&self) -> BlockTimestampMs;
    fn ancestors(&self) -> &[BlockRef];

    /// Transactions included in this block.
    fn transactions(&self) -> &[Transaction];
    fn transactions_data(&self) -> Vec<&[u8]>;

    /// Votes on if a transaction should be accepted or rejected.
    fn transaction_votes(&self) -> &[BlockTransactionVotes];

    /// Highest round for which this block does not carry implicit accept votes.
    /// V1 and V2 use the genesis round because they have no cutoff.
    fn transaction_votes_cutoff_round(&self) -> Round;

    /// Votes on commits observed by this authority.
    fn commit_votes(&self) -> &[CommitVote];

    fn misbehavior_reports(&self) -> &[MisbehaviorReport];
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct BlockV1 {
    epoch: Epoch,
    round: Round,
    author: AuthorityIndex,
    timestamp_ms: BlockTimestampMs,
    ancestors: Vec<BlockRef>,
    transactions: Vec<Transaction>,
    commit_votes: Vec<CommitVote>,
    misbehavior_reports: Vec<MisbehaviorReport>,
}

impl BlockV1 {
    pub(crate) fn new(
        epoch: Epoch,
        round: Round,
        author: AuthorityIndex,
        timestamp_ms: BlockTimestampMs,
        ancestors: Vec<BlockRef>,
        transactions: Vec<Transaction>,
        commit_votes: Vec<CommitVote>,
        misbehavior_reports: Vec<MisbehaviorReport>,
    ) -> BlockV1 {
        Self {
            epoch,
            round,
            author,
            timestamp_ms,
            ancestors,
            transactions,
            commit_votes,
            misbehavior_reports,
        }
    }

    fn genesis_block(context: &Context, author: AuthorityIndex) -> Self {
        Self {
            epoch: context.committee.epoch(),
            round: GENESIS_ROUND,
            author,
            timestamp_ms: context.epoch_start_timestamp_ms,
            ancestors: vec![],
            transactions: vec![],
            commit_votes: vec![],
            misbehavior_reports: vec![],
        }
    }
}

impl BlockAPI for BlockV1 {
    fn epoch(&self) -> Epoch {
        self.epoch
    }

    fn round(&self) -> Round {
        self.round
    }

    fn author(&self) -> AuthorityIndex {
        self.author
    }

    fn slot(&self) -> Slot {
        Slot::new(self.round, self.author)
    }

    fn timestamp_ms(&self) -> BlockTimestampMs {
        self.timestamp_ms
    }

    fn ancestors(&self) -> &[BlockRef] {
        &self.ancestors
    }

    fn transactions(&self) -> &[Transaction] {
        &self.transactions
    }

    fn transactions_data(&self) -> Vec<&[u8]> {
        self.transactions.iter().map(|t| t.data()).collect()
    }

    fn transaction_votes(&self) -> &[BlockTransactionVotes] {
        &[]
    }

    fn transaction_votes_cutoff_round(&self) -> Round {
        GENESIS_ROUND
    }

    fn commit_votes(&self) -> &[CommitVote] {
        &self.commit_votes
    }

    fn misbehavior_reports(&self) -> &[MisbehaviorReport] {
        &self.misbehavior_reports
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct BlockV2 {
    epoch: Epoch,
    round: Round,
    author: AuthorityIndex,
    timestamp_ms: BlockTimestampMs,
    ancestors: Vec<BlockRef>,
    transactions: Vec<Transaction>,
    transaction_votes: Vec<BlockTransactionVotes>,
    commit_votes: Vec<CommitVote>,
    misbehavior_reports: Vec<MisbehaviorReport>,
}

impl BlockV2 {
    pub(crate) fn new(
        epoch: Epoch,
        round: Round,
        author: AuthorityIndex,
        timestamp_ms: BlockTimestampMs,
        ancestors: Vec<BlockRef>,
        transactions: Vec<Transaction>,
        transaction_votes: Vec<BlockTransactionVotes>,
        commit_votes: Vec<CommitVote>,
        misbehavior_reports: Vec<MisbehaviorReport>,
    ) -> BlockV2 {
        Self {
            epoch,
            round,
            author,
            timestamp_ms,
            ancestors,
            transactions,
            transaction_votes,
            commit_votes,
            misbehavior_reports,
        }
    }

    fn genesis_block(context: &Context, author: AuthorityIndex) -> Self {
        Self {
            epoch: context.committee.epoch(),
            round: GENESIS_ROUND,
            author,
            timestamp_ms: context.epoch_start_timestamp_ms,
            ancestors: vec![],
            transactions: vec![],
            transaction_votes: vec![],
            commit_votes: vec![],
            misbehavior_reports: vec![],
        }
    }
}

impl BlockAPI for BlockV2 {
    fn epoch(&self) -> Epoch {
        self.epoch
    }

    fn round(&self) -> Round {
        self.round
    }

    fn author(&self) -> AuthorityIndex {
        self.author
    }

    fn slot(&self) -> Slot {
        Slot::new(self.round, self.author)
    }

    fn timestamp_ms(&self) -> BlockTimestampMs {
        self.timestamp_ms
    }

    fn ancestors(&self) -> &[BlockRef] {
        &self.ancestors
    }

    fn transactions(&self) -> &[Transaction] {
        &self.transactions
    }

    fn transactions_data(&self) -> Vec<&[u8]> {
        self.transactions.iter().map(|t| t.data()).collect()
    }

    fn transaction_votes(&self) -> &[BlockTransactionVotes] {
        &self.transaction_votes
    }

    fn transaction_votes_cutoff_round(&self) -> Round {
        GENESIS_ROUND
    }

    fn commit_votes(&self) -> &[CommitVote] {
        &self.commit_votes
    }

    fn misbehavior_reports(&self) -> &[MisbehaviorReport] {
        &self.misbehavior_reports
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct BlockV3 {
    epoch: Epoch,
    round: Round,
    author: AuthorityIndex,
    timestamp_ms: BlockTimestampMs,
    ancestors: Vec<BlockRef>,
    transactions: Vec<Transaction>,
    transaction_votes: Vec<BlockTransactionVotes>,
    transaction_votes_cutoff_round: Round,
    commit_votes: Vec<CommitVote>,
    misbehavior_reports: Vec<MisbehaviorReport>,
}

#[allow(dead_code)]
impl BlockV3 {
    pub(crate) fn new(
        epoch: Epoch,
        round: Round,
        author: AuthorityIndex,
        timestamp_ms: BlockTimestampMs,
        ancestors: Vec<BlockRef>,
        transactions: Vec<Transaction>,
        transaction_votes: Vec<BlockTransactionVotes>,
        transaction_votes_cutoff_round: Round,
        commit_votes: Vec<CommitVote>,
        misbehavior_reports: Vec<MisbehaviorReport>,
    ) -> BlockV3 {
        Self {
            epoch,
            round,
            author,
            timestamp_ms,
            ancestors,
            transactions,
            transaction_votes,
            transaction_votes_cutoff_round,
            commit_votes,
            misbehavior_reports,
        }
    }

    fn genesis_block(context: &Context, author: AuthorityIndex) -> Self {
        Self {
            epoch: context.committee.epoch(),
            round: GENESIS_ROUND,
            author,
            timestamp_ms: context.epoch_start_timestamp_ms,
            ancestors: vec![],
            transactions: vec![],
            transaction_votes: vec![],
            transaction_votes_cutoff_round: GENESIS_ROUND,
            commit_votes: vec![],
            misbehavior_reports: vec![],
        }
    }
}

impl BlockAPI for BlockV3 {
    fn epoch(&self) -> Epoch {
        self.epoch
    }

    fn round(&self) -> Round {
        self.round
    }

    fn author(&self) -> AuthorityIndex {
        self.author
    }

    fn slot(&self) -> Slot {
        Slot::new(self.round, self.author)
    }

    fn timestamp_ms(&self) -> BlockTimestampMs {
        self.timestamp_ms
    }

    fn ancestors(&self) -> &[BlockRef] {
        &self.ancestors
    }

    fn transactions(&self) -> &[Transaction] {
        &self.transactions
    }

    fn transactions_data(&self) -> Vec<&[u8]> {
        self.transactions.iter().map(|t| t.data()).collect()
    }

    fn transaction_votes(&self) -> &[BlockTransactionVotes] {
        &self.transaction_votes
    }

    fn transaction_votes_cutoff_round(&self) -> Round {
        self.transaction_votes_cutoff_round
    }

    fn commit_votes(&self) -> &[CommitVote] {
        &self.commit_votes
    }

    fn misbehavior_reports(&self) -> &[MisbehaviorReport] {
        &self.misbehavior_reports
    }
}

/// Slot is the position of blocks in the DAG. It can contain 0, 1 or multiple blocks
/// from the same authority at the same round.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Hash)]
pub struct Slot {
    pub round: Round,
    pub authority: AuthorityIndex,
}

impl Slot {
    pub fn new(round: Round, authority: AuthorityIndex) -> Self {
        Self { round, authority }
    }

    pub fn new_for_test(round: Round, authority: u32) -> Self {
        Self {
            round,
            authority: AuthorityIndex::new_for_test(authority),
        }
    }
}

impl From<BlockRef> for Slot {
    fn from(value: BlockRef) -> Self {
        Slot::new(value.round, value.author)
    }
}

// TODO: re-evaluate formats for production debugging.
impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.authority, self.round)
    }
}

impl fmt::Debug for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self)
    }
}

/// A Block with its signature, before they are verified.
///
/// Note: `BlockDigest` is computed over this struct, so any added field (without `#[serde(skip)]`)
/// will affect the values of `BlockDigest` and `BlockRef`.
#[derive(Deserialize, Serialize)]
pub(crate) struct SignedBlock {
    inner: Block,
    signature: Bytes,
}

impl SignedBlock {
    /// Reassembles a block and an existing signature. The result is unverified:
    /// the signature is not checked against the block until verification.
    pub(crate) fn from_parts(inner: Block, signature: Bytes) -> Self {
        Self { inner, signature }
    }

    /// Should only be used when constructing the genesis blocks
    pub(crate) fn new_genesis(block: Block) -> Self {
        Self {
            inner: block,
            signature: Bytes::default(),
        }
    }

    /// Signs `block` with `protocol_keypair`. A key pair with an FN-DSA-512 key signs with both
    /// keys, so it must have that key only when the committee has the key for the author.
    pub(crate) fn new(block: Block, protocol_keypair: &ProtocolKeyPair) -> ConsensusResult<Self> {
        let signature = compute_block_signature(&block, protocol_keypair)?;
        Ok(Self {
            inner: block,
            signature,
        })
    }

    pub(crate) fn signature(&self) -> &Bytes {
        &self.signature
    }

    /// This method only verifies this block's signature. Verification of the full block
    /// should be done via BlockVerifier.
    pub(crate) fn verify_signature(&self, context: &Context) -> ConsensusResult<()> {
        let block = &self.inner;
        let committee = &context.committee;
        ensure!(
            committee.is_valid_index(block.author()),
            ConsensusError::InvalidAuthorityIndex {
                loc: format!("verifying signature {}", block.slot()),
                index: block.author(),
                max: committee.size() - 1
            }
        );
        let authority = committee.authority(block.author());
        verify_block_signature(block, self.signature(), authority)
    }

    /// Serialises the block using the bcs serializer
    pub(crate) fn serialize(&self) -> Result<Bytes, bcs::Error> {
        let bytes = bcs::to_bytes(self)?;
        Ok(bytes.into())
    }

    /// Clears signature for testing.
    #[cfg(test)]
    pub(crate) fn clear_signature(&mut self) {
        self.signature = Bytes::default();
    }
}

/// Digest of a block, covering all `Block` fields without its signature.
/// This is used during Block signing and signature verification.
/// This should never be used outside of this file, to avoid confusion with `BlockDigest`.
#[derive(Serialize, Deserialize)]
struct InnerBlockDigest([u8; consensus_config::DIGEST_LENGTH]);

/// Computes the digest of a Block, only for signing and verifications.
fn compute_inner_block_digest(block: &Block) -> ConsensusResult<InnerBlockDigest> {
    let mut hasher = DefaultHashFunction::new();
    bcs::serialize_into(&mut hasher, block).map_err(ConsensusError::SerializationFailure)?;
    Ok(InnerBlockDigest(hasher.finalize().into()))
}

/// Wrap a InnerBlockDigest in the intent message.
fn to_consensus_block_intent(digest: InnerBlockDigest) -> IntentMessage<InnerBlockDigest> {
    IntentMessage::new(Intent::consensus_app(IntentScope::ConsensusBlock), digest)
}

/// Process for signing a block & verifying a block signature:
/// 1. Compute the digest of `Block`.
/// 2. Wrap the digest in `IntentMessage`.
/// 3. Sign the serialized `IntentMessage`, or verify signature against it.
///
/// An author with an FN-DSA-512 protocol key signs the same message with both keys. Its
/// signature is the Ed25519 signature followed by the FN-DSA-512 signature.
fn compute_block_signature(
    block: &Block,
    protocol_keypair: &ProtocolKeyPair,
) -> ConsensusResult<Bytes> {
    let message = block_signing_message(block)?;
    let signature = protocol_keypair.sign(&message);
    let Some(pq_key) = protocol_keypair.pq_key() else {
        return Ok(Bytes::copy_from_slice(signature.to_bytes()));
    };
    let pq_signature = pq_key.sign(&message);
    Ok([signature.to_bytes(), pq_signature.to_bytes()]
        .concat()
        .into())
}

/// The keys of the author in the committee decide which signatures the block must carry. The
/// signature bytes do not, so a relay cannot drop the FN-DSA-512 signature of an author that
/// has an FN-DSA-512 key.
fn verify_block_signature(
    block: &Block,
    signature: &[u8],
    author: &Authority,
) -> ConsensusResult<()> {
    let message = block_signing_message(block)?;
    let (signature, pq_signature) = match &author.pq_protocol_key {
        None => (signature, None),
        Some(pq_protocol_key) => {
            ensure!(
                signature.len() == ProtocolKeySignature::LENGTH + PqProtocolKeySignature::LENGTH,
                ConsensusError::MalformedSignature(FastCryptoError::InputLengthWrong(
                    ProtocolKeySignature::LENGTH + PqProtocolKeySignature::LENGTH
                ))
            );
            let (signature, pq_signature) = signature.split_at(ProtocolKeySignature::LENGTH);
            (signature, Some((pq_protocol_key, pq_signature)))
        }
    };
    let sig =
        ProtocolKeySignature::from_bytes(signature).map_err(ConsensusError::MalformedSignature)?;
    author
        .protocol_key
        .verify(&message, &sig)
        .map_err(ConsensusError::SignatureVerificationFailure)?;
    if let Some((pq_protocol_key, pq_signature)) = pq_signature {
        let pq_sig = PqProtocolKeySignature::from_bytes(pq_signature)
            .map_err(ConsensusError::MalformedSignature)?;
        pq_protocol_key
            .verify(&message, &pq_sig)
            .map_err(ConsensusError::SignatureVerificationFailure)?;
    }
    Ok(())
}

fn block_signing_message(block: &Block) -> ConsensusResult<Vec<u8>> {
    let digest = compute_inner_block_digest(block)?;
    bcs::to_bytes(&to_consensus_block_intent(digest)).map_err(ConsensusError::SerializationFailure)
}

/// Allow quick access on the underlying Block without having to always refer to the inner block ref.
impl Deref for SignedBlock {
    type Target = Block;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// VerifiedBlock allows full access to its content.
/// Note: clone() is relatively cheap with most underlying data refcounted.
#[derive(Clone)]
pub struct VerifiedBlock {
    block: Arc<SignedBlock>,

    // Cached Block digest and serialized SignedBlock, to avoid re-computing these values.
    digest: BlockDigest,
    serialized: Bytes,
}

impl VerifiedBlock {
    pub(crate) fn signed_block(&self) -> &SignedBlock {
        &self.block
    }

    /// Creates VerifiedBlock from a verified SignedBlock and its serialized bytes.
    pub(crate) fn new_verified(signed_block: SignedBlock, serialized: Bytes) -> Self {
        let digest = Self::compute_digest(&serialized);
        VerifiedBlock {
            block: Arc::new(signed_block),
            digest,
            serialized,
        }
    }

    /// This method is public for testing in other crates.
    pub fn new_for_test(block: Block) -> Self {
        // Use empty signature in test.
        let signed_block = SignedBlock {
            inner: block,
            signature: Default::default(),
        };
        let serialized: Bytes = bcs::to_bytes(&signed_block)
            .expect("Serialization should not fail")
            .into();
        let digest = Self::compute_digest(&serialized);
        VerifiedBlock {
            block: Arc::new(signed_block),
            digest,
            serialized,
        }
    }

    /// Returns reference to the block.
    pub fn reference(&self) -> BlockRef {
        BlockRef {
            round: self.round(),
            author: self.author(),
            digest: self.digest(),
        }
    }

    pub(crate) fn digest(&self) -> BlockDigest {
        self.digest
    }

    /// Returns the serialized block with signature.
    pub(crate) fn serialized(&self) -> &Bytes {
        &self.serialized
    }

    /// Computes digest from the serialized block with signature.
    pub(crate) fn compute_digest(serialized: &[u8]) -> BlockDigest {
        let mut hasher = DefaultHashFunction::new();
        hasher.update(serialized);
        BlockDigest(hasher.finalize().into())
    }
}

/// Allow quick access on the underlying Block without having to always refer to the inner block ref.
impl Deref for VerifiedBlock {
    type Target = Block;

    fn deref(&self) -> &Self::Target {
        &self.block.inner
    }
}

impl PartialEq for VerifiedBlock {
    fn eq(&self, other: &Self) -> bool {
        self.digest() == other.digest()
    }
}

impl fmt::Display for VerifiedBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        write!(f, "{}", self.reference())
    }
}

// TODO: re-evaluate formats for production debugging.
impl fmt::Debug for VerifiedBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        write!(
            f,
            "{:?}([{}];{}ms;{}t;{}c)",
            self.reference(),
            self.ancestors().iter().map(|a| a.to_string()).join(", "),
            self.timestamp_ms(),
            self.transactions().len(),
            self.commit_votes().len(),
        )
    }
}

/// A verified block plus locally derived extras: ancestors excluded from the proposal,
/// and the slim encoding when slim propagation is on. None of it is certified --
/// receivers verify what they need for themselves.
///
/// This is the pre-fan-out value shared by every subscriber, so it carries the slim
/// encoding alongside the block rather than instead of it: the per-subscriber gate
/// chooses a form from it, and a subscriber served the full form still needs the block.
#[derive(Clone, Debug)]
pub(crate) struct ExtendedBlock {
    pub block: VerifiedBlock,
    pub excluded_ancestors: Vec<BlockRef>,
    /// Present only when slim propagation is on and encoding succeeded.
    pub slim: Option<Bytes>,
}

/// Generates the genesis blocks for the current Committee.
/// The blocks are returned in authority index order.
pub(crate) fn genesis_blocks(context: &Context) -> Vec<VerifiedBlock> {
    context
        .committee
        .authorities()
        .map(|(authority_index, _)| {
            let block = if context.protocol_config.enable_v3() {
                Block::V3(BlockV3::genesis_block(context, authority_index))
            } else if context.protocol_config.transaction_voting_enabled() {
                Block::V2(BlockV2::genesis_block(context, authority_index))
            } else {
                Block::V1(BlockV1::genesis_block(context, authority_index))
            };
            let signed_block = SignedBlock::new_genesis(block);
            let serialized = signed_block
                .serialize()
                .expect("Genesis block serialization failed.");
            // Unnecessary to verify genesis blocks.
            VerifiedBlock::new_verified(signed_block, serialized)
        })
        .collect::<Vec<VerifiedBlock>>()
}

/// Creates fake blocks for testing.
/// This struct is public for testing in other crates.
#[derive(Clone)]
pub struct TestBlock {
    block: BlockV2,
}

impl TestBlock {
    pub fn new(round: Round, author: u32) -> Self {
        Self {
            block: BlockV2 {
                round,
                author: AuthorityIndex::new_for_test(author),
                ..Default::default()
            },
        }
    }

    pub fn set_epoch(mut self, epoch: Epoch) -> Self {
        self.block.epoch = epoch;
        self
    }

    pub fn set_round(mut self, round: Round) -> Self {
        self.block.round = round;
        self
    }

    pub fn set_author(mut self, author: AuthorityIndex) -> Self {
        self.block.author = author;
        self
    }

    pub fn set_timestamp_ms(mut self, timestamp_ms: BlockTimestampMs) -> Self {
        self.block.timestamp_ms = timestamp_ms;
        self
    }

    /// Sorts then sets ancestors in the TestBlock.
    /// Author's own block is always first, which is expected by BlockVerifier and
    /// the rest of the system.
    pub fn set_ancestors(mut self, mut ancestors: Vec<BlockRef>) -> Self {
        ancestors.sort_by(|a, b| {
            if a.author == self.block.author {
                return std::cmp::Ordering::Less;
            }
            if b.author == self.block.author {
                return std::cmp::Ordering::Greater;
            }
            a.author.cmp(&b.author)
        });
        self.block.ancestors = ancestors;
        self
    }

    /// Sets ancestors in the TestBlock exactly as provided.
    pub fn set_ancestors_raw(mut self, ancestors: Vec<BlockRef>) -> Self {
        self.block.ancestors = ancestors;
        self
    }

    pub fn set_transactions(mut self, transactions: Vec<Transaction>) -> Self {
        self.block.transactions = transactions;
        self
    }

    pub(crate) fn set_transaction_votes(mut self, votes: Vec<BlockTransactionVotes>) -> Self {
        self.block.transaction_votes = votes;
        self
    }

    #[cfg(test)]
    pub(crate) fn set_commit_votes(mut self, commit_votes: Vec<CommitVote>) -> Self {
        self.block.commit_votes = commit_votes;
        self
    }

    pub fn build(self) -> Block {
        Block::V2(self.block)
    }

    #[cfg(test)]
    pub(crate) fn build_v3(self, transaction_votes_cutoff_round: Round) -> Block {
        let block = self.block;
        Block::V3(BlockV3::new(
            block.epoch,
            block.round,
            block.author,
            block.timestamp_ms,
            block.ancestors,
            block.transactions,
            block.transaction_votes,
            transaction_votes_cutoff_round,
            block.commit_votes,
            block.misbehavior_reports,
        ))
    }
}

/// A block can attach reports of misbehavior by other authorities.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct MisbehaviorReport {
    pub target: AuthorityIndex,
    pub proof: MisbehaviorProof,
}

/// Proof of misbehavior are usually signed block(s) from the misbehaving authority.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub enum MisbehaviorProof {
    InvalidBlock(BlockRef),
}

// TODO: add basic verification for BlockRef and BlockDigest.
// TODO: add tests for SignedBlock and VerifiedBlock conversion.

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use std::collections::BTreeMap;

    use consensus_config::{
        AuthorityIndex, PqProtocolKeyPair, PqProtocolKeySignature, ProtocolKeyPair,
        ProtocolKeySignature,
    };
    use fastcrypto::error::FastCryptoError;
    use rand::{SeedableRng as _, rngs::StdRng};

    use crate::{
        block::{BlockAPI, SignedBlock, TestBlock, genesis_blocks, max_transaction_vote_targets},
        context::Context,
        error::{ConsensusError, ConsensusResult},
    };

    #[tokio::test]
    async fn test_max_transaction_vote_targets() {
        let (mut context, _) = Context::new_for_test(4);
        context.protocol_config.set_gc_depth_for_testing(5);
        assert_eq!(max_transaction_vote_targets(&context), 20);

        // A GC depth of zero must not make the limit zero, which would remove all vote targets.
        context.protocol_config.set_gc_depth_for_testing(0);
        assert_eq!(max_transaction_vote_targets(&context), 4);
    }

    #[tokio::test]
    async fn test_sign_and_verify() {
        let (context, key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);

        // Create a block that authority 2 has created
        let block = TestBlock::new(10, 2).build();

        // Create a signed block with authority's 2 private key
        let author_two_key = &key_pairs[2].1;
        let signed_block = SignedBlock::new(block, author_two_key).expect("Shouldn't fail signing");

        // Now verify the block's signature
        let result = signed_block.verify_signature(&context);
        assert!(result.is_ok());

        // Try to sign authority's 2 block with authority's 1 key
        let block = TestBlock::new(10, 2).build();
        let author_one_key = &key_pairs[1].1;
        let signed_block = SignedBlock::new(block, author_one_key).expect("Shouldn't fail signing");

        // Now verify the block, it should fail
        let result = signed_block.verify_signature(&context);
        match result.err().unwrap() {
            ConsensusError::SignatureVerificationFailure(err) => {
                assert_eq!(err, FastCryptoError::InvalidSignature);
            }
            err => panic!("Unexpected error: {err:?}"),
        }
    }

    // The keys of the author in the committee decide which signatures its block must carry.
    #[tokio::test]
    async fn test_sign_and_verify_with_pq_protocol_key() {
        let (mut context, key_pairs) = Context::new_for_test(4);
        let mut rng = StdRng::from_seed([1; 32]);
        let pq_key = PqProtocolKeyPair::generate(&mut rng);
        let other_pq_key = PqProtocolKeyPair::generate(&mut rng);
        // Authority 2 has an FN-DSA-512 key in the committee. Authority 1 does not.
        let author_two_key = &key_pairs[2].1;
        let author_two_name = context
            .committee
            .authority(AuthorityIndex::new_for_test(2))
            .authority_name
            .clone();
        context.committee = context
            .committee
            .clone()
            .with_pq_protocol_keys(&BTreeMap::from([(author_two_name, pq_key.public())]));
        let context = Arc::new(context);
        let sign = |author: u32, keypair: &ProtocolKeyPair| {
            SignedBlock::new(TestBlock::new(10, author).build(), keypair).unwrap()
        };
        let is_malformed = |result: ConsensusResult<()>| {
            matches!(result, Err(ConsensusError::MalformedSignature(_)))
        };
        let is_invalid = |result: ConsensusResult<()>| {
            matches!(result, Err(ConsensusError::SignatureVerificationFailure(_)))
        };

        let double_key = author_two_key.clone().with_pq_key(Some(pq_key));
        let signed_block = sign(2, &double_key);
        assert_eq!(
            signed_block.signature().len(),
            ProtocolKeySignature::LENGTH + PqProtocolKeySignature::LENGTH
        );
        signed_block.verify_signature(&context).unwrap();

        // A block of authority 2 without the FN-DSA-512 signature, or with the signature of
        // another FN-DSA-512 key, does not verify.
        assert!(is_malformed(
            sign(2, author_two_key).verify_signature(&context)
        ));
        let wrong_pq_key = author_two_key
            .clone()
            .with_pq_key(Some(other_pq_key.clone()));
        assert!(is_invalid(
            sign(2, &wrong_pq_key).verify_signature(&context)
        ));

        // Each half of the signature must verify.
        for index in [0, ProtocolKeySignature::LENGTH + 1] {
            let mut signed_block = sign(2, &double_key);
            let mut signature = signed_block.signature().to_vec();
            signature[index] ^= 1;
            signed_block.signature = signature.into();
            assert!(is_invalid(signed_block.verify_signature(&context)));
        }

        // A signature of any other length is malformed, shorter than one Ed25519 signature
        // included.
        for len in [
            0,
            10,
            ProtocolKeySignature::LENGTH + PqProtocolKeySignature::LENGTH - 1,
            ProtocolKeySignature::LENGTH + PqProtocolKeySignature::LENGTH + 1,
        ] {
            let mut signed_block = sign(2, &double_key);
            let mut signature = signed_block.signature().to_vec();
            signature.resize(len, 0);
            signed_block.signature = signature.into();
            assert!(
                is_malformed(signed_block.verify_signature(&context)),
                "{len}"
            );
        }

        // A block of authority 1 must carry the Ed25519 signature alone.
        let author_one_key = &key_pairs[1].1;
        sign(1, author_one_key).verify_signature(&context).unwrap();
        let author_one_double_key = author_one_key.clone().with_pq_key(Some(other_pq_key));
        assert!(is_malformed(
            sign(1, &author_one_double_key).verify_signature(&context)
        ));
    }

    #[tokio::test]
    async fn test_genesis_blocks() {
        let (context, _) = Context::new_for_test(4);
        const TIMESTAMP_MS: u64 = 1000;
        let context = Arc::new(context.with_epoch_start_timestamp_ms(TIMESTAMP_MS));
        let blocks = genesis_blocks(&context);
        for (i, block) in blocks.into_iter().enumerate() {
            assert_eq!(block.author().value(), i);
            assert_eq!(block.round(), 0);
            assert_eq!(block.timestamp_ms(), TIMESTAMP_MS);
        }
    }
}
