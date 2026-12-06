// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use bytes::Bytes;
use sui_indexer_alt_reader::kv_loader::TransactionContents;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::messages_checkpoint::CheckpointSummary;

use crate::scope::ExecutionObjectMap;

/// A checkpoint received from gRPC with pre-deserialized data for subscriber consumption.
pub(crate) struct ProcessedCheckpoint {
    pub(crate) summary: CheckpointSummary,
    /// The checkpoint's `CheckpointContents`, BCS-serialized as received from upstream, and served
    /// back out as these bytes. Each transaction's user signatures are decoded from it.
    pub(crate) contents_bcs: Bytes,
    pub(crate) signature: AuthorityStrongQuorumSignInfo,
    pub(crate) transactions: Vec<ProcessedTransaction>,
    /// Checkpoint-wide execution objects (inputs and outputs across all transactions in the
    /// checkpoint, including tombstones for deleted/wrapped objects). Object visibility in a
    /// streamed scope is end-of-checkpoint, matching what the indexed Query API exposes.
    pub(crate) execution_objects: ExecutionObjectMap,
}

/// A transaction from a streamed checkpoint with pre-deserialized contents.
pub(crate) struct ProcessedTransaction {
    /// Wrapped in `Arc` so that subscribers (and resolvers within them) share a single deep
    /// copy of the per-tx contents instead of each cloning the whole `TransactionContents`.
    pub(crate) contents: Arc<TransactionContents>,
}
