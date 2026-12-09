// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The [`RequestSummary`] each ledger request reports for the access line, shared by every server
//! that implements `LedgerService`.

use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId;

use crate::RequestSummary;

/// A request that names `checkpoint` by sequence number, or no checkpoint.
pub fn checkpoint(checkpoint: Option<u64>) -> RequestSummary {
    RequestSummary {
        checkpoint,
        ..Default::default()
    }
}

/// A `GetCheckpoint` request, which names its checkpoint by sequence number or digest, or asks for
/// the latest one.
pub fn get_checkpoint(request: &GetCheckpointRequest) -> RequestSummary {
    match &request.checkpoint_id {
        Some(CheckpointId::SequenceNumber(sequence_number)) => checkpoint(Some(*sequence_number)),
        Some(CheckpointId::Digest(_)) => RequestSummary {
            by_digest: true,
            ..Default::default()
        },
        _ => RequestSummary::default(),
    }
}

/// A batch request naming `batch_size` keys.
pub fn batch(batch_size: usize) -> RequestSummary {
    RequestSummary {
        batch_size: Some(batch_size),
        ..Default::default()
    }
}

/// A list request over the checkpoints from `start_checkpoint` to `end_checkpoint`, as requested.
pub fn list(start_checkpoint: Option<u64>, end_checkpoint: Option<u64>) -> RequestSummary {
    RequestSummary {
        start_checkpoint,
        end_checkpoint,
        ..Default::default()
    }
}
