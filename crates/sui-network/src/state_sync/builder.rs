// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::{
    Handle, PeerHeights, StateSyncEventLoop, StateSyncMessage, StateSyncServer,
    metrics::Metrics,
    server::{self, CheckpointContentsDownloadLimitLayer, Server, SizeLimitLayer},
};
use crate::discovery;
use anemo::codegen::InboundRequestLayer;
use anemo_tower::{inflight_limit, rate_limit};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};
use sui_config::node::ArchiveReaderConfig;
use sui_config::p2p::StateSyncConfig;
use sui_protocol_config::Chain;
use sui_types::messages_checkpoint::VerifiedCheckpoint;
use sui_types::storage::WriteStore;
use tap::Pipe;
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinSet,
};

pub struct Builder<S> {
    store: Option<S>,
    config: Option<StateSyncConfig>,
    metrics: Option<Metrics>,
    archive_config: Option<ArchiveReaderConfig>,
    discovery_sender: Option<discovery::Sender>,
    chain_override: Option<Chain>,
}

impl Builder<()> {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self {
            store: None,
            config: None,
            metrics: None,
            archive_config: None,
            discovery_sender: None,
            chain_override: None,
        }
    }
}

impl<S> Builder<S> {
    pub fn store<NewStore>(self, store: NewStore) -> Builder<NewStore> {
        Builder {
            store: Some(store),
            config: self.config,
            metrics: self.metrics,
            archive_config: self.archive_config,
            discovery_sender: self.discovery_sender,
            chain_override: self.chain_override,
        }
    }

    pub fn discovery_sender(mut self, sender: discovery::Sender) -> Self {
        self.discovery_sender = Some(sender);
        self
    }

    pub fn config(mut self, config: StateSyncConfig) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_metrics(mut self, registry: &prometheus::Registry) -> Self {
        self.metrics = Some(Metrics::enabled(registry));
        self
    }

    pub fn archive_config(mut self, archive_config: Option<ArchiveReaderConfig>) -> Self {
        self.archive_config = archive_config;
        self
    }

    /// The chain whose protocol config the node follows, when a test sets one other than the
    /// chain of the genesis checkpoint. It decides which epochs need post-quantum certificates.
    pub fn chain_override(mut self, chain_override: Option<Chain>) -> Self {
        self.chain_override = chain_override;
        self
    }
}

impl<S> Builder<S>
where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    pub fn build(self) -> (UnstartedStateSync<S>, anemo::Router<anemo::ServicesSealed>) {
        let state_sync_config = self.config.clone().unwrap_or_default();
        let (mut builder, server) = self.build_internal();
        let mut state_sync_server = StateSyncServer::new(server);

        // Apply rate limits from configuration as needed.
        if let Some(limit) = state_sync_config.push_checkpoint_summary_rate_limit {
            state_sync_server = state_sync_server.add_layer_for_push_checkpoint_summary(
                InboundRequestLayer::new(rate_limit::RateLimitLayer::new(
                    governor::Quota::per_second(limit),
                    rate_limit::WaitMode::Block,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_summary_rate_limit {
            state_sync_server = state_sync_server.add_layer_for_get_checkpoint_summary(
                InboundRequestLayer::new(rate_limit::RateLimitLayer::new(
                    governor::Quota::per_second(limit),
                    rate_limit::WaitMode::Block,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_contents_rate_limit {
            state_sync_server = state_sync_server.add_layer_for_get_checkpoint_contents(
                InboundRequestLayer::new(rate_limit::RateLimitLayer::new(
                    governor::Quota::per_second(limit),
                    rate_limit::WaitMode::Block,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_contents_inflight_limit {
            state_sync_server = state_sync_server.add_layer_for_get_checkpoint_contents(
                InboundRequestLayer::new(inflight_limit::InflightLimitLayer::new(
                    limit,
                    inflight_limit::WaitMode::ReturnError,
                )),
            );
        }
        if let Some(limit) = state_sync_config.get_checkpoint_contents_per_checkpoint_limit {
            let layer = CheckpointContentsDownloadLimitLayer::new(limit);
            builder.download_limit_layer = Some(layer.clone());
            state_sync_server = state_sync_server
                .add_layer_for_get_checkpoint_contents(InboundRequestLayer::new(layer));
        }

        let router = anemo::Router::new()
            .add_rpc_service(state_sync_server)
            // Size limit layer applies to request messages only. This effectively
            // bounds only checkpoint summary size, because all other state sync
            // request messages are very small.
            .route_layer(SizeLimitLayer::new(
                state_sync_config.max_checkpoint_summary_size(),
            ));

        (builder, router)
    }

    pub(super) fn build_internal(self) -> (UnstartedStateSync<S>, Server<S>) {
        let Builder {
            store,
            config,
            metrics,
            archive_config,
            discovery_sender,
            chain_override,
        } = self;
        let store = store.unwrap();
        let config = config.unwrap_or_default();
        let metrics = metrics.unwrap_or_else(Metrics::disabled);

        let (sender, mailbox) = mpsc::channel(config.mailbox_capacity());
        let (checkpoint_event_sender, _receiver) =
            broadcast::channel(config.synced_checkpoint_broadcast_channel_capacity());
        let weak_sender = sender.downgrade();
        let handle = Handle {
            sender,
            checkpoint_event_sender: checkpoint_event_sender.clone(),
            metrics: metrics.clone(),
        };
        let peer_heights = PeerHeights {
            peers: HashMap::new(),
            unprocessed_checkpoints: HashMap::new(),
            sequence_number_to_digest: HashMap::new(),
            scores: HashMap::new(),
            wait_interval_when_no_peer_to_sync_content: config
                .wait_interval_when_no_peer_to_sync_content(),
            peer_scoring_window: config.peer_scoring_window(),
            peer_failure_rate: config.peer_failure_rate(),
            checkpoint_content_timeout_min: config.checkpoint_content_timeout_min(),
            checkpoint_content_timeout_max: config.checkpoint_content_timeout_max(),
            exploration_probability: config.exploration_probability(),
        }
        .pipe(RwLock::new)
        .pipe(Arc::new);

        let server = Server {
            store: store.clone(),
            peer_heights: peer_heights.clone(),
            sender: weak_sender,
            max_checkpoint_lookahead: config.max_checkpoint_lookahead(),
            max_full_contents_response_size: server::MAX_FULL_CHECKPOINT_CONTENTS_RESPONSE_SIZE,
            checkpoint_transactions_response_budget:
                server::CHECKPOINT_TRANSACTIONS_RESPONSE_BUDGET,
        };

        (
            UnstartedStateSync {
                config,
                handle,
                mailbox,
                store,
                download_limit_layer: None,
                peer_heights,
                checkpoint_event_sender,
                metrics,
                archive_config,
                discovery_sender,
                chain_override,
            },
            server,
        )
    }
}

pub struct UnstartedStateSync<S> {
    pub(super) config: StateSyncConfig,
    pub(super) handle: Handle,
    pub(super) mailbox: mpsc::Receiver<StateSyncMessage>,
    pub(super) download_limit_layer: Option<CheckpointContentsDownloadLimitLayer>,
    pub(super) store: S,
    pub(super) peer_heights: Arc<RwLock<PeerHeights>>,
    pub(super) checkpoint_event_sender: broadcast::Sender<VerifiedCheckpoint>,
    pub(super) metrics: Metrics,
    pub(super) archive_config: Option<ArchiveReaderConfig>,
    pub(super) discovery_sender: Option<discovery::Sender>,
    pub(super) chain_override: Option<Chain>,
}

impl<S> UnstartedStateSync<S>
where
    S: WriteStore + Clone + Send + Sync + 'static,
{
    pub(super) fn build(self, network: anemo::Network) -> (StateSyncEventLoop<S>, Handle) {
        let Self {
            config,
            handle,
            mailbox,
            download_limit_layer,
            store,
            peer_heights,
            checkpoint_event_sender,
            metrics,
            archive_config,
            discovery_sender,
            chain_override,
        } = self;

        (
            StateSyncEventLoop {
                config,
                mailbox,
                weak_sender: handle.sender.downgrade(),
                tasks: JoinSet::new(),
                sync_checkpoint_summaries_task: None,
                sync_checkpoint_contents_task: None,
                download_limit_layer,
                store,
                peer_heights,
                checkpoint_event_sender,
                network,
                metrics,
                sync_checkpoint_from_archive_task: None,
                archive_config,
                discovery_sender,
                chain_override,
                pq_epoch_certificate_tasks: HashMap::new(),
            },
            handle,
        )
    }

    pub fn start(self, network: anemo::Network) -> Handle {
        let (event_loop, handle) = self.build(network);
        tokio::spawn(event_loop.start());

        handle
    }
}
