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

use consensus_config::AuthorityIndex;
use shared_crypto::{
    merkle_accumulator::MerkleAccumulator,
    signed_info::{SignedClass, SignedHash, SignedTree},
    tree_tracker::{Observation, TreeTracker},
};
use tracing::warn;

use crate::{
    CommitIndex,
    block_witness::BlockWitness,
    commit::{CommitDigest, CommitRef},
    context::Context,
};

/// The leaf of a commit in the commit tree.
pub(crate) fn commit_hash(digest: CommitDigest) -> SignedHash {
    SignedHash::new(digest.into_inner())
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
    #[should_panic(expected = "does not follow")]
    async fn commits_must_be_appended_in_order() {
        let (context, _) = context_with_keys();
        let all = commits(3);
        let mut tree = CommitTree::new(&context, all[..1].iter().copied());
        tree.append(&context, all[2]);
    }
}
