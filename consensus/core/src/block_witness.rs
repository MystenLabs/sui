// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Post-quantum witnesses of blocks.
//!
//! An authority with a post-quantum key signs one [`SignedInfos`] each time it proposes a block.
//! Entry [`SignedClass::ConsensusBlock`] is the digest of the block. The other entries are trees of
//! data that every honest authority has in the same order: the checkpoints that the authority built
//! and the commits that it made. The message and the signature are the block's witness.
//!
//! The witness is not part of the block, so the block digest does not cover it. It travels next to
//! the block on the network, is stored next to the block, and rides on [`VerifiedBlock`] in memory.
//! A receiver accepts a witness when the signature verifies and entry 0 is the digest of the block.
//! With [`REQUIRE_PQ_BLOCK_SIGNATURE`], the witness authenticates the block in place of its Ed25519
//! signature. The tree entries never decide whether a block is accepted:
//! [`crate::dag_state::DagState`] and the [`BlockWitnessHandler`] compare them with local trees.

use std::sync::Arc;

use bytes::Bytes;
use consensus_config::{AuthorityIndex, PqKeyPair, PqSignature};
use serde::{Deserialize, Serialize};
use shared_crypto::signed_info::{SignedClass, SignedHash, SignedInfo, SignedInfos};
use tracing::{debug, error, info, warn};

use crate::{
    block::{BlockAPI as _, VerifiedBlock},
    context::Context,
    error::{ConsensusError, ConsensusResult},
};

/// Whether the witness of a block replaces its Ed25519 signature. When it is true and witnesses
/// are on, a validator authenticates every block by its witness alone: it does not verify the
/// Ed25519 signature, and it rejects the block when the witness is missing or invalid. A block of
/// an authority without a registered post-quantum key is always rejected, so every validator must
/// register a key before the flag turns on. How keys and the flag roll out is not designed yet.
/// Observers receive no witnesses and still authenticate blocks by their Ed25519 signature. When
/// it is false, the Ed25519 signature authenticates every block and a witness is optional.
pub(crate) const REQUIRE_PQ_BLOCK_SIGNATURE: bool = true;

/// Whether received blocks are authenticated by their witnesses instead of their Ed25519
/// signatures. See [`REQUIRE_PQ_BLOCK_SIGNATURE`].
pub(crate) fn requires_witness(context: &Context) -> bool {
    REQUIRE_PQ_BLOCK_SIGNATURE
        && context.protocol_config.pq_block_witnesses()
        && context.is_validator()
}

/// Reports the stake of authorities without a registered post-quantum key. With
/// [`requires_witness`], validators reject every block of those authorities, so consensus halts
/// when their stake and the stake of faulty authorities exceed one third.
pub(crate) fn report_authorities_without_keys(context: &Context) {
    if !context.protocol_config.pq_block_witnesses() {
        return;
    }
    let committee = &context.committee;
    let (hostnames, stake): (Vec<_>, Vec<_>) = committee
        .authorities()
        .filter(|(_, authority)| authority.pq_key.is_none())
        .map(|(_, authority)| (authority.hostname.as_str(), authority.stake))
        .unzip();
    let stake: u64 = stake.into_iter().sum();
    context
        .metrics
        .node_metrics
        .pq_stake_without_keys
        .set(stake as i64);
    if stake > 0 && requires_witness(context) {
        error!(
            "Authorities without a registered post-quantum key hold {stake} of {} stake. Their \
             blocks are rejected: {hostnames:?}",
            committee.total_stake()
        );
    }
}

/// Connects block witnesses to data that consensus does not hold, such as checkpoints.
pub trait BlockWitnessHandler: Send + Sync + 'static {
    /// Entries that the witness of the next own block signs, for classes that consensus does not
    /// fill. Entries of [`SignedClass::ConsensusBlock`] and [`SignedClass::ConsensusCommit`] are
    /// ignored. Runs on the consensus core thread, so it must not block.
    fn signed_infos(&self) -> Vec<(SignedClass, SignedInfo)>;

    /// Receives the verified witness of each block that is accepted into the DAG, own blocks
    /// included. Runs on the consensus core thread, so it must not block.
    fn on_witness(&self, author: AuthorityIndex, witness: &Arc<BlockWitness>);
}

/// A signed [`SignedInfos`] of a block's author. See the module documentation.
#[derive(Clone)]
pub struct BlockWitness {
    infos: SignedInfos,
    signature: PqSignature,
    serialized: Bytes,
}

/// The encoding of a witness on the network and in storage.
#[derive(Serialize, Deserialize)]
struct SerializedWitness {
    infos: SignedInfos,
    signature: PqSignature,
}

/// The largest serialized witness that a receiver decodes. The witness travels outside the block,
/// so the limits of the block verifier do not cover it. A witness of this version is about 3.5 KB:
/// 3.3 KB of ML-DSA-65 signature and at most 73 bytes per entry. The cap leaves room for the
/// entries of classes that later versions add.
pub(crate) const MAX_WITNESS_BYTES: usize = 8 * 1024;

/// Why a received witness was not used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::IntoStaticStr)]
pub(crate) enum WitnessError {
    Missing,
    TooLarge,
    Malformed,
    WrongEpoch,
    NotThisBlock,
    NoRegisteredKey,
    InvalidSignature,
}

impl BlockWitness {
    pub fn sign(infos: SignedInfos, keypair: &PqKeyPair) -> Self {
        let signature = keypair.sign(&infos.signing_bytes());
        let serialized = bcs::to_bytes(&SerializedWitness {
            infos: infos.clone(),
            signature: signature.clone(),
        })
        .expect("Witness serialization should not fail")
        .into();
        Self {
            infos,
            signature,
            serialized,
        }
    }

    /// Decodes a witness. It does not verify the signature.
    pub(crate) fn from_bytes(serialized: Bytes) -> Result<Self, WitnessError> {
        let SerializedWitness { infos, signature } =
            bcs::from_bytes(&serialized).map_err(|_| WitnessError::Malformed)?;
        Ok(Self {
            infos,
            signature,
            serialized,
        })
    }

    /// Checks that the author of `block` signed this witness for `block`.
    pub(crate) fn verify(
        &self,
        context: &Context,
        block: &VerifiedBlock,
    ) -> Result<(), WitnessError> {
        if self.infos.singular(SignedClass::ConsensusBlock) != Some(&block_hash(block)) {
            return Err(WitnessError::NotThisBlock);
        }
        self.verify_signature(context, block.author())
    }

    /// Checks that `author` signed this witness in the current epoch. It does not check which
    /// block the witness is for: commit sync uses the commit tree of a witness without the block.
    pub(crate) fn verify_signature(
        &self,
        context: &Context,
        author: AuthorityIndex,
    ) -> Result<(), WitnessError> {
        if self.infos.epoch() != context.committee.epoch() {
            return Err(WitnessError::WrongEpoch);
        }
        let Some(key) = context.committee.authority(author).pq_key.as_ref() else {
            return Err(WitnessError::NoRegisteredKey);
        };
        key.verify(&self.infos.signing_bytes(), &self.signature)
            .map_err(|_| WitnessError::InvalidSignature)
    }

    pub fn infos(&self) -> &SignedInfos {
        &self.infos
    }

    pub fn signature(&self) -> &PqSignature {
        &self.signature
    }

    /// The witness as it is sent and stored.
    pub fn serialized(&self) -> &Bytes {
        &self.serialized
    }
}

impl std::fmt::Debug for BlockWitness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BlockWitness({:?})", self.infos)
    }
}

/// The hash that entry [`SignedClass::ConsensusBlock`] of a block's witness holds.
pub(crate) fn block_hash(block: &VerifiedBlock) -> SignedHash {
    SignedHash::new(block.digest().0)
}

/// Signs the witnesses of this authority's blocks.
#[derive(Clone)]
pub(crate) struct WitnessSigner {
    keypair: PqKeyPair,
}

impl WitnessSigner {
    /// Returns a signer if witnesses are enabled and the committee lists the public key of
    /// `keypair` for this authority. A key that is not registered for the epoch would make every
    /// witness fail verification, so the authority signs no witnesses with it.
    pub(crate) fn new(context: &Context, keypair: Option<PqKeyPair>) -> Option<Self> {
        if !context.protocol_config.pq_block_witnesses() || !context.is_validator() {
            return None;
        }
        let registered = &context.committee.authority(context.own_index).pq_key;
        let problem = match (keypair, registered) {
            (Some(keypair), Some(registered)) if keypair.public() == *registered => {
                info!("Signing block witnesses with post-quantum key {registered:?}");
                return Some(Self { keypair });
            }
            (Some(keypair), Some(registered)) => format!(
                "Configured post-quantum key {:?} differs from the registered key {registered:?}",
                keypair.public()
            ),
            (Some(keypair), None) => format!(
                "Post-quantum key {:?} is not registered for this epoch",
                keypair.public()
            ),
            (None, Some(registered)) => format!(
                "Post-quantum key {registered:?} is registered for this authority but not \
                 configured"
            ),
            (None, None) => {
                "No post-quantum key is registered or configured for this authority".to_string()
            }
        };
        if REQUIRE_PQ_BLOCK_SIGNATURE {
            error!(
                "{problem}. Blocks are proposed without witnesses, and other validators reject \
                 them."
            );
        } else {
            warn!("{problem}. Blocks are proposed without witnesses.");
        }
        None
    }

    /// Signs the witness of `block`, an own block that is about to be accepted.
    pub(crate) fn sign(
        &self,
        context: &Context,
        block: &VerifiedBlock,
        infos: SignedInfos,
    ) -> BlockWitness {
        let _s = context
            .metrics
            .node_metrics
            .scope_processing_time
            .with_label_values(&["WitnessSigner::sign"])
            .start_timer();
        debug_assert_eq!(
            infos.singular(SignedClass::ConsensusBlock),
            Some(&block_hash(block))
        );
        let witness = BlockWitness::sign(infos, &self.keypair);
        context.metrics.node_metrics.pq_block_witnesses_signed.inc();
        witness
    }
}

/// The message that an own block's witness signs: the block digest and the entries of the
/// [`BlockWitnessHandler`]. The proposer adds the commit tree from `DagState`.
pub(crate) fn witness_infos(context: &Context, block: &VerifiedBlock) -> SignedInfos {
    let mut infos = SignedInfos::new(context.committee.epoch())
        .with(SignedClass::ConsensusBlock, block_hash(block));
    if let Some(handler) = &context.block_witness_handler {
        for (class, info) in handler.signed_infos() {
            if matches!(class, SignedClass::Checkpoint) {
                infos.set(class, info);
            }
        }
    }
    infos
}

/// Authenticates a received block by its witness when [`requires_witness`] holds for its author,
/// and attaches the witness. A missing or invalid witness then rejects this copy of the block.
/// Otherwise the caller has verified the block's Ed25519 signature, and the witness is optional,
/// as in [`attach_received_witness`].
pub(crate) fn authenticate_by_witness(
    context: &Context,
    block: VerifiedBlock,
    witness: Option<Bytes>,
) -> ConsensusResult<VerifiedBlock> {
    const SOURCE: &str = "block_verifier";
    if !requires_witness(context) {
        return Ok(attach_received_witness(context, block, witness, SOURCE));
    }
    match check_witness(context, &block, witness) {
        Ok(witness) => {
            count_verified(context, &block);
            Ok(block.with_witness(Arc::new(witness)))
        }
        Err(error) => {
            let reason = count_invalid(context, &block, SOURCE, error);
            Err(ConsensusError::InvalidBlockWitness {
                block: block.reference(),
                reason,
            })
        }
    }
}

/// Verifies the witness that came with a received block, and attaches it to the block. A witness
/// that does not verify is dropped and counted, and the block is kept. Use it where something
/// other than the witness authenticates the block: the Ed25519 signature, or a certified commit.
pub(crate) fn attach_received_witness(
    context: &Context,
    block: VerifiedBlock,
    witness: Option<Bytes>,
    source: &str,
) -> VerifiedBlock {
    if !context.protocol_config.pq_block_witnesses() {
        return block;
    }
    match check_witness(context, &block, witness) {
        Ok(witness) => {
            count_verified(context, &block);
            block.with_witness(Arc::new(witness))
        }
        Err(WitnessError::Missing) => block,
        Err(error) => {
            let reason = count_invalid(context, &block, source, error);
            debug!("Dropped the witness of block {block} from {source}: {reason}");
            block
        }
    }
}

fn check_witness(
    context: &Context,
    block: &VerifiedBlock,
    witness: Option<Bytes>,
) -> Result<BlockWitness, WitnessError> {
    let witness = witness
        .filter(|bytes| !bytes.is_empty())
        .ok_or(WitnessError::Missing)?;
    if witness.len() > MAX_WITNESS_BYTES {
        return Err(WitnessError::TooLarge);
    }
    let witness = BlockWitness::from_bytes(witness)?;
    witness.verify(context, block)?;
    Ok(witness)
}

fn count_verified(context: &Context, block: &VerifiedBlock) {
    let hostname = &context.committee.authority(block.author()).hostname;
    context
        .metrics
        .node_metrics
        .pq_block_witnesses_verified
        .with_label_values(&[hostname.as_str()])
        .inc();
}

fn count_invalid(
    context: &Context,
    block: &VerifiedBlock,
    source: &str,
    error: WitnessError,
) -> &'static str {
    let reason: &'static str = error.into();
    let hostname = &context.committee.authority(block.author()).hostname;
    context
        .metrics
        .node_metrics
        .pq_block_witnesses_invalid
        .with_label_values(&[hostname.as_str(), source, reason])
        .inc();
    reason
}

#[cfg(test)]
mod tests {
    use consensus_config::local_committee_and_keys_with_pq_keys;

    use super::*;
    use crate::block::{TestBlock, VerifiedBlock};

    fn context_with_keys() -> (Context, Vec<Option<PqKeyPair>>) {
        let (committee, keypairs) =
            local_committee_and_keys_with_pq_keys(0, vec![1; 4], &[true, true, true, false]);
        let (context, _) = Context::new_for_test(4);
        let mut context = context.with_committee(committee);
        context
            .protocol_config
            .set_pq_block_witnesses_for_testing(true);
        let pq_keys = keypairs.into_iter().map(|(_, _, pq)| pq).collect();
        (context, pq_keys)
    }

    fn block(author: u32) -> VerifiedBlock {
        VerifiedBlock::new_for_test(TestBlock::new(3, author).build())
    }

    #[tokio::test]
    async fn a_witness_of_the_author_verifies_and_is_attached() {
        let (context, keys) = context_with_keys();
        let block = block(1);
        let infos = SignedInfos::new(0).with(SignedClass::ConsensusBlock, block_hash(&block));
        let witness = BlockWitness::sign(infos, keys[1].as_ref().unwrap());
        witness.verify(&context, &block).unwrap();

        let decoded = BlockWitness::from_bytes(witness.serialized().clone()).unwrap();
        assert_eq!(decoded.infos(), witness.infos());
        decoded.verify(&context, &block).unwrap();

        let attached = attach_received_witness(
            &context,
            block.clone(),
            Some(witness.serialized().clone()),
            "test",
        );
        assert_eq!(
            attached.witness().unwrap().serialized(),
            witness.serialized()
        );
        // Nothing is attached without a witness or with the flag off.
        assert!(
            attach_received_witness(&context, block.clone(), None, "test")
                .witness()
                .is_none()
        );
        let mut disabled = context.clone();
        disabled
            .protocol_config
            .set_pq_block_witnesses_for_testing(false);
        assert!(
            attach_received_witness(&disabled, block, Some(witness.serialized().clone()), "test")
                .witness()
                .is_none()
        );
    }

    #[tokio::test]
    async fn witnesses_of_other_blocks_signers_or_epochs_are_rejected() {
        let (context, keys) = context_with_keys();
        let block = block(1);
        let sign = |infos: SignedInfos, signer: usize| {
            BlockWitness::sign(infos, keys[signer].as_ref().unwrap())
        };
        let for_block =
            |epoch| SignedInfos::new(epoch).with(SignedClass::ConsensusBlock, block_hash(&block));

        // Another authority's key.
        assert_eq!(
            sign(for_block(0), 2).verify(&context, &block),
            Err(WitnessError::InvalidSignature)
        );
        // Another epoch.
        assert_eq!(
            sign(for_block(1), 1).verify(&context, &block),
            Err(WitnessError::WrongEpoch)
        );
        // Another block of the same author.
        let other =
            SignedInfos::new(0).with(SignedClass::ConsensusBlock, block_hash(&self::block(2)));
        assert_eq!(
            sign(other, 1).verify(&context, &block),
            Err(WitnessError::NotThisBlock)
        );
        // An author without a registered key.
        let unregistered = self::block(3);
        let infos =
            SignedInfos::new(0).with(SignedClass::ConsensusBlock, block_hash(&unregistered));
        assert_eq!(
            sign(infos, 1).verify(&context, &unregistered),
            Err(WitnessError::NoRegisteredKey)
        );
        // Bytes that do not decode.
        assert!(matches!(
            BlockWitness::from_bytes(Bytes::from_static(b"not a witness")),
            Err(WitnessError::Malformed)
        ));
        // A witness above the size cap is not decoded.
        let too_large = Bytes::from(vec![0u8; MAX_WITNESS_BYTES + 1]);
        assert!(
            attach_received_witness(&context, block.clone(), Some(too_large), "test")
                .witness()
                .is_none()
        );
        let hostname = &context.committee.authority(block.author()).hostname;
        assert_eq!(
            context
                .metrics
                .node_metrics
                .pq_block_witnesses_invalid
                .with_label_values(&[hostname.as_str(), "test", "TooLarge"])
                .get(),
            1
        );
        // A witness of this version is well below the cap.
        let full = SignedInfos::new(0)
            .with(SignedClass::ConsensusBlock, block_hash(&block))
            .with(
                SignedClass::Checkpoint,
                shared_crypto::signed_info::SignedTree::new(
                    block_hash(&block),
                    1,
                    block_hash(&block),
                ),
            )
            .with(
                SignedClass::ConsensusCommit,
                shared_crypto::signed_info::SignedTree::new(
                    block_hash(&block),
                    1,
                    block_hash(&block),
                ),
            );
        assert!(sign(full, 1).serialized().len() < MAX_WITNESS_BYTES / 2);
        // A rejected witness is dropped, and the block is kept.
        let attached = attach_received_witness(
            &context,
            block.clone(),
            Some(sign(for_block(0), 2).serialized().clone()),
            "test",
        );
        assert_eq!(attached, block);
        assert!(attached.witness().is_none());
    }

    #[tokio::test]
    async fn only_a_registered_key_signs() {
        let (context, keys) = context_with_keys();
        assert!(WitnessSigner::new(&context, keys[0].clone()).is_some());
        // Another authority's key.
        assert!(WitnessSigner::new(&context, keys[1].clone()).is_none());
        assert!(WitnessSigner::new(&context, None).is_none());
        // Authority 3 has no registered key.
        let context3 = context
            .clone()
            .with_authority_index(AuthorityIndex::new_for_test(3));
        assert!(WitnessSigner::new(&context3, keys[0].clone()).is_none());
        // The flag is off.
        let mut disabled = context.clone();
        disabled
            .protocol_config
            .set_pq_block_witnesses_for_testing(false);
        assert!(WitnessSigner::new(&disabled, keys[0].clone()).is_none());
    }
}
