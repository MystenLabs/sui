// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    fmt::Display,
    sync::Arc,
};

use consensus_core::{BlockAPI, CommitRef, VerifiedBlock};
use consensus_types::block::{BlockRef, TransactionIndex};
use fastcrypto::hash::HashFunction as _;
use itertools::Itertools as _;
use sui_types::{
    digests::Digest,
    messages_consensus::{AuthorityIndex, ConsensusTransaction},
};

pub(crate) struct ParsedTransaction {
    // Transaction from consensus output. Copies with identical bytes after the tracking id share
    // one value, including the tracking id of the first copy in the commit.
    pub(crate) transaction: Arc<ConsensusTransaction>,
    // Whether the transaction was rejected in voting.
    pub(crate) rejected: bool,
    // Bytes length of the serialized transaction
    pub(crate) serialized_len: usize,
    pub(crate) block_timestamp_ms: u64,
}

pub(crate) trait ConsensusCommitAPI: Display {
    /// Returns the ref of consensus output.
    fn commit_ref(&self) -> CommitRef;

    fn leader_round(&self) -> u64;
    fn leader_author_index(&self) -> AuthorityIndex;

    /// Returns epoch UNIX timestamp in milliseconds
    fn commit_timestamp_ms(&self) -> u64;

    /// Returns a unique global index for each committed sub-dag.
    fn commit_sub_dag_index(&self) -> u64;

    /// Returns all accepted and rejected transactions per block in the commit in deterministic order.
    fn transactions(&self) -> Vec<(BlockRef, Vec<ParsedTransaction>)>;

    /// Returns a debug string of all rejected transactions.
    fn rejected_transactions_digest(&self) -> Digest;
    fn rejected_transactions_debug_string(&self) -> String;
}

impl ConsensusCommitAPI for consensus_core::CommittedSubDag {
    fn commit_ref(&self) -> CommitRef {
        self.commit_ref
    }

    fn leader_round(&self) -> u64 {
        self.leader.round as u64
    }

    fn leader_author_index(&self) -> AuthorityIndex {
        self.leader.author.value() as AuthorityIndex
    }

    fn commit_timestamp_ms(&self) -> u64 {
        // TODO: Enforce ordered timestamp in Mysticeti.
        self.timestamp_ms
    }

    fn commit_sub_dag_index(&self) -> u64 {
        self.commit_ref.index.into()
    }

    fn transactions(&self) -> Vec<(BlockRef, Vec<ParsedTransaction>)> {
        parse_commit_transactions(&self.blocks, &self.rejected_transactions_by_block)
    }

    fn rejected_transactions_digest(&self) -> Digest {
        let mut hasher = sui_types::crypto::DefaultHash::new();
        bcs::serialize_into(&mut hasher, &self.rejected_transactions_by_block).unwrap();
        hasher.finalize().digest.into()
    }

    fn rejected_transactions_debug_string(&self) -> String {
        let str = self
            .rejected_transactions_by_block
            .iter()
            .map(|(block_ref, rejected_transactions)| {
                format!(
                    "{block_ref}: [{}]",
                    rejected_transactions
                        .iter()
                        .map(|tx| tx.to_string())
                        .join(",")
                )
            })
            .join(", ");
        let digest = self.rejected_transactions_digest();
        format!("({digest}): [{str}]")
    }
}

const TRACKING_ID_LEN: usize = 8;

/// Parses all transactions of a commit.
/// Copies of a transaction whose serialized bytes after the leading `tracking_id` are identical,
/// the common case for one transaction submitted through several validators, are decoded once
/// per commit and share the first copy's value, including its `tracking_id`. Copies whose claims
/// or signatures differ have different bytes and are decoded separately.
fn parse_commit_transactions(
    blocks: &[VerifiedBlock],
    rejected_transactions_by_block: &BTreeMap<BlockRef, Vec<TransactionIndex>>,
) -> Vec<(BlockRef, Vec<ParsedTransaction>)> {
    let num_transactions = blocks.iter().map(|b| b.transactions().len()).sum();
    let mut first_copy: HashMap<&[u8], (usize, usize)> = HashMap::with_capacity(num_transactions);
    let mut output: Vec<(BlockRef, Vec<ParsedTransaction>)> = Vec::with_capacity(blocks.len());
    for (block_index, block) in blocks.iter().enumerate() {
        let round = block.round();
        let authority = block.author().value() as AuthorityIndex;
        let block_timestamp_ms = block.timestamp_ms();
        let rejected_transaction_indices: BTreeSet<TransactionIndex> =
            rejected_transactions_by_block
                .get(&block.reference())
                .into_iter()
                .flatten()
                .copied()
                .collect();
        let decode = |data: &[u8]| match bcs::from_bytes::<ConsensusTransaction>(data) {
            Ok(transaction) => transaction,
            Err(err) => {
                panic!(
                    "Failed to deserialize sequenced consensus transaction(this should not happen) {err} from {authority} at {round}"
                );
            }
        };
        let mut parsed: Vec<ParsedTransaction> = Vec::with_capacity(block.transactions().len());
        for (index, tx) in block.transactions().iter().enumerate() {
            let data = tx.data();
            let transaction = match data.split_first_chunk::<TRACKING_ID_LEN>() {
                Some((_tracking_id, payload)) => match first_copy.entry(payload) {
                    Entry::Occupied(entry) => {
                        let (source_block, source_index) = *entry.get();
                        let source = if source_block == block_index {
                            &parsed[source_index]
                        } else {
                            &output[source_block].1[source_index]
                        };
                        Arc::clone(&source.transaction)
                    }
                    Entry::Vacant(entry) => {
                        entry.insert((block_index, index));
                        Arc::new(decode(data))
                    }
                },
                None => Arc::new(decode(data)),
            };
            // System transactions are always accepted; only user transactions can be rejected.
            let rejected = transaction.is_user_transaction()
                && rejected_transaction_indices.contains(&(index as TransactionIndex));
            parsed.push(ParsedTransaction {
                transaction,
                rejected,
                serialized_len: data.len(),
                block_timestamp_ms,
            });
        }
        output.push((block.reference(), parsed));
    }
    output
}

#[cfg(test)]
mod tests {
    use consensus_core::{CommitDigest, CommittedSubDag, TestBlock, Transaction};
    use fastcrypto::traits::KeyPair as _;
    use sui_types::{
        base_types::{AuthorityName, SuiAddress, random_object_ref},
        crypto::{AccountKeyPair, AuthorityKeyPair, get_key_pair},
        messages_consensus::ConsensusTransaction,
        transaction::{PlainTransactionWithClaims, TransactionData, VerifiedTransaction},
        utils::to_sender_signed_transaction,
    };

    use super::*;

    fn user_transaction(amount: u64) -> PlainTransactionWithClaims {
        let (sender, keypair): (SuiAddress, AccountKeyPair) = get_key_pair();
        let data = TransactionData::new_transfer_sui(
            SuiAddress::ZERO,
            sender,
            Some(amount),
            random_object_ref(),
            1_000_000,
            1_000,
        );
        let tx = VerifiedTransaction::new_unchecked(to_sender_signed_transaction(data, &keypair));
        PlainTransactionWithClaims::no_aliases(tx.into_inner())
    }

    fn authority_name() -> AuthorityName {
        let (_, keypair): (_, AuthorityKeyPair) = get_key_pair();
        keypair.public().into()
    }

    #[test]
    fn test_tracking_id_is_bcs_prefix() {
        let tx = ConsensusTransaction::new_user_transaction_v2_message(
            &authority_name(),
            user_transaction(1),
        );
        let bytes = bcs::to_bytes(&tx).unwrap();
        assert_eq!(&bytes[..TRACKING_ID_LEN], &tx.tracking_id);
    }

    #[test]
    fn test_parse_shares_decoding_across_copies() {
        let name_a = authority_name();
        let name_b = authority_name();
        let shared = user_transaction(1);
        let first = ConsensusTransaction::new_user_transaction_v2_message(&name_a, shared.clone());
        let first_copy = ConsensusTransaction::new_user_transaction_v2_message(&name_b, shared);
        assert_ne!(first.tracking_id, first_copy.tracking_id);
        let second =
            ConsensusTransaction::new_user_transaction_v2_message(&name_a, user_transaction(2));
        let end_of_publish = ConsensusTransaction::new_end_of_publish(name_a);
        let block_txs = |txs: &[&ConsensusTransaction]| {
            txs.iter()
                .map(|tx| Transaction::new(bcs::to_bytes(tx).unwrap()))
                .collect::<Vec<_>>()
        };
        let blocks = vec![
            VerifiedBlock::new_for_test(
                TestBlock::new(10, 0)
                    .set_transactions(block_txs(&[&first, &second, &first_copy]))
                    .build(),
            ),
            VerifiedBlock::new_for_test(
                TestBlock::new(10, 1)
                    .set_transactions(block_txs(&[&first_copy, &end_of_publish, &first]))
                    .build(),
            ),
        ];
        let submitted: Vec<Vec<&ConsensusTransaction>> = vec![
            vec![&first, &second, &first_copy],
            vec![&first_copy, &end_of_publish, &first],
        ];
        // Every copy of the shared transaction carries the value decoded from its first copy.
        let expected: Vec<Vec<&ConsensusTransaction>> = vec![
            vec![&first, &second, &first],
            vec![&first, &end_of_publish, &first],
        ];
        let leader = blocks[0].reference();
        let second_block = blocks[1].reference();
        let mut commit =
            CommittedSubDag::new(leader, blocks, 0, CommitRef::new(1, CommitDigest::MIN));
        commit
            .rejected_transactions_by_block
            .insert(second_block, vec![2]);

        let parsed =
            parse_commit_transactions(&commit.blocks, &commit.rejected_transactions_by_block);
        assert_eq!(parsed.len(), expected.len());
        for (block_index, (((_, parsed_block), expected_block), submitted_block)) in
            parsed.iter().zip_eq(expected).zip_eq(submitted).enumerate()
        {
            assert_eq!(parsed_block.len(), expected_block.len());
            for (tx_index, ((parsed, expected), submitted)) in parsed_block
                .iter()
                .zip_eq(expected_block)
                .zip_eq(submitted_block)
                .enumerate()
            {
                assert_eq!(
                    bcs::to_bytes(parsed.transaction.as_ref()).unwrap(),
                    bcs::to_bytes(expected).unwrap()
                );
                assert_eq!(parsed.transaction.tracking_id, expected.tracking_id);
                assert_eq!(parsed.transaction.key(), submitted.key());
                assert_eq!(
                    parsed.serialized_len,
                    bcs::to_bytes(submitted).unwrap().len()
                );
                assert_eq!(parsed.rejected, block_index == 1 && tx_index == 2);
                if let Some(tx) = expected.kind.as_user_transaction() {
                    assert_eq!(
                        parsed
                            .transaction
                            .kind
                            .as_user_transaction()
                            .unwrap()
                            .digest(),
                        tx.digest()
                    );
                }
            }
        }
        let shared = &parsed[0].1[0].transaction;
        assert_eq!(Arc::strong_count(shared), 4);
        for (block_index, tx_index) in [(0, 2), (1, 0), (1, 2)] {
            assert!(Arc::ptr_eq(
                shared,
                &parsed[block_index].1[tx_index].transaction
            ));
        }
        assert!(!Arc::ptr_eq(shared, &parsed[0].1[1].transaction));
    }
}
