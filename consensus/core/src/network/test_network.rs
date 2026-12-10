// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use async_trait::async_trait;
use bytes::Bytes;
use consensus_config::AuthorityIndex;
use consensus_types::block::{BlockRef, Round};
use futures::stream;
use parking_lot::Mutex;

use crate::{
    block::VerifiedBlock,
    commit::{CommitRange, TrustedCommit},
    error::ConsensusResult,
    network::{
        BlockStream, BlockStreamFilter, NodeId, ObserverBlockStream, ObserverNetworkService,
        ObserverStreamItem, PeerId, ValidatorNetworkService,
    },
};

use super::{ExtendedSerializedBlock, SerializedBlockForm};

pub(crate) struct TestService {
    pub(crate) handle_send_block: Vec<(AuthorityIndex, ExtendedSerializedBlock)>,
    pub(crate) handle_fetch_blocks: Vec<(AuthorityIndex, Vec<BlockRef>)>,
    pub(crate) handle_subscribe_blocks: Vec<(AuthorityIndex, Round)>,
    pub(crate) handle_fetch_commits: Vec<(AuthorityIndex, CommitRange)>,
    pub(crate) handle_stream_blocks: Vec<(NodeId, BlockStreamFilter)>,
    pub(crate) own_blocks: Vec<ExtendedSerializedBlock>,
    pub(crate) observer_blocks: Option<tokio::sync::broadcast::Sender<Bytes>>,
}

impl TestService {
    pub(crate) fn new() -> Self {
        Self {
            handle_send_block: Vec::new(),
            handle_fetch_blocks: Vec::new(),
            handle_subscribe_blocks: Vec::new(),
            handle_fetch_commits: Vec::new(),
            handle_stream_blocks: Vec::new(),
            own_blocks: Vec::new(),
            observer_blocks: None,
        }
    }

    #[cfg_attr(msim, allow(dead_code))]
    pub(crate) fn add_own_blocks(&mut self, blocks: Vec<ExtendedSerializedBlock>) {
        self.own_blocks.extend(blocks);
    }
}

#[async_trait]
impl ValidatorNetworkService for Mutex<TestService> {
    async fn handle_send_block(
        &self,
        peer: AuthorityIndex,
        block: ExtendedSerializedBlock,
    ) -> ConsensusResult<()> {
        let mut state = self.lock();
        state.handle_send_block.push((peer, block));
        Ok(())
    }

    async fn handle_subscribe_blocks(
        &self,
        peer: AuthorityIndex,
        last_received: Round,
    ) -> ConsensusResult<BlockStream> {
        let mut state = self.lock();
        state.handle_subscribe_blocks.push((peer, last_received));
        let own_blocks = state
            .own_blocks
            .iter()
            // Let index in own_blocks be the round, and skip blocks <= last_received round.
            .skip(last_received as usize + 1)
            .cloned()
            .collect::<Vec<_>>();
        Ok(Box::pin(stream::iter(own_blocks)))
    }

    async fn handle_fetch_blocks(
        &self,
        peer: AuthorityIndex,
        block_refs: Vec<BlockRef>,
        _fetch_after_rounds: Vec<Round>,
        _fetch_missing_ancestors: bool,
    ) -> ConsensusResult<Vec<Bytes>> {
        self.lock().handle_fetch_blocks.push((peer, block_refs));
        Ok(vec![])
    }

    async fn handle_fetch_commits(
        &self,
        peer: AuthorityIndex,
        commit_range: CommitRange,
    ) -> ConsensusResult<(Vec<TrustedCommit>, Vec<VerifiedBlock>)> {
        self.lock().handle_fetch_commits.push((peer, commit_range));
        Ok((vec![], vec![]))
    }

    async fn handle_fetch_latest_blocks(
        &self,
        _peer: AuthorityIndex,
        _authorities: Vec<AuthorityIndex>,
    ) -> ConsensusResult<Vec<Bytes>> {
        unimplemented!("Unimplemented")
    }

    async fn handle_get_latest_rounds(
        &self,
        _peer: AuthorityIndex,
    ) -> ConsensusResult<(Vec<Round>, Vec<Round>)> {
        unimplemented!("Unimplemented")
    }
}

#[async_trait]
impl ObserverNetworkService for Mutex<TestService> {
    async fn handle_block(&self, _peer: PeerId, _block: Bytes) -> ConsensusResult<()> {
        unimplemented!("ObserverNetworkService handle_block not implemented for TestService")
    }

    async fn handle_stream_blocks(
        &self,
        peer: NodeId,
        highest_round_per_authority: Vec<Round>,
        filter: BlockStreamFilter,
    ) -> ConsensusResult<ObserverBlockStream> {
        use futures::stream;

        {
            let mut state = self.lock();
            state.handle_stream_blocks.push((peer, filter));
            if let Some(sender) = &state.observer_blocks {
                let receiver = sender.subscribe();
                return Ok(Box::pin(stream::unfold(
                    receiver,
                    |mut receiver| async move {
                        receiver.recv().await.ok().map(|block| {
                            (
                                ObserverStreamItem {
                                    blocks: vec![block],
                                    auxiliary_data: Default::default(),
                                },
                                receiver,
                            )
                        })
                    },
                )));
            }
        }

        let blocks_to_send = {
            let state = self.lock();
            let min_round = highest_round_per_authority
                .iter()
                .min()
                .copied()
                .unwrap_or(0);

            state
                .own_blocks
                .iter()
                .skip(min_round as usize + 1)
                .cloned()
                .collect::<Vec<_>>()
        };

        let block_stream =
            stream::iter(
                blocks_to_send
                    .into_iter()
                    .map(|extended_block| ObserverStreamItem {
                        blocks: vec![match extended_block.block {
                            SerializedBlockForm::Full(bytes) => bytes,
                            SerializedBlockForm::Slim(bytes) => bytes,
                        }],
                        auxiliary_data: Default::default(),
                    }),
            );

        Ok(Box::pin(block_stream))
    }

    async fn handle_fetch_blocks(
        &self,
        _peer: NodeId,
        _block_refs: Vec<BlockRef>,
        _fetch_after_rounds: Vec<Round>,
        _fetch_missing_ancestors: bool,
    ) -> ConsensusResult<Vec<Bytes>> {
        unimplemented!("ObserverNetworkService fetch_blocks not implemented for TestService")
    }

    async fn handle_fetch_commits(
        &self,
        _peer: NodeId,
        _commit_range: CommitRange,
    ) -> ConsensusResult<(Vec<TrustedCommit>, Vec<VerifiedBlock>)> {
        unimplemented!("ObserverNetworkService fetch_commits not implemented for TestService")
    }
}
