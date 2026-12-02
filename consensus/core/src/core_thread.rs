// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeSet, fmt::Debug, sync::Arc};

use async_trait::async_trait;
use consensus_types::block::{BlockRef, Round};
use mysten_metrics::{
    monitored_mpsc::{Receiver, Sender, WeakSender, channel},
    monitored_scope, spawn_logged_monitored_task,
};
use parking_lot::RwLock;
use thiserror::Error;
use tokio::sync::{oneshot, watch};
use tracing::warn;

use crate::{
    block::{BlockAPI as _, VerifiedBlock},
    commit::CertifiedCommits,
    context::Context,
    core::Core,
    core_thread::CoreError::Shutdown,
    dag_state::DagState,
    error::{ConsensusError, ConsensusResult},
    task::join_and_propagate_panic,
};

const CORE_THREAD_COMMANDS_CHANNEL_SIZE: usize = 2000;

/// Maximum number of queued AddBlocks commands processed together.
const MAX_ADD_BLOCKS_COMMANDS_PER_BATCH: usize = 100;

enum CoreThreadCommand {
    /// Add blocks to be processed and accepted
    AddBlocks(Vec<VerifiedBlock>, oneshot::Sender<BTreeSet<BlockRef>>),
    /// Checks if block refs exist locally and sync missing ones.
    CheckBlockRefs(Vec<BlockRef>, oneshot::Sender<BTreeSet<BlockRef>>),
    /// Adds certified commits and their certification blocks for processing and acceptance.
    /// Returns missing ancestors of certification voting blocks. Blocks included in certified commits
    /// cannot have missing ancestors.
    AddCertifiedCommits(CertifiedCommits, oneshot::Sender<BTreeSet<BlockRef>>),
    /// Called when the min round has passed or the leader timeout occurred and a block should be produced.
    /// When the command is called with `force = true`, then the block will be created for `round` skipping
    /// any checks (ex leader existence of previous round). More information can be found on the `Core` component.
    NewBlock(Round, oneshot::Sender<()>, bool),
    /// Request missing blocks that need to be synced.
    GetMissing(oneshot::Sender<BTreeSet<BlockRef>>),
}

#[derive(Error, Debug)]
pub enum CoreError {
    #[error("Core thread shutdown: {0}")]
    Shutdown(String),
}

/// The interface to dispatch commands to CoreThread and Core.
/// Also this allows the easier mocking during unit tests.
#[async_trait]
pub trait CoreThreadDispatcher: Sync + Send + 'static {
    async fn add_blocks(&self, blocks: Vec<VerifiedBlock>)
    -> Result<BTreeSet<BlockRef>, CoreError>;

    async fn check_block_refs(
        &self,
        block_refs: Vec<BlockRef>,
    ) -> Result<BTreeSet<BlockRef>, CoreError>;

    async fn add_certified_commits(
        &self,
        commits: CertifiedCommits,
    ) -> Result<BTreeSet<BlockRef>, CoreError>;

    async fn new_block(&self, round: Round, force: bool) -> Result<(), CoreError>;

    async fn get_missing_blocks(&self) -> Result<BTreeSet<BlockRef>, CoreError>;

    /// Sets the estimated delay to propagate a block to a quorum of peers, in
    /// number of rounds.
    fn set_propagation_delay(&self, delay: Round) -> Result<(), CoreError>;

    fn set_last_known_proposed_round(&self, round: Round) -> Result<(), CoreError>;
}

pub(crate) struct CoreThreadHandle {
    sender: Sender<CoreThreadCommand>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl CoreThreadHandle {
    pub async fn stop(self) {
        // drop the sender, that will force all the other weak senders to not able to upgrade.
        drop(self.sender);
        join_and_propagate_panic(self.join_handle).await;
    }
}

struct CoreThread {
    core: Core,
    receiver: Receiver<CoreThreadCommand>,
    rx_propagation_delay: watch::Receiver<Round>,
    rx_last_known_proposed_round: watch::Receiver<Round>,
    context: Arc<Context>,
}

impl CoreThread {
    pub async fn run(mut self) -> ConsensusResult<()> {
        let result = self.run_inner().await;
        self.core.stop().await;
        result
    }

    /// Adds the blocks of several AddBlocks commands to Core in one call. Each sender receives the
    /// missing ancestors of its own blocks, so callers fetch them only from peers that have them.
    fn add_blocks_batch(
        &mut self,
        mut batch: Vec<(Vec<VerifiedBlock>, oneshot::Sender<BTreeSet<BlockRef>>)>,
    ) -> ConsensusResult<()> {
        if batch.len() == 1 {
            let (blocks, sender) = batch.pop().unwrap();
            let missing_block_refs = self.core.add_blocks(blocks)?;
            sender.send(missing_block_refs).ok();
            return Ok(());
        }
        let all_blocks = batch
            .iter()
            .flat_map(|(blocks, _)| blocks.iter().cloned())
            .collect();
        let missing_block_refs = self.core.add_blocks(all_blocks)?;
        for (blocks, sender) in batch {
            let own_missing = blocks
                .iter()
                .flat_map(|block| block.ancestors().iter())
                .filter(|ancestor| missing_block_refs.contains(ancestor))
                .copied()
                .collect();
            sender.send(own_missing).ok();
        }
        Ok(())
    }

    /// Processes one command. Returns a command that was dequeued while batching and must be
    /// processed next.
    fn process_command(
        &mut self,
        command: CoreThreadCommand,
    ) -> ConsensusResult<Option<CoreThreadCommand>> {
        self.context.metrics.node_metrics.core_lock_dequeued.inc();
        let mut next_command = None;
        match command {
            CoreThreadCommand::AddBlocks(blocks, sender) => {
                let _scope = monitored_scope("CoreThread::loop::add_blocks");
                // Merge queued AddBlocks commands, so commit and proposal are attempted
                // once per batch instead of once per block. A command of another kind
                // ends the batch and is processed next, preserving order.
                let mut batch = vec![(blocks, sender)];
                while batch.len() < MAX_ADD_BLOCKS_COMMANDS_PER_BATCH {
                    match self.receiver.try_recv() {
                        Ok(CoreThreadCommand::AddBlocks(blocks, sender)) => {
                            self.context.metrics.node_metrics.core_lock_dequeued.inc();
                            batch.push((blocks, sender));
                        }
                        Ok(command) => {
                            next_command = Some(command);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                self.add_blocks_batch(batch)?;
            }
            CoreThreadCommand::CheckBlockRefs(block_refs, sender) => {
                let _scope = monitored_scope("CoreThread::loop::check_block_refs");
                let missing_block_refs = self.core.check_block_refs(block_refs)?;
                sender.send(missing_block_refs).ok();
            }
            CoreThreadCommand::AddCertifiedCommits(commits, sender) => {
                let _scope = monitored_scope("CoreThread::loop::add_certified_commits");
                let missing_block_refs = self.core.add_certified_commits(commits)?;
                sender.send(missing_block_refs).ok();
            }
            CoreThreadCommand::NewBlock(round, sender, force) => {
                let _scope = monitored_scope("CoreThread::loop::new_block");
                self.core.new_block(round, force)?;
                sender.send(()).ok();
            }
            CoreThreadCommand::GetMissing(sender) => {
                let _scope = monitored_scope("CoreThread::loop::get_missing");
                sender.send(self.core.get_missing_blocks()).ok();
            }
        }
        Ok(next_command)
    }

    async fn run_inner(&mut self) -> ConsensusResult<()> {
        tracing::debug!("Started core thread");

        loop {
            tokio::select! {
                command = self.receiver.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    let mut next_command = Some(command);
                    while let Some(command) = next_command.take() {
                        next_command = self.process_command(command)?;
                    }
                }
                _ = self.rx_last_known_proposed_round.changed() => {
                    let _scope = monitored_scope("CoreThread::loop::set_last_known_proposed_round");
                    let round = *self.rx_last_known_proposed_round.borrow();
                    self.core.set_last_known_proposed_round(round);
                    // `round` arg is meant to avoid proposing below already proposed round.
                    // Passing Round::MAX to select the threshold clock round for proposing.
                    self.core.new_block(Round::MAX, true)?;
                }
                _ = self.rx_propagation_delay.changed() => {
                    let _scope = monitored_scope("CoreThread::loop::set_propagation_delay");
                    let should_propose_before = self.core.should_propose();
                    let propagation_delay = *self.rx_propagation_delay.borrow();
                    self.core.set_propagation_delay(
                        propagation_delay
                    );
                    if !should_propose_before && self.core.should_propose() {
                        // If core cannot propose before but can propose now, try to produce a new block to ensure liveness,
                        // because block proposal could have been skipped.
                        self.core.new_block(Round::MAX, true)?;
                    }
                }
            }
        }

        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct ChannelCoreThreadDispatcher {
    context: Arc<Context>,
    sender: WeakSender<CoreThreadCommand>,
    tx_propagation_delay: Arc<watch::Sender<Round>>,
    tx_last_known_proposed_round: Arc<watch::Sender<Round>>,
}

impl ChannelCoreThreadDispatcher {
    pub(crate) fn start(
        context: Arc<Context>,
        _dag_state: &RwLock<DagState>,
        core: Core,
    ) -> (Self, CoreThreadHandle) {
        let (sender, receiver) =
            channel("consensus_core_commands", CORE_THREAD_COMMANDS_CHANNEL_SIZE);
        let (tx_propagation_delay, mut rx_propagation_delay) = watch::channel(0);
        let (tx_last_known_proposed_round, mut rx_last_known_proposed_round) = watch::channel(0);
        rx_propagation_delay.mark_unchanged();
        rx_last_known_proposed_round.mark_unchanged();
        let core_thread = CoreThread {
            core,
            receiver,
            rx_propagation_delay,
            rx_last_known_proposed_round,
            context: context.clone(),
        };

        let join_handle = spawn_logged_monitored_task!(
            async move {
                if let Err(err) = core_thread.run().await
                    && !matches!(err, ConsensusError::Shutdown)
                {
                    panic!("Fatal error occurred: {err}");
                }
            },
            "ConsensusCoreThread"
        );

        // Explicitly using downgraded sender in order to allow sharing the CoreThreadDispatcher but
        // able to shutdown the CoreThread by dropping the original sender.
        let dispatcher = ChannelCoreThreadDispatcher {
            context,
            sender: sender.downgrade(),
            tx_propagation_delay: Arc::new(tx_propagation_delay),
            tx_last_known_proposed_round: Arc::new(tx_last_known_proposed_round),
        };
        let handle = CoreThreadHandle {
            join_handle,
            sender,
        };
        (dispatcher, handle)
    }

    async fn send(&self, command: CoreThreadCommand) {
        self.context.metrics.node_metrics.core_lock_enqueued.inc();
        if let Some(sender) = self.sender.upgrade()
            && let Err(err) = sender.send(command).await
        {
            warn!(
                "Couldn't send command to core thread, probably is shutting down: {}",
                err
            );
        }
    }
}

#[async_trait]
impl CoreThreadDispatcher for ChannelCoreThreadDispatcher {
    async fn add_blocks(
        &self,
        blocks: Vec<VerifiedBlock>,
    ) -> Result<BTreeSet<BlockRef>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddBlocks(blocks, sender))
            .await;
        let missing_block_refs = receiver.await.map_err(|e| Shutdown(e.to_string()))?;

        Ok(missing_block_refs)
    }

    async fn check_block_refs(
        &self,
        block_refs: Vec<BlockRef>,
    ) -> Result<BTreeSet<BlockRef>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::CheckBlockRefs(block_refs, sender))
            .await;
        let missing_block_refs = receiver.await.map_err(|e| Shutdown(e.to_string()))?;

        Ok(missing_block_refs)
    }

    async fn add_certified_commits(
        &self,
        commits: CertifiedCommits,
    ) -> Result<BTreeSet<BlockRef>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::AddCertifiedCommits(commits, sender))
            .await;
        let missing_block_refs = receiver.await.map_err(|e| Shutdown(e.to_string()))?;
        Ok(missing_block_refs)
    }

    async fn new_block(&self, round: Round, force: bool) -> Result<(), CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::NewBlock(round, sender, force))
            .await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    async fn get_missing_blocks(&self) -> Result<BTreeSet<BlockRef>, CoreError> {
        let (sender, receiver) = oneshot::channel();
        self.send(CoreThreadCommand::GetMissing(sender)).await;
        receiver.await.map_err(|e| Shutdown(e.to_string()))
    }

    fn set_propagation_delay(&self, propagation_delay: Round) -> Result<(), CoreError> {
        self.tx_propagation_delay
            .send(propagation_delay)
            .map_err(|e| Shutdown(e.to_string()))
    }

    fn set_last_known_proposed_round(&self, round: Round) -> Result<(), CoreError> {
        self.tx_last_known_proposed_round
            .send(round)
            .map_err(|e| Shutdown(e.to_string()))
    }
}

// TODO: complete the Mock for thread dispatcher to be used from several tests
#[cfg(test)]
#[derive(Default)]
pub(crate) struct MockCoreThreadDispatcher {
    add_blocks: parking_lot::Mutex<Vec<VerifiedBlock>>,
    missing_blocks: parking_lot::Mutex<BTreeSet<BlockRef>>,
    last_known_proposed_round: parking_lot::Mutex<Vec<Round>>,
}

#[cfg(test)]
impl MockCoreThreadDispatcher {
    #[cfg(test)]
    pub(crate) async fn get_add_blocks(&self) -> Vec<VerifiedBlock> {
        let mut add_blocks = self.add_blocks.lock();
        add_blocks.drain(0..).collect()
    }

    #[cfg(test)]
    pub(crate) async fn stub_missing_blocks(&self, block_refs: BTreeSet<BlockRef>) {
        let mut missing_blocks = self.missing_blocks.lock();
        missing_blocks.extend(block_refs);
    }

    #[cfg(test)]
    pub(crate) async fn get_last_own_proposed_round(&self) -> Vec<Round> {
        let last_known_proposed_round = self.last_known_proposed_round.lock();
        last_known_proposed_round.clone()
    }
}

#[cfg(test)]
#[async_trait]
impl CoreThreadDispatcher for MockCoreThreadDispatcher {
    async fn add_blocks(
        &self,
        blocks: Vec<VerifiedBlock>,
    ) -> Result<BTreeSet<BlockRef>, CoreError> {
        let mut add_blocks = self.add_blocks.lock();
        add_blocks.extend(blocks);
        Ok(BTreeSet::new())
    }

    async fn check_block_refs(
        &self,
        _block_refs: Vec<BlockRef>,
    ) -> Result<BTreeSet<BlockRef>, CoreError> {
        Ok(BTreeSet::new())
    }

    async fn add_certified_commits(
        &self,
        _commits: CertifiedCommits,
    ) -> Result<BTreeSet<BlockRef>, CoreError> {
        todo!()
    }

    async fn new_block(&self, _round: Round, _force: bool) -> Result<(), CoreError> {
        Ok(())
    }

    async fn get_missing_blocks(&self) -> Result<BTreeSet<BlockRef>, CoreError> {
        let mut missing_blocks = self.missing_blocks.lock();
        let result = missing_blocks.clone();
        missing_blocks.clear();
        Ok(result)
    }

    fn set_propagation_delay(&self, _propagation_delay: Round) -> Result<(), CoreError> {
        todo!();
    }

    fn set_last_known_proposed_round(&self, round: Round) -> Result<(), CoreError> {
        let mut last_known_proposed_round = self.last_known_proposed_round.lock();
        last_known_proposed_round.push(round);
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use parking_lot::RwLock;
    use tokio::time::timeout;

    use super::*;
    use crate::{
        CommitConsumerArgs,
        block::{BlockAPI, TestBlock, genesis_blocks},
        block_manager::BlockManager,
        block_verifier::NoopBlockVerifier,
        commit_observer::CommitObserver,
        context::Context,
        core::CoreSignals,
        dag_state::DagState,
        leader_schedule::LeaderSchedule,
        round_tracker::RoundTracker,
        storage::{Store, WriteBatch, mem_store::MemStore},
        transaction::{TransactionClient, TransactionConsumer, TransactionConsumerPool},
        transaction_vote_tracker::TransactionVoteTracker,
    };

    #[tokio::test]
    async fn test_core_thread() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_pool = Arc::new(TransactionConsumerPool::new(TransactionConsumer::new(
            tx_receiver,
            priority_tx_receiver,
            context.clone(),
        )));
        let transaction_vote_tracker = TransactionVoteTracker::new(
            context.clone(),
            Arc::new(NoopBlockVerifier {}),
            dag_state.clone(),
        );
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        let _block_receiver = signal_receivers.block_broadcast_receiver();
        let (commit_consumer, _commit_receiver) = CommitConsumerArgs::new(0, 0);
        let commit_observer = CommitObserver::new(
            context.clone(),
            commit_consumer,
            dag_state.clone(),
            transaction_vote_tracker.clone(),
        )
        .await;
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));
        let round_tracker = Arc::new(RwLock::new(RoundTracker::new(context.clone(), vec![])));
        let core = Core::new_validator(
            context.clone(),
            leader_schedule,
            transaction_pool,
            transaction_vote_tracker,
            block_manager,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state.clone(),
            false,
            round_tracker,
        );

        let (core_dispatcher, handle) =
            ChannelCoreThreadDispatcher::start(context, &dag_state, core);

        // Now create some clones of the dispatcher
        let dispatcher_1 = core_dispatcher.clone();
        let dispatcher_2 = core_dispatcher.clone();

        // Try to send some commands
        assert!(dispatcher_1.add_blocks(vec![]).await.is_ok());
        assert!(dispatcher_2.add_blocks(vec![]).await.is_ok());

        // Now shutdown the dispatcher
        handle.stop().await;

        // Try to send some commands
        assert!(dispatcher_1.add_blocks(vec![]).await.is_err());
        assert!(dispatcher_2.add_blocks(vec![]).await.is_err());
    }

    #[tokio::test]
    async fn test_batched_add_blocks_return_own_missing_ancestors() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());
        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store.clone())));
        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_pool = Arc::new(TransactionConsumerPool::new(TransactionConsumer::new(
            tx_receiver,
            priority_tx_receiver,
            context.clone(),
        )));
        let transaction_vote_tracker = TransactionVoteTracker::new(
            context.clone(),
            Arc::new(NoopBlockVerifier {}),
            dag_state.clone(),
        );
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        let _block_receiver = signal_receivers.block_broadcast_receiver();
        let (commit_consumer, _commit_receiver) = CommitConsumerArgs::new(0, 0);
        let commit_observer = CommitObserver::new(
            context.clone(),
            commit_consumer,
            dag_state.clone(),
            transaction_vote_tracker.clone(),
        )
        .await;
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));
        let round_tracker = Arc::new(RwLock::new(RoundTracker::new(context.clone(), vec![])));
        let core = Core::new_validator(
            context.clone(),
            leader_schedule,
            transaction_pool,
            transaction_vote_tracker,
            block_manager,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state.clone(),
            false,
            round_tracker,
        );
        let (core_dispatcher, handle) =
            ChannelCoreThreadDispatcher::start(context.clone(), &dag_state, core);

        let genesis = genesis_blocks(&context)
            .iter()
            .map(|b| b.reference())
            .collect::<Vec<_>>();
        // Round 1 blocks of authorities 1 and 2. Neither is sent to Core.
        let missing_1 = VerifiedBlock::new_for_test(
            TestBlock::new(1, 1).set_ancestors(genesis.clone()).build(),
        );
        let missing_2 = VerifiedBlock::new_for_test(
            TestBlock::new(1, 2).set_ancestors(genesis.clone()).build(),
        );
        let block_a = VerifiedBlock::new_for_test(
            TestBlock::new(2, 1)
                .set_ancestors(vec![missing_1.reference()])
                .build(),
        );
        let block_b = VerifiedBlock::new_for_test(
            TestBlock::new(2, 2)
                .set_ancestors(vec![missing_2.reference()])
                .build(),
        );

        // Both commands are queued before the core thread runs, so they are processed together.
        let (missing_a, missing_b) = tokio::join!(
            core_dispatcher.add_blocks(vec![block_a]),
            core_dispatcher.add_blocks(vec![block_b]),
        );
        assert_eq!(missing_a.unwrap(), BTreeSet::from([missing_1.reference()]));
        assert_eq!(missing_b.unwrap(), BTreeSet::from([missing_2.reference()]));

        handle.stop().await;
    }

    #[tokio::test]
    async fn test_last_known_sync_wakes_threshold_clock_round() {
        telemetry_subscribers::init_for_testing();
        let (context, mut key_pairs) = Context::new_for_test(4);
        let context = Arc::new(context);
        let store = Arc::new(MemStore::new());

        let mut last_round_blocks = genesis_blocks(&context);
        let mut all_blocks = last_round_blocks.clone();
        for round in 1..=2 {
            let mut this_round_blocks = Vec::new();
            for (index, _authority) in context.committee.authorities() {
                let block = VerifiedBlock::new_for_test(
                    TestBlock::new(round, index.value() as u32)
                        .set_ancestors(last_round_blocks.iter().map(|b| b.reference()).collect())
                        .build(),
                );
                this_round_blocks.push(block);
            }
            all_blocks.extend(this_round_blocks.clone());
            last_round_blocks = this_round_blocks;
        }
        store
            .write(WriteBatch::default().blocks(all_blocks))
            .expect("Storage error");

        let dag_state = Arc::new(RwLock::new(DagState::new(context.clone(), store)));
        assert_eq!(
            dag_state.read().get_last_proposed_block().unwrap().round(),
            2
        );
        assert_eq!(dag_state.read().threshold_clock_round(), 3);

        let block_manager = BlockManager::new(context.clone(), dag_state.clone());
        let (_transaction_client, tx_receiver, priority_tx_receiver) =
            TransactionClient::new(context.clone());
        let transaction_pool = Arc::new(TransactionConsumerPool::new(TransactionConsumer::new(
            tx_receiver,
            priority_tx_receiver,
            context.clone(),
        )));
        let transaction_vote_tracker = TransactionVoteTracker::new(
            context.clone(),
            Arc::new(NoopBlockVerifier {}),
            dag_state.clone(),
        );
        transaction_vote_tracker.recover_blocks_after_round(dag_state.read().gc_round());
        let (signals, signal_receivers) = CoreSignals::new(context.clone());
        let mut block_receiver = signal_receivers.block_broadcast_receiver();
        let (commit_consumer, _commit_receiver) = CommitConsumerArgs::new(0, 0);
        let commit_observer = CommitObserver::new(
            context.clone(),
            commit_consumer,
            dag_state.clone(),
            transaction_vote_tracker.clone(),
        )
        .await;
        let leader_schedule = Arc::new(LeaderSchedule::from_store(
            context.clone(),
            dag_state.clone(),
        ));
        let round_tracker = Arc::new(RwLock::new(RoundTracker::new(context.clone(), vec![])));
        let core = Core::new_validator(
            context.clone(),
            leader_schedule,
            transaction_pool,
            transaction_vote_tracker,
            block_manager,
            commit_observer,
            signals,
            key_pairs.remove(context.own_index.value()).1,
            dag_state.clone(),
            true,
            round_tracker,
        );

        let (core_dispatcher, handle) =
            ChannelCoreThreadDispatcher::start(context, &dag_state, core);

        let recovered_block = timeout(Duration::from_secs(5), block_receiver.recv())
            .await
            .expect("timed out waiting for recovered block")
            .expect("block broadcast closed");
        assert_eq!(recovered_block.block.round(), 2);

        assert!(
            timeout(Duration::from_millis(100), block_receiver.recv())
                .await
                .is_err(),
            "round 3 must not be proposed before last-known sync completes"
        );

        core_dispatcher
            .set_last_known_proposed_round(1)
            .expect("core thread should be running");

        let proposed_block = timeout(Duration::from_secs(5), async {
            loop {
                let block = block_receiver.recv().await.expect("block broadcast closed");
                if block.block.round() == 3 {
                    return block;
                }
            }
        })
        .await
        .expect("timed out waiting for threshold-clock proposal");
        assert_eq!(
            proposed_block.block.author(),
            core_dispatcher.context.own_index
        );

        handle.stop().await;
    }
}
