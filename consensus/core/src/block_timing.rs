// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::{SystemTime, UNIX_EPOCH};

use consensus_config::AuthorityIndex;
use consensus_types::block::BlockDigest;

use crate::{
    block::{BlockAPI, SignedBlock, VerifiedBlock},
    context::Context,
};

/// This experiment samples 1/64 of block digests at every stage and peer.
/// Only sampled network payloads incur extra deserialization.
pub(crate) struct BlockTiming {
    digest: BlockDigest,
    epoch: u64,
    round: u32,
    author: AuthorityIndex,
    created_ms: u64,
    bytes: usize,
}

impl BlockTiming {
    fn sampled(digest: BlockDigest) -> bool {
        digest.0[0] & 63 == 0
    }

    pub(crate) fn serialized(bytes: &[u8]) -> Option<Self> {
        let digest = VerifiedBlock::compute_digest(bytes);
        if !Self::sampled(digest) {
            return None;
        }
        let block: SignedBlock = bcs::from_bytes(bytes).ok()?;
        Some(Self {
            digest,
            epoch: block.epoch(),
            round: block.round(),
            author: block.author(),
            created_ms: block.timestamp_ms(),
            bytes: bytes.len(),
        })
    }

    pub(crate) fn verified(block: &VerifiedBlock) -> Option<Self> {
        Self::sampled(block.digest()).then(|| Self {
            digest: block.digest(),
            epoch: block.epoch(),
            round: block.round(),
            author: block.author(),
            created_ms: block.timestamp_ms(),
            bytes: block.serialized().len(),
        })
    }

    pub(crate) fn record(
        &self,
        context: &Context,
        peer: AuthorityIndex,
        stage: &'static str,
        wall_us: u64,
        elapsed_us: u64,
    ) {
        tracing::info!(
            target: "ptn_block_timing",
            stage,
            local = context.own_index.value(),
            peer = peer.value(),
            block_digest = ?self.digest,
            epoch = self.epoch,
            round = self.round,
            author = self.author.value(),
            block_created_ms = self.created_ms,
            bytes = self.bytes,
            wall_us,
            elapsed_us,
            "PTN_BLOCK_TIMING"
        );
    }
}

pub(crate) fn wall_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::TestBlock;

    #[tokio::test]
    async fn wire_and_verified_probes_correlate_without_changing_payloads() {
        let mut sampled = 0;
        for round in 1..=256 {
            let block = VerifiedBlock::new_for_test(
                TestBlock::new(round, 2).set_timestamp_ms(123456).build(),
            );
            let original = block.serialized().clone();
            let wire = BlockTiming::serialized(&original);
            let verified = BlockTiming::verified(&block);
            assert_eq!(wire.is_some(), verified.is_some());
            if let (Some(wire), Some(verified)) = (wire, verified) {
                sampled += 1;
                assert_eq!(wire.digest, verified.digest);
                assert_eq!(wire.round, round);
                assert_eq!(wire.author, block.author());
                assert_eq!(wire.created_ms, 123456);
                assert_eq!(wire.bytes, original.len());
            }
            assert_eq!(block.serialized(), &original);
        }
        assert!(sampled > 0 && sampled < 256);
    }
}
