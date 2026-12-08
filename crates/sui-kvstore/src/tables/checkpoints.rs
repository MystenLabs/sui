// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checkpoints table: stores full checkpoint data indexed by sequence number.

use anyhow::Result;
use anyhow::ensure;
use bytes::Bytes;
use mysten_common::ZipDebugEqIteratorExt;
use serde::Deserialize;
use serde::Serialize;
use sui_types::base_types::ExecutionDigests;
use sui_types::base_types::SequenceNumber;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::digests::CheckpointContentsDigest;
use sui_types::messages_checkpoint::{
    CheckpointContents, CheckpointContentsView, CheckpointSequenceNumber, CheckpointSummary,
    CheckpointTransactionContents,
};
use sui_types::signature::GenericSignature;

use crate::CheckpointData;

pub mod col {
    pub const SUMMARY: &str = "s";
    pub const SIGNATURES: &str = "sg";
    /// BCS-encoded [`CheckpointContents`](super::CheckpointContents), with user signatures.
    /// [`super::encode`] does not write it, and only rows written by older indexer versions
    /// have it. Those rows are not backfilled, so readers still accept it for rows that lack
    /// `cs`.
    pub const CONTENTS: &str = "c";
    /// BCS-encoded [`super::ContentsWithoutSignatures`]. Each transaction's user signatures are
    /// in the `sg` column of its row in the `transactions` table. Rows written by indexer
    /// versions that predate this column lack it, and readers use `c` for those rows.
    pub const CONTENTS_WITHOUT_SIGNATURES: &str = "cs";
}

pub const NAME: &str = "checkpoints";

/// [`CheckpointContents`] with the user signatures removed. A checkpoint's user signatures are
/// most of the size of its contents, and the `transactions` table already stores them, so this
/// is what a reader needs from the checkpoint row to rebuild the contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContentsWithoutSignatures {
    /// From [`CheckpointContents::V1`]: the digests of each transaction.
    V1(Vec<ExecutionDigests>),
    /// From [`CheckpointContents::V2`].
    V2(Vec<TransactionWithoutSignatures>),
}

/// A transaction of [`CheckpointContents::V2`] with its user signatures removed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionWithoutSignatures {
    pub digests: ExecutionDigests,
    /// For each of the transaction's user signatures, in order, the version of the
    /// `AddressAliases` object that was used to verify it.
    pub address_aliases_versions: Vec<Option<SequenceNumber>>,
}

impl ContentsWithoutSignatures {
    pub fn new(contents: &CheckpointContents) -> Self {
        match contents.inner() {
            CheckpointContentsView::V1 { transactions, .. } => Self::V1(transactions.to_vec()),
            CheckpointContentsView::V2(transactions) => Self::V2(
                transactions
                    .iter()
                    .map(|tx| TransactionWithoutSignatures {
                        digests: tx.digest,
                        address_aliases_versions: tx
                            .user_signatures
                            .iter()
                            .map(|(_, version)| *version)
                            .collect(),
                    })
                    .collect(),
            ),
        }
    }

    /// The digests of each transaction, in contents order.
    pub fn iter(&self) -> impl Iterator<Item = &ExecutionDigests> + '_ {
        let (v1, v2) = match self {
            Self::V1(transactions) => (Some(transactions.iter()), None),
            Self::V2(transactions) => (None, Some(transactions.iter().map(|tx| &tx.digests))),
        };
        v1.into_iter().flatten().chain(v2.into_iter().flatten())
    }

    /// Rebuild the checkpoint contents from `user_signatures`, which holds each transaction's
    /// user signatures in contents order, and check them against `content_digest`, the digest
    /// the checkpoint summary commits to.
    ///
    /// Fails if the number of transactions differs, or if the rebuilt contents have a different
    /// digest, as they do when a signature is missing, extra, or out of order.
    pub fn with_signatures(
        self,
        user_signatures: Vec<Vec<GenericSignature>>,
        content_digest: &CheckpointContentsDigest,
    ) -> Result<CheckpointContents> {
        let transaction_count = match &self {
            Self::V1(transactions) => transactions.len(),
            Self::V2(transactions) => transactions.len(),
        };
        ensure!(
            transaction_count == user_signatures.len(),
            "contents have {transaction_count} transactions, but got user signatures for {}",
            user_signatures.len(),
        );

        let contents = match self {
            Self::V1(transactions) => {
                CheckpointContents::new_with_digests_and_signatures(transactions, user_signatures)
            }
            Self::V2(transactions) => CheckpointContents::new_v2_with_transactions(
                transactions
                    .into_iter()
                    .zip_debug_eq(user_signatures)
                    .map(|(tx, signatures)| CheckpointTransactionContents {
                        digest: tx.digests,
                        user_signatures: signatures
                            .into_iter()
                            .zip_debug_eq(tx.address_aliases_versions)
                            .collect(),
                    })
                    .collect(),
            ),
        };
        ensure!(
            contents.digest() == content_digest,
            "rebuilt contents have digest {}, but the summary commits to {content_digest}",
            contents.digest(),
        );
        Ok(contents)
    }
}

pub fn encode_key(sequence_number: CheckpointSequenceNumber) -> Vec<u8> {
    sequence_number.to_be_bytes().to_vec()
}

/// The cells of a checkpoint's row. The contents are stored without user signatures, as `cs`;
/// see [`ContentsWithoutSignatures`].
pub fn encode(
    summary: &CheckpointSummary,
    signatures: &AuthorityStrongQuorumSignInfo,
    contents: &CheckpointContents,
) -> Result<[(&'static str, Bytes); 3]> {
    let contents_without_signatures = ContentsWithoutSignatures::new(contents);
    Ok([
        (col::SUMMARY, Bytes::from(bcs::to_bytes(summary)?)),
        (col::SIGNATURES, Bytes::from(bcs::to_bytes(signatures)?)),
        (
            col::CONTENTS_WITHOUT_SIGNATURES,
            Bytes::from(bcs::to_bytes(&contents_without_signatures)?),
        ),
    ])
}

pub fn decode(row: &[(Bytes, Bytes)]) -> Result<CheckpointData> {
    let mut summary = None;
    let mut contents = None;
    let mut signatures = None;
    let mut contents_without_signatures = None;

    for (column, value) in row {
        match column.as_ref() {
            b"s" => summary = Some(bcs::from_bytes(value)?),
            b"c" => contents = Some(bcs::from_bytes(value)?),
            b"sg" => signatures = Some(bcs::from_bytes(value)?),
            b"cs" => contents_without_signatures = Some(bcs::from_bytes(value)?),
            _ => {}
        }
    }

    Ok(CheckpointData {
        summary,
        contents,
        signatures,
        contents_without_signatures,
    })
}

#[cfg(test)]
mod tests {
    use sui_types::crypto::AccountKeyPair;
    use sui_types::crypto::Signature;
    use sui_types::crypto::get_key_pair;

    use super::*;

    /// A distinct user signature for each `seed`.
    fn user_signature(keypair: &AccountKeyPair, seed: u8) -> GenericSignature {
        GenericSignature::Signature(Signature::new_hashed(&[seed], keypair))
    }

    /// Each transaction's user signatures: a system transaction with none, a single-signer
    /// transaction, and a sponsored transaction with two.
    fn user_signatures() -> Vec<Vec<GenericSignature>> {
        let (_, keypair) = get_key_pair::<AccountKeyPair>();
        vec![
            vec![],
            vec![user_signature(&keypair, 1)],
            vec![user_signature(&keypair, 2), user_signature(&keypair, 3)],
        ]
    }

    fn v1_contents() -> CheckpointContents {
        CheckpointContents::new_with_digests_and_signatures(
            (0..3).map(|_| ExecutionDigests::random()),
            user_signatures(),
        )
    }

    fn v2_contents() -> CheckpointContents {
        let address_aliases_versions = [
            vec![],
            vec![Some(SequenceNumber::from_u64(7))],
            vec![None, Some(SequenceNumber::from_u64(9))],
        ];
        CheckpointContents::new_v2_with_transactions(
            user_signatures()
                .into_iter()
                .zip_debug_eq(address_aliases_versions)
                .map(|(signatures, versions)| CheckpointTransactionContents {
                    digest: ExecutionDigests::random(),
                    user_signatures: signatures.into_iter().zip_debug_eq(versions).collect(),
                })
                .collect(),
        )
    }

    fn signatures_of(contents: &CheckpointContents) -> Vec<Vec<GenericSignature>> {
        contents
            .clone()
            .into_iter_with_signatures()
            .map(|(_, signatures)| signatures)
            .collect()
    }

    /// Encode `contents` as the `cs` cell, decode the row, and rebuild the contents with
    /// `user_signatures`, checked against the digest of `contents`.
    fn round_trip(
        contents: &CheckpointContents,
        user_signatures: Vec<Vec<GenericSignature>>,
    ) -> Result<CheckpointContents> {
        let value = bcs::to_bytes(&ContentsWithoutSignatures::new(contents))?;
        let row = [(
            Bytes::from_static(col::CONTENTS_WITHOUT_SIGNATURES.as_bytes()),
            Bytes::from(value),
        )];
        decode(&row)?
            .contents_without_signatures
            .expect("row has a `cs` cell")
            .with_signatures(user_signatures, contents.digest())
    }

    /// V1 and V2 contents, with system, single-signer, and sponsored transactions, rebuild to
    /// the same contents, keeping the version (V1 or V2), each transaction's signature order,
    /// and the V2 `AddressAliases` versions.
    #[test]
    fn rebuilds_contents_from_transaction_signatures() {
        for contents in [v1_contents(), v2_contents()] {
            let rebuilt = round_trip(&contents, signatures_of(&contents)).unwrap();
            // Both sides have computed their cached digest, which `CheckpointContents`
            // equality also compares.
            assert_eq!(rebuilt, contents);
        }
    }

    #[test]
    fn rejects_signatures_for_a_different_number_of_transactions() {
        for contents in [v1_contents(), v2_contents()] {
            let mut user_signatures = signatures_of(&contents);
            user_signatures.pop();
            let error = round_trip(&contents, user_signatures).unwrap_err();
            assert!(error.to_string().contains("transactions"), "{error}");
        }
    }

    /// A sponsored transaction's signatures in a different order than the contents had them,
    /// as an older writer could have stored them, rebuild to contents the summary does not
    /// commit to.
    #[test]
    fn rejects_signatures_in_a_different_order() {
        for contents in [v1_contents(), v2_contents()] {
            let mut user_signatures = signatures_of(&contents);
            user_signatures[2].swap(0, 1);
            let error = round_trip(&contents, user_signatures).unwrap_err();
            assert!(error.to_string().contains("digest"), "{error}");
        }
    }
}
