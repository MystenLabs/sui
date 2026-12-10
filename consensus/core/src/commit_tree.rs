// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The Merkle tree of the commits of an epoch, and the trees of it that other authorities sign.
//!
//! Leaf `i` is the digest of commit `i + 1`. Honest authorities make the same commits in the same
//! order, so their trees are equal at every size. The witness of each own block signs the local
//! tree as it is when the block is proposed. [`CommitTree`] checks the tree in the witness of each
//! accepted block against the local tree. Verified trees of authorities with a quorum of stake
//! certify every commit that they cover.

use std::sync::Arc;

use bytes::Bytes;
use consensus_config::{AuthorityIndex, Stake};
use serde::{Deserialize, Serialize};
use shared_crypto::{
    merkle_accumulator::MerkleAccumulator,
    signed_info::{MerkleTreeProof, SignedClass, SignedHash, SignedTree},
    tree_tracker::{Observation, TreeTracker},
};
use tracing::warn;

use crate::{
    CommitIndex,
    block_witness::{BlockWitness, MAX_WITNESS_BYTES, REQUIRE_PQ_BLOCK_SIGNATURE},
    commit::{CommitDigest, CommitRef},
    context::Context,
};

/// The leaf of a commit in the commit tree.
pub(crate) fn commit_hash(digest: CommitDigest) -> SignedHash {
    SignedHash::new(digest.into_inner())
}

/// Whether commit sync between validators certifies commits with the commit trees of block
/// witnesses instead of the commit votes in Ed25519-signed blocks. It needs block witnesses on.
/// With [`REQUIRE_PQ_BLOCK_SIGNATURE`], commit votes never certify a commit. Without it,
/// certificates are used only when authorities with registered post-quantum keys hold a quorum of
/// stake, because otherwise no commit could reach a quorum of witnesses.
pub(crate) fn pq_commit_certification(context: &Context) -> bool {
    if !context.protocol_config.pq_block_witnesses() {
        return false;
    }
    if REQUIRE_PQ_BLOCK_SIGNATURE {
        return true;
    }
    let committee = &context.committee;
    let keyed_stake: Stake = committee
        .authorities()
        .filter(|(_, authority)| authority.pq_key.is_some())
        .map(|(_, authority)| authority.stake)
        .sum();
    keyed_stake >= committee.quorum_threshold()
}

/// The witnesses of authorities with a quorum of stake whose commit trees cover one commit, and
/// the path of that commit in each tree. A commit sync response carries one for its last commit.
/// Earlier commits of the response follow from the digest chain.
#[derive(Serialize, Deserialize)]
struct CommitCertificate {
    entries: Vec<CertificateEntry>,
}

#[derive(Serialize, Deserialize)]
struct CertificateEntry {
    author: AuthorityIndex,
    /// The serialized witness, as it travels next to a block.
    witness: Vec<u8>,
    /// The path of the commit in the commit tree that the witness signs.
    proof: MerkleTreeProof,
}

/// Checks that `certificate` certifies `commit`: the witnesses of authorities with a quorum of
/// stake sign commit trees that hold the commit's digest at its index. Returns why it does not.
pub(crate) fn verify_commit_certificate(
    context: &Context,
    commit: CommitRef,
    certificate: &[u8],
) -> Result<(), String> {
    let committee = &context.committee;
    // A path has at most one hash per bit of the leaf count.
    let max_entry_bytes = MAX_WITNESS_BYTES + 64 * 33 + 64;
    if certificate.len() > committee.size() * max_entry_bytes {
        return Err(format!("{} bytes", certificate.len()));
    }
    let certificate: CommitCertificate =
        bcs::from_bytes(certificate).map_err(|e| format!("malformed: {e}"))?;
    if commit.index == 0 {
        return Err("commit index 0".to_string());
    }
    let leaf = commit_hash(commit.digest);
    let leaf_index = commit.index as u64 - 1;
    let mut signers = vec![false; committee.size()];
    let mut stake: Stake = 0;
    for entry in certificate.entries {
        let author = entry.author;
        if !committee.is_valid_index(author) || signers[author.value()] {
            return Err(format!("authority {author} is unknown or repeated"));
        }
        if entry.witness.len() > MAX_WITNESS_BYTES {
            return Err(format!("witness of {author} is too large"));
        }
        let witness = BlockWitness::from_bytes(Bytes::from(entry.witness))
            .map_err(|e| format!("witness of {author}: {e:?}"))?;
        witness
            .verify_signature(context, author)
            .map_err(|e| format!("witness of {author}: {e:?}"))?;
        let Some(tree) = witness.infos().tree(SignedClass::ConsensusCommit) else {
            return Err(format!("witness of {author} signs no commit tree"));
        };
        if entry.proof.leaf_index() != leaf_index || tree.num_leaves() <= leaf_index {
            return Err(format!(
                "the tree of {author} does not cover commit {commit}"
            ));
        }
        tree.verify_inclusion(&leaf, &entry.proof)
            .map_err(|e| format!("path of {author}: {e}"))?;
        signers[author.value()] = true;
        stake += committee.stake(author);
    }
    if stake < committee.quorum_threshold() {
        return Err(format!("stake {stake} is below the quorum"));
    }
    Ok(())
}

pub(crate) struct CommitTree {
    tree: MerkleAccumulator,
    tracker: TreeTracker<Arc<BlockWitness>>,
}

impl CommitTree {
    /// Builds the tree from `commits`, which must be the commits of the epoch in order from
    /// index 1.
    pub(crate) fn new(context: &Context, commits: impl IntoIterator<Item = CommitRef>) -> Self {
        let committee = &context.committee;
        let stakes = committee
            .authorities()
            .map(|(_, authority)| authority.stake)
            .collect();
        let mut tree = Self {
            tree: MerkleAccumulator::new(),
            tracker: TreeTracker::new(
                SignedClass::ConsensusCommit,
                stakes,
                committee.quorum_threshold(),
            ),
        };
        for commit in commits {
            tree.push(commit);
        }
        context
            .metrics
            .node_metrics
            .pq_commit_tree_size
            .set(tree.tree.num_leaves() as i64);
        tree
    }

    fn push(&mut self, commit: CommitRef) {
        assert_eq!(
            commit.index as u64,
            self.tree.num_leaves() + 1,
            "Commit {commit} does not follow the {} commits of the tree",
            self.tree.num_leaves()
        );
        self.tree.append(&commit_hash(commit.digest));
    }

    /// Appends the next commit, and checks the signed trees that the tree has now reached.
    pub(crate) fn append(&mut self, context: &Context, commit: CommitRef) {
        self.push(commit);
        let metrics = &context.metrics.node_metrics;
        metrics
            .pq_commit_tree_size
            .set(self.tree.num_leaves() as i64);
        for (signer, observation) in self.tracker.on_local_growth(&self.tree) {
            let author = context
                .committee
                .to_authority_index(signer)
                .expect("The tracker has one signer per authority");
            self.record(context, author, observation);
        }
    }

    /// Checks the commit tree that `witness`, of a block of `author`, signs. The caller must have
    /// verified the witness.
    pub(crate) fn observe(
        &mut self,
        context: &Context,
        author: AuthorityIndex,
        witness: &Arc<BlockWitness>,
    ) {
        let observation =
            self.tracker
                .observe(author.value(), witness.infos(), witness.clone(), &self.tree);
        self.record(context, author, observation);
    }

    fn record(&self, context: &Context, author: AuthorityIndex, observation: Observation) {
        let metrics = &context.metrics.node_metrics;
        let hostname = &context.committee.authority(author).hostname;
        if let Observation::Mismatch { signed, local } = &observation {
            warn!(
                "The commit tree that {hostname} signed differs from the local tree: \
                 signed {signed:?}, local {local:?}"
            );
        }
        metrics
            .pq_commit_tree_observations
            .with_label_values(&[hostname.as_str(), observation.label()])
            .inc();
        if observation == Observation::Verified {
            metrics
                .pq_certified_commit_index
                .set(self.certified_index() as i64);
        }
    }

    /// The tree that the witness of the next own block signs, or None before the first commit.
    pub(crate) fn signed_tree(&self) -> Option<SignedTree> {
        self.tree.signed_tree()
    }

    /// The highest commit index that verified trees of a quorum of stake cover, or 0.
    pub(crate) fn certified_index(&self) -> CommitIndex {
        self.tracker.certified_size() as CommitIndex
    }

    /// The serialized certificate of commit `index`, from the verified trees that cover it. None
    /// if those trees do not hold a quorum of stake.
    pub(crate) fn certificate(&self, context: &Context, index: CommitIndex) -> Option<Bytes> {
        if index == 0 {
            return None;
        }
        let committee = &context.committee;
        let mut stake: Stake = 0;
        let mut entries = vec![];
        for (signer, tree, witness) in self.tracker.witnesses_covering(index as u64) {
            let author = committee
                .to_authority_index(signer)
                .expect("The tracker has one signer per authority");
            let proof = self
                .tree
                .proof_at(index as u64 - 1, tree.num_leaves())
                .expect("A verified tree is not larger than the local tree");
            stake += committee.stake(author);
            entries.push(CertificateEntry {
                author,
                witness: witness.serialized().to_vec(),
                proof,
            });
        }
        if stake < committee.quorum_threshold() {
            return None;
        }
        let certificate = bcs::to_bytes(&CommitCertificate { entries })
            .expect("Certificate serialization should not fail");
        Some(certificate.into())
    }

    /// The number of commits that the tree of `author` covers, as far as it is verified.
    #[cfg(test)]
    pub(crate) fn verified_index(&self, author: AuthorityIndex) -> CommitIndex {
        self.tracker.verified_size(author.value()) as CommitIndex
    }
}

#[cfg(test)]
mod tests {
    use consensus_config::{PqKeyPair, local_committee_and_keys_with_pq_keys};
    use consensus_types::block::BlockRef;
    use shared_crypto::signed_info::SignedInfos;

    use super::*;
    use crate::commit::TrustedCommit;

    fn context_with_keys() -> (Context, Vec<PqKeyPair>) {
        let (committee, keypairs) =
            local_committee_and_keys_with_pq_keys(0, vec![1; 4], &[true; 4]);
        let (context, _) = Context::new_for_test(4);
        let mut context = context.with_committee(committee);
        context
            .protocol_config
            .set_pq_block_witnesses_for_testing(true);
        let keys = keypairs.into_iter().map(|(_, _, pq)| pq.unwrap()).collect();
        (context, keys)
    }

    fn commit(index: CommitIndex, previous: CommitDigest) -> CommitRef {
        TrustedCommit::new_for_test(index, previous, index as u64, BlockRef::MIN, vec![])
            .reference()
    }

    fn commits(count: CommitIndex) -> Vec<CommitRef> {
        (1..=count)
            .map(|index| commit(index, CommitDigest::MIN))
            .collect()
    }

    fn authority(index: u32) -> AuthorityIndex {
        AuthorityIndex::new_for_test(index)
    }

    /// A witness of `author` that signs the tree of `commits`.
    fn witness(keys: &[PqKeyPair], author: u32, commits: &[CommitRef]) -> Arc<BlockWitness> {
        let leaves = commits
            .iter()
            .map(|commit| commit_hash(commit.digest))
            .collect::<Vec<_>>();
        let tree = MerkleAccumulator::from_leaves(&leaves);
        let infos = SignedInfos::new(0)
            .with(
                SignedClass::ConsensusBlock,
                SignedHash::new([author as u8; 32]),
            )
            .with(SignedClass::ConsensusCommit, tree.signed_tree().unwrap());
        Arc::new(BlockWitness::sign(infos, &keys[author as usize]))
    }

    #[tokio::test]
    async fn trees_of_a_quorum_certify_the_commits_that_they_cover() {
        let (context, keys) = context_with_keys();
        let metrics = &context.metrics.node_metrics;
        let all = commits(6);
        let mut tree = CommitTree::new(&context, all[..4].iter().copied());
        assert_eq!(tree.signed_tree().unwrap().num_leaves(), 4);
        assert_eq!(metrics.pq_commit_tree_size.get(), 4);

        tree.observe(&context, authority(0), &witness(&keys, 0, &all[..4]));
        tree.observe(&context, authority(1), &witness(&keys, 1, &all[..4]));
        assert_eq!(tree.certified_index(), 0);
        tree.observe(&context, authority(2), &witness(&keys, 2, &all[..3]));
        assert_eq!(tree.certified_index(), 3);
        assert_eq!(metrics.pq_certified_commit_index.get(), 3);

        // Authority 2 signs more commits than the local tree has. The entry is checked once the
        // local tree reaches its size.
        tree.observe(&context, authority(2), &witness(&keys, 2, &all[..6]));
        assert_eq!(tree.verified_index(authority(2)), 3);
        tree.append(&context, all[4]);
        assert_eq!(tree.verified_index(authority(2)), 3);
        tree.append(&context, all[5]);
        assert_eq!(tree.verified_index(authority(2)), 6);
        assert_eq!(tree.certified_index(), 4);
        assert_eq!(metrics.pq_certified_commit_index.get(), 4);
        assert_eq!(metrics.pq_commit_tree_size.get(), 6);
    }

    #[tokio::test]
    async fn a_tree_of_other_commits_is_not_verified() {
        let (context, keys) = context_with_keys();
        let all = commits(3);
        let mut tree = CommitTree::new(&context, all.iter().copied());
        let forked = vec![all[0], commit(2, CommitDigest::MAX)];
        tree.observe(&context, authority(1), &witness(&keys, 1, &forked));
        assert_eq!(tree.verified_index(authority(1)), 0);
        let hostname = &context.committee.authority(authority(1)).hostname;
        assert_eq!(
            context
                .metrics
                .node_metrics
                .pq_commit_tree_observations
                .with_label_values(&[hostname.as_str(), "mismatch"])
                .get(),
            1
        );
    }

    #[tokio::test]
    async fn certificates_certify_the_commits_that_a_quorum_covers() {
        let (context, keys) = context_with_keys();
        let all = commits(6);
        let mut tree = CommitTree::new(&context, all.iter().copied());
        tree.observe(&context, authority(0), &witness(&keys, 0, &all[..6]));
        tree.observe(&context, authority(1), &witness(&keys, 1, &all[..5]));
        tree.observe(&context, authority(2), &witness(&keys, 2, &all[..4]));
        assert_eq!(tree.certified_index(), 4);

        let certificate = tree.certificate(&context, 4).unwrap();
        verify_commit_certificate(&context, all[3], &certificate).unwrap();
        // Only authorities 0 and 1 cover commit 5.
        assert!(tree.certificate(&context, 5).is_none());
        // The certificate of commit 4 does not certify another commit.
        assert!(verify_commit_certificate(&context, all[2], &certificate).is_err());
        let forked = commit(4, CommitDigest::MAX);
        assert!(verify_commit_certificate(&context, forked, &certificate).is_err());
        assert!(verify_commit_certificate(&context, all[3], b"not a certificate").is_err());

        // In another epoch the signatures do not verify.
        let (committee, _) = local_committee_and_keys_with_pq_keys(1, vec![1; 4], &[true; 4]);
        let other_epoch = context.clone().with_committee(committee);
        assert!(verify_commit_certificate(&other_epoch, all[3], &certificate).is_err());
    }

    #[tokio::test]
    async fn commit_sync_uses_certificates_when_witnesses_are_on() {
        let (context, _) = context_with_keys();
        assert!(pq_commit_certification(&context));
        let mut disabled = context.clone();
        disabled
            .protocol_config
            .set_pq_block_witnesses_for_testing(false);
        assert!(!pq_commit_certification(&disabled));
        let (committee, _) =
            local_committee_and_keys_with_pq_keys(0, vec![1; 4], &[true, true, false, false]);
        let few_keys = context.clone().with_committee(committee);
        // With witnesses required, commit votes never certify commits, so a committee whose keys
        // hold less than a quorum certifies nothing.
        assert_eq!(
            pq_commit_certification(&few_keys),
            REQUIRE_PQ_BLOCK_SIGNATURE
        );
    }

    #[tokio::test]
    #[should_panic(expected = "does not follow")]
    async fn commits_must_be_appended_in_order() {
        let (context, _) = context_with_keys();
        let all = commits(3);
        let mut tree = CommitTree::new(&context, all[..1].iter().copied());
        tree.append(&context, all[2]);
    }
}
