// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! One signature that covers several classes of data.
//!
//! A signer signs a [`SignedInfos`], which is a vector of [`SignedInfo`]. The position of an entry
//! is its [`SignedClass`], so one signature can cover a consensus block, the checkpoints and the
//! consensus commits at once. An entry is either one hash ([`SignedInfo::Singular`]) or a Merkle
//! tree of hashes ([`SignedInfo::MerkleTree`]).
//!
//! To show a third party that a signature covers a hash, send the `SignedInfos`, the signature and
//! an [`InclusionProof`] for the class of the hash. The other entries of the vector go along as
//! they are.
//!
//! A tree can grow while the signer keeps signing. [`crate::merkle_accumulator::MerkleAccumulator`]
//! builds such a tree. When the leaves are data that every honest signer has in the same order,
//! such as commits or checkpoints, a verifier checks a signed tree by comparing it with its own tree
//! at the same number of leaves. [`crate::tree_tracker::TreeTracker`] does that for many signers.

use std::fmt;

use fastcrypto::encoding::{Encoding, Hex};
use fastcrypto::error::FastCryptoError;
use fastcrypto::hash::Blake2b256;
use fastcrypto::merkle::{MerkleProof, Node};
use fastcrypto::traits::{Signer, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::intent::{Intent, IntentMessage, IntentScope};

#[cfg(test)]
#[path = "unit_tests/signed_info_tests.rs"]
mod signed_info_tests;

/// A hash that a signature covers. What it is the hash of depends on the [`SignedClass`].
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SignedHash(pub [u8; 32]);

impl SignedHash {
    pub const LENGTH: usize = 32;

    pub const fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn into_inner(self) -> [u8; 32] {
        self.0
    }
}

impl From<[u8; 32]> for SignedHash {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl AsRef<[u8]> for SignedHash {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SignedHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", Hex::encode(self.0))
    }
}

impl fmt::Display for SignedHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// The class of data at one position of a [`SignedInfos`]. The discriminant is the position.
///
/// A class also fixes what the hashes are, so a hash signed for one class proves nothing about
/// another class. Add new classes at the end. Positions are never reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum SignedClass {
    /// One consensus block that the signer proposed. The entry is [`SignedInfo::Singular`], and the
    /// hash is the digest of the block. The signature is not part of the block, so the digest does
    /// not cover it.
    ConsensusBlock = 0,
    /// The checkpoints that the signer built in the epoch. The entry is a [`SignedInfo::MerkleTree`].
    /// Leaf `i` is the digest of the checkpoint with sequence number `first_of_epoch + i`.
    Checkpoint = 1,
    /// The consensus commits that the signer made in the epoch. The entry is a
    /// [`SignedInfo::MerkleTree`]. Leaf `i` is the digest of the commit with index `i + 1`.
    ConsensusCommit = 2,
}

impl SignedClass {
    pub const ALL: [SignedClass; 3] = [
        SignedClass::ConsensusBlock,
        SignedClass::Checkpoint,
        SignedClass::ConsensusCommit,
    ];

    pub const fn position(self) -> usize {
        self as usize
    }

    pub fn from_position(position: usize) -> Option<Self> {
        Self::ALL.get(position).copied()
    }
}

/// What a signature covers for one class.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SignedInfo {
    /// The signature covers no data of this class.
    Absent,
    /// The signature covers one hash.
    Singular(SignedHash),
    /// The signature covers every leaf of a Merkle tree.
    MerkleTree(SignedTree),
}

impl SignedInfo {
    pub fn is_absent(&self) -> bool {
        matches!(self, SignedInfo::Absent)
    }

    pub fn as_singular(&self) -> Option<&SignedHash> {
        match self {
            SignedInfo::Singular(hash) => Some(hash),
            _ => None,
        }
    }

    pub fn as_tree(&self) -> Option<&SignedTree> {
        match self {
            SignedInfo::MerkleTree(tree) => Some(tree),
            _ => None,
        }
    }

    /// The number of hashes that the signature covers for this class.
    pub fn num_hashes(&self) -> u64 {
        match self {
            SignedInfo::Absent => 0,
            SignedInfo::Singular(_) => 1,
            SignedInfo::MerkleTree(tree) => tree.num_leaves(),
        }
    }

    /// Checks that `hash` is the signed hash, or a leaf of the signed tree.
    pub fn verify_inclusion(
        &self,
        hash: &SignedHash,
        proof: &InclusionProof,
    ) -> Result<(), SignedInfoError> {
        match (self, proof) {
            (SignedInfo::Absent, _) => Err(SignedInfoError::Absent),
            (SignedInfo::Singular(signed), InclusionProof::Singular) => {
                if signed == hash {
                    Ok(())
                } else {
                    Err(SignedInfoError::HashMismatch)
                }
            }
            (SignedInfo::MerkleTree(tree), InclusionProof::MerkleTree(proof)) => {
                tree.verify_inclusion(hash, proof)
            }
            (SignedInfo::Singular(_), InclusionProof::MerkleTree(_))
            | (SignedInfo::MerkleTree(_), InclusionProof::Singular) => {
                Err(SignedInfoError::ProofKindMismatch)
            }
        }
    }
}

impl From<SignedHash> for SignedInfo {
    fn from(hash: SignedHash) -> Self {
        SignedInfo::Singular(hash)
    }
}

impl From<SignedTree> for SignedInfo {
    fn from(tree: SignedTree) -> Self {
        SignedInfo::MerkleTree(tree)
    }
}

/// A Merkle tree that a signature covers: its root, the number of its leaves, and its last leaf.
/// The tree has the layout of [`fastcrypto::merkle::MerkleTree`] with Blake2b-256.
///
/// - `num_leaves` says which leaves the signature covers. A proof cannot place a leaf at a depth
///   or an index that the signer did not sign. A verifier compares the root with its own tree at
///   this number of leaves.
/// - `last_leaf` is the newest leaf. A verifier that has fewer leaves than the signer can still
///   read the signer's newest leaf. Two signed trees of one signer with the same number of leaves
///   and different last leaves show that the signer signed two different histories.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SignedTree {
    root: SignedHash,
    num_leaves: u64,
    last_leaf: SignedHash,
}

impl SignedTree {
    pub fn new(root: SignedHash, num_leaves: u64, last_leaf: SignedHash) -> Self {
        Self {
            root,
            num_leaves,
            last_leaf,
        }
    }

    pub fn root(&self) -> &SignedHash {
        &self.root
    }

    pub fn num_leaves(&self) -> u64 {
        self.num_leaves
    }

    pub fn last_leaf(&self) -> &SignedHash {
        &self.last_leaf
    }

    /// Checks that `leaf` is the leaf of this tree at the index that `proof` names.
    pub fn verify_inclusion(
        &self,
        leaf: &SignedHash,
        proof: &MerkleTreeProof,
    ) -> Result<(), SignedInfoError> {
        let (Ok(leaf_index), Ok(num_leaves)) = (
            usize::try_from(proof.leaf_index),
            usize::try_from(self.num_leaves),
        ) else {
            return Err(SignedInfoError::InvalidMerkleProof);
        };
        // No tree has more levels than a leaf count has bits. This check runs before the path
        // is copied, so a long path from an untrusted party costs nothing.
        if proof.path.len() > u64::BITS as usize {
            return Err(SignedInfoError::InvalidMerkleProof);
        }
        // `compute_root` rejects a path of the wrong length before it hashes. An all-zero entry
        // of the path stands for an empty subtree. It hashes the same way as `Node::Empty`.
        let path: Vec<Node> = proof.path.iter().map(|hash| Node::Digest(hash.0)).collect();
        let root = MerkleProof::<Blake2b256>::new(&path).compute_root(
            leaf.as_ref(),
            leaf_index,
            num_leaves,
        );
        if root.map(|root| root.bytes()) == Some(self.root.0) {
            Ok(())
        } else {
            Err(SignedInfoError::InvalidMerkleProof)
        }
    }
}

/// The path from one leaf of a [`SignedTree`] to its root.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MerkleTreeProof {
    leaf_index: u64,
    /// The sibling hashes from the leaf to the root. A hash of all zeros stands for an empty
    /// subtree.
    path: Vec<SignedHash>,
}

impl MerkleTreeProof {
    pub fn new(leaf_index: u64, path: Vec<SignedHash>) -> Self {
        Self { leaf_index, path }
    }

    pub fn leaf_index(&self) -> u64 {
        self.leaf_index
    }

    pub fn path(&self) -> &[SignedHash] {
        &self.path
    }
}

/// Shows that a [`SignedInfo`] covers one hash. It has one variant per `SignedInfo` variant
/// that covers data.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InclusionProof {
    /// The hash is the hash of a [`SignedInfo::Singular`].
    Singular,
    /// The hash is a leaf of a [`SignedInfo::MerkleTree`].
    MerkleTree(MerkleTreeProof),
}

impl From<MerkleTreeProof> for InclusionProof {
    fn from(proof: MerkleTreeProof) -> Self {
        InclusionProof::MerkleTree(proof)
    }
}

/// The message that a signer signs: one [`SignedInfo`] per [`SignedClass`], by position.
///
/// The message names the epoch and no signer. Two signers must therefore never share a key,
/// or the signature of one counts for the other.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "UncheckedSignedInfos")]
pub struct SignedInfos {
    epoch: u64,
    /// The entry at position `p` is for the class with discriminant `p`. The vector ends at the
    /// last class that the signature covers.
    infos: Vec<SignedInfo>,
}

/// A decoded [`SignedInfos`] before its checks. The vector must not end in [`SignedInfo::Absent`]:
/// otherwise two messages that cover the same data could have different signed bytes and compare
/// unequal. A tree must have at least one leaf: a tree without leaves covers no data, and
/// [`SignedInfo::Absent`] says that.
#[derive(Deserialize)]
struct UncheckedSignedInfos {
    epoch: u64,
    infos: Vec<SignedInfo>,
}

impl TryFrom<UncheckedSignedInfos> for SignedInfos {
    type Error = SignedInfoError;

    fn try_from(unchecked: UncheckedSignedInfos) -> Result<Self, Self::Error> {
        if unchecked.infos.last().is_some_and(SignedInfo::is_absent) {
            return Err(SignedInfoError::TrailingAbsent);
        }
        if unchecked
            .infos
            .iter()
            .any(|info| info.as_tree().is_some_and(|tree| tree.num_leaves() == 0))
        {
            return Err(SignedInfoError::EmptyTree);
        }
        Ok(Self {
            epoch: unchecked.epoch,
            infos: unchecked.infos,
        })
    }
}

static ABSENT: SignedInfo = SignedInfo::Absent;

impl SignedInfos {
    /// A message of `epoch` that covers no data yet.
    pub fn new(epoch: u64) -> Self {
        Self {
            epoch,
            infos: Vec::new(),
        }
    }

    /// Sets what the signature covers for `class`, and returns the message.
    pub fn with(mut self, class: SignedClass, info: impl Into<SignedInfo>) -> Self {
        self.set(class, info);
        self
    }

    /// Sets what the signature covers for `class`.
    pub fn set(&mut self, class: SignedClass, info: impl Into<SignedInfo>) {
        let position = class.position();
        if self.infos.len() <= position {
            self.infos.resize(position + 1, SignedInfo::Absent);
        }
        self.infos[position] = info.into();
        // One set of entries has one encoding, and so one signed message.
        while self.infos.last().is_some_and(SignedInfo::is_absent) {
            self.infos.pop();
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// What the signature covers for `class`.
    pub fn get(&self, class: SignedClass) -> &SignedInfo {
        self.at_position(class.position())
    }

    /// What the signature covers at `position`. A signer with newer software can sign classes
    /// that this build does not name.
    pub fn at_position(&self, position: usize) -> &SignedInfo {
        self.infos.get(position).unwrap_or(&ABSENT)
    }

    /// The hash that the signature covers for `class`, if it covers exactly one.
    pub fn singular(&self, class: SignedClass) -> Option<&SignedHash> {
        self.get(class).as_singular()
    }

    /// The tree that the signature covers for `class`, if it covers a tree.
    pub fn tree(&self, class: SignedClass) -> Option<&SignedTree> {
        self.get(class).as_tree()
    }

    pub fn covers(&self, class: SignedClass) -> bool {
        !self.get(class).is_absent()
    }

    /// The classes that the signature covers, in order of position. Entries at positions that
    /// this build does not name are skipped. `positions` returns them.
    pub fn classes(&self) -> impl Iterator<Item = (SignedClass, &SignedInfo)> {
        self.positions().filter_map(|(position, info)| {
            SignedClass::from_position(position).map(|class| (class, info))
        })
    }

    /// Every entry that covers data, with its position.
    pub fn positions(&self) -> impl Iterator<Item = (usize, &SignedInfo)> {
        self.infos
            .iter()
            .enumerate()
            .filter(|(_, info)| !info.is_absent())
    }

    /// Checks that the signature covers `hash` for `class`.
    pub fn verify_inclusion(
        &self,
        class: SignedClass,
        hash: &SignedHash,
        proof: &InclusionProof,
    ) -> Result<(), SignedInfoError> {
        self.get(class).verify_inclusion(hash, proof)
    }

    /// The bytes that the signer signs.
    pub fn signing_bytes(&self) -> Vec<u8> {
        bcs::to_bytes(&IntentMessage::new(
            Intent::sui_app(IntentScope::SignedInfos),
            self,
        ))
        .expect("Message serialization should not fail")
    }

    pub fn sign<S>(&self, signer: &(impl Signer<S> + ?Sized)) -> S {
        signer.sign(&self.signing_bytes())
    }

    pub fn verify_signature<K: VerifyingKey>(
        &self,
        key: &K,
        signature: &K::Sig,
    ) -> Result<(), SignedInfoError> {
        key.verify(&self.signing_bytes(), signature)
            .map_err(SignedInfoError::InvalidSignature)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignedInfoError {
    #[error("the signature covers no data of this class")]
    Absent,
    #[error("the signed hash is not the given hash")]
    HashMismatch,
    #[error("the kind of the proof does not match the kind of the signed info")]
    ProofKindMismatch,
    #[error("the Merkle proof does not lead to the signed root")]
    InvalidMerkleProof,
    #[error("invalid signature: {0}")]
    InvalidSignature(FastCryptoError),
    #[error("the last entry of the signed infos is absent")]
    TrailingAbsent,
    #[error("a signed tree has no leaves")]
    EmptyTree,
}
