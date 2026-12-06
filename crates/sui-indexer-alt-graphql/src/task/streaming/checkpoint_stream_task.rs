// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Checkpoint stream task.
//!
//! Maintains the connection to the fullnode's `SubscribeCheckpoints` gRPC
//! stream and broadcasts every checkpoint, in order, to GraphQL subscribers.
//!
//! ```text
//!   loop forever:
//!     connect (retry on transient errors, fail on auth/config)
//!     for each incoming checkpoint:
//!       if seq > last_broadcast + 1:
//!         recover_gap(last_broadcast + 1 ..= seq - 1)
//!       broadcast(checkpoint)
//!     on stream end: reconnect
//! ```
//!
//! # Reconnect
//!
//! gRPC connections drop for many reasons: rolling deploys, network blips,
//! server restarts. When the stream errors or closes, the task reconnects
//! with bounded exponential backoff. Transient errors retry indefinitely;
//! permanent gRPC errors (auth, config) terminate the task.
//!
//! # Gap recovery
//!
//! `SubscribeCheckpoints` resumes at the current tip on reconnect, not where
//! we left off. So after a drop, the first new message typically has a
//! sequence number well past the last we broadcast — checkpoints produced
//! during the drop are now invisible on the live stream.
//!
//! Detection happens on every incoming message: if `seq > last_broadcast + 1`,
//! the task fetches the missing checkpoints from kv-rpc (a `LedgerService`
//! endpoint serving historical checkpoints) and broadcasts them in order
//! before broadcasting the live message.
//!
//! ```text
//!   stream:    ... 10, 11   ╳ drop ╳   16, 17, 18 ...
//!                                       ↑ first after reconnect
//!
//!   on receive 16 (last_broadcast = 11):
//!     fetch 12..=15 from kv-rpc, broadcast 12..=15
//!     then broadcast 16
//! ```
//!
//! Recovery is chunked, with each chunk waiting for the kv-rpc indexer to
//! catch up. See `gap_recovery` for chunk size and retry semantics.
//!
//! # Subscriber view
//!
//! From a subscriber's perspective, the broadcast is strictly contiguous,
//! in-order, and contains no duplicates — there's no visible boundary
//! between recovered and live messages. Long disconnects converge naturally:
//! if recovery itself takes long enough that the validator advances past
//! the recovery target, the next live message is itself a gap, and detection
//! fires again.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::ensure;
use backoff::ExponentialBackoff;
use futures::StreamExt;
use itertools::Itertools as _;
use sui_futures::service::Service;
use sui_indexer_alt_reader::kv_loader::TransactionContents as NativeTransactionContents;
use sui_indexer_alt_reader::ledger_grpc_reader::LedgerGrpcReader;
use sui_package_resolver::Package;
use sui_rpc::field::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2::Checkpoint as ProtoCheckpoint;
use sui_rpc::proto::sui::rpc::v2::ExecutedTransaction as ProtoExecutedTransaction;
use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsRequest;
use sui_rpc::proto::sui::rpc::v2::SubscribeCheckpointsResponse;
use sui_rpc::proto::sui::rpc::v2::subscription_service_client::SubscriptionServiceClient;
use sui_sdk_types::ValidatorAggregatedSignature;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::effects::TransactionEffects;
use sui_types::effects::TransactionEvents;
use sui_types::messages_checkpoint::CheckpointContents;
use sui_types::messages_checkpoint::CheckpointSummary;
use sui_types::object::Object as NativeObject;
use sui_types::signature::GenericSignature;
use sui_types::transaction::TransactionData;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tonic::Streaming;
use tonic::codec::CompressionEncoding;
use tonic::transport::Endpoint;
use tonic::transport::Uri;
use tracing::info;
use tracing::warn;

use crate::config::SubscriptionConfig;
use crate::error::RpcError;
use crate::metrics::SubscriptionMetrics;
use crate::task::watermark::Watermarks;

use super::StreamedObjectStore;
use super::StreamedTransactionStore;
use super::StreamingPackageStore;
use super::SubscriptionReadiness;
use super::gap_recovery::recover_gap;
use super::processed_checkpoint::ProcessedCheckpoint;
use super::processed_checkpoint::ProcessedTransaction;

use std::collections::BTreeMap;

use sui_rpc::proto::sui::rpc::v2::changed_object::OutputObjectState;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;

// TODO: Make these configurable via SubscriptionConfig.
const MAX_GRPC_MESSAGE_SIZE_BYTES: usize = 128 * 1024 * 1024;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// A broadcast receiver used by subscription resolvers to receive processed checkpoints.
/// Stored in the GraphQL context; each subscriber calls `resubscribe()` to get its own
/// receiver. Using a Receiver (not Sender) ensures that when the stream task drops its
/// Sender, all subscribers receive `RecvError::Closed`.
pub(crate) type CheckpointBroadcaster = broadcast::Receiver<Arc<ProcessedCheckpoint>>;

/// Field mask requesting checkpoint-level and transaction-level fields needed by GraphQL resolvers.
///
/// - User signatures come only from `contents`, which carries every transaction's signatures.
///   Also requesting `transactions.signatures` would send each signature twice.
/// - Transactions come only as BCS. Their structured form is a plain conversion of the BCS, which
///   `TransactionContents::proto_transaction` computes when a resolver needs it.
/// - Effects come in full, because the server annotates their structured form with object types
///   and clever errors that cannot be derived from the BCS.
pub(crate) fn checkpoint_field_mask() -> FieldMask {
    FieldMask::from_paths([
        ProtoCheckpoint::path_builder().sequence_number(),
        ProtoCheckpoint::path_builder().summary().bcs().value(),
        ProtoCheckpoint::path_builder().signature().finish(),
        ProtoCheckpoint::path_builder().contents().bcs().value(),
        ProtoCheckpoint::path_builder()
            .transactions()
            .transaction()
            .bcs()
            .value(),
        ProtoCheckpoint::path_builder()
            .transactions()
            .effects()
            .finish(),
        ProtoCheckpoint::path_builder()
            .transactions()
            .events()
            .bcs()
            .value(),
        ProtoCheckpoint::path_builder()
            .transactions()
            .balance_changes()
            .finish(),
        // Checkpoint-level objects (deduplicated across transactions).
        // Per-transaction `transactions.objects` is not populated in streamed checkpoints.
        ProtoCheckpoint::path_builder()
            .objects()
            .objects()
            .bcs()
            .value(),
    ])
}

/// Handle on the checkpoint broadcast that subscription resolvers consume from. Registered in
/// the GraphQL context as a nominal type so its members do not clash with other context entries
/// that may be added later.
pub(crate) struct SubscriptionBroadcast {
    /// Receiver created with the channel and never `.recv()`'d. Subscribers call `resubscribe()`
    /// on it to get their own receivers; we also read `broadcaster.len()` to count how many
    /// checkpoints the live stream has broadcast since channel creation, which combined with
    /// `first_live_checkpoint` gives the current network tip without a separate atomic.
    broadcaster: CheckpointBroadcaster,
    /// Sequence number of the first checkpoint the live upstream stream broadcast through this
    /// channel. Distinct from any `resume_from` arg passed by subscribers (those refer to the
    /// kv-rpc resume fallback, not the live broadcast).
    first_live_checkpoint: u64,
    /// Per-subscriber metrics, shared with every stream this broadcast spawns.
    metrics: Arc<SubscriptionMetrics>,
}

impl SubscriptionBroadcast {
    pub(crate) fn new(
        broadcaster: CheckpointBroadcaster,
        first_live_checkpoint: u64,
        metrics: Arc<SubscriptionMetrics>,
    ) -> Self {
        Self {
            broadcaster,
            first_live_checkpoint,
            metrics,
        }
    }

    /// Per-subscriber metrics shared by every stream this broadcast spawns.
    pub(crate) fn metrics(&self) -> &SubscriptionMetrics {
        &self.metrics
    }

    /// Direct access to the broadcast receiver template. Subscribers should call
    /// `.resubscribe()` to get their own receiver.
    pub(crate) fn broadcaster(&self) -> &CheckpointBroadcaster {
        &self.broadcaster
    }

    /// Sequence number of the most recently broadcast checkpoint. Derived from the tokio-managed
    /// `broadcaster.len()` plus the immutable `first_live_checkpoint`, so there is no separate
    /// shared counter that could race with the broadcast `send`.
    pub(crate) fn network_tip(&self) -> u64 {
        self.first_live_checkpoint
            .saturating_add(self.broadcaster.len() as u64)
            .saturating_sub(1)
    }
}

/// Convert a broadcast `RecvError` into an `RpcError` to be yielded to the subscriber.
pub(crate) fn broadcast_error(e: broadcast::error::RecvError) -> RpcError {
    match e {
        broadcast::error::RecvError::Lagged(missed_count) => {
            warn!(missed_count, "Subscription lagged, disconnecting");
            anyhow::anyhow!(
                "Subscription too slow: missed {missed_count} checkpoints. \
                 Please reconnect and resume from your last seen checkpoint."
            )
            .into()
        }
        broadcast::error::RecvError::Closed => {
            warn!("Checkpoint broadcast channel closed");
            anyhow::anyhow!("Checkpoint stream has been shut down. Please reconnect.").into()
        }
    }
}

/// General error for a subscription interrupted by a gap or catch-up overflow. The specific reason
/// is logged at the call site; clients only see that they should reconnect and resume.
pub(crate) fn reconnect_error() -> RpcError {
    anyhow::anyhow!(
        "Subscription interrupted. Please reconnect and resume from your last seen checkpoint."
    )
    .into()
}

/// Background service that connects to a fullnode's gRPC SubscribeCheckpoints endpoint,
/// processes incoming checkpoints, and broadcasts them to subscription resolvers.
pub(crate) struct CheckpointStreamTask {
    uri: Uri,
    sender: broadcast::Sender<Arc<ProcessedCheckpoint>>,
    streaming_packages: Arc<StreamingPackageStore>,
    streaming_transactions: Arc<StreamedTransactionStore>,
    // Populated from the checkpoint's `execution_objects`.
    streaming_objects: Arc<StreamedObjectStore>,
    readiness: Arc<SubscriptionReadiness>,
    /// kv-rpc reader used to fill upstream gaps. Required: streaming subscriptions need a
    /// fallback source to recover from disconnects. lib.rs ensures this is configured when
    /// streaming is enabled.
    ledger_grpc_reader: LedgerGrpcReader,
    /// Watermarks receiver used by gap recovery to wait for kv-rpc to be at or past a target
    /// before fetching.
    watermarks_rx: watch::Receiver<Arc<Watermarks>>,
    gap_recovery_chunk_size: usize,
    metrics: Arc<SubscriptionMetrics>,
}

impl CheckpointStreamTask {
    /// Returns the task and the anchor receiver created with the broadcast channel. The
    /// receiver must outlive `run()` (which consumes the task), so the caller holds onto it
    /// and pairs it with the first streamed checkpoint (from `SubscriptionReadiness`) to
    /// build a `SubscriptionBroadcast` once readiness fires.
    pub(crate) fn new(
        uri: Uri,
        config: &SubscriptionConfig,
        streaming_packages: Arc<StreamingPackageStore>,
        streaming_transactions: Arc<StreamedTransactionStore>,
        streaming_objects: Arc<StreamedObjectStore>,
        readiness: Arc<SubscriptionReadiness>,
        ledger_grpc_reader: LedgerGrpcReader,
        watermarks_rx: watch::Receiver<Arc<Watermarks>>,
        metrics: Arc<SubscriptionMetrics>,
    ) -> (Self, CheckpointBroadcaster) {
        let (sender, broadcaster) = broadcast::channel(config.broadcast_buffer);
        let task = Self {
            uri,
            sender,
            streaming_packages,
            streaming_transactions,
            streaming_objects,
            readiness,
            ledger_grpc_reader,
            watermarks_rx,
            gap_recovery_chunk_size: config.gap_recovery_chunk_size,
            metrics,
        };
        (task, broadcaster)
    }

    /// Connect to the fullnode's gRPC SubscribeCheckpoints endpoint.
    async fn connect(&self) -> anyhow::Result<Streaming<SubscribeCheckpointsResponse>> {
        let endpoint = Endpoint::from(self.uri.clone()).connect_timeout(CONNECTION_TIMEOUT);

        let mut client = SubscriptionServiceClient::connect(endpoint)
            .await
            .context("Failed to connect to checkpoint stream")?
            .accept_compressed(CompressionEncoding::Zstd)
            .max_decoding_message_size(MAX_GRPC_MESSAGE_SIZE_BYTES);

        let mut request = SubscribeCheckpointsRequest::default();
        request.read_mask = Some(checkpoint_field_mask());

        let stream = client
            .subscribe_checkpoints(request)
            .await
            .context("Failed to subscribe to checkpoint stream")?
            .into_inner();

        Ok(stream)
    }

    /// Drive the upstream checkpoint stream. Reconnects on any failure with bounded backoff,
    /// detects gaps on each incoming checkpoint, and fills them via kv-rpc before broadcasting
    /// the live message. Permanent connect errors (auth / config) terminate the task; transient
    /// errors retry indefinitely.
    pub(crate) fn run(self) -> Service {
        Service::new().spawn_aborting(async move {
            let mut last_broadcast: Option<u64> = None;
            let mut first_live_recorded = false;

            loop {
                info!("Connecting to checkpoint stream at {}...", self.uri);
                let stream = backoff::future::retry(reconnect_backoff(), || async {
                    self.connect().await.map_err(|e| {
                        self.metrics.record_connect_failure(&e);
                        classify_connect_error(e)
                    })
                })
                .await
                .inspect_err(|_| {
                    self.metrics.record_termination("connect_error");
                })?;
                info!("Connected to checkpoint stream at {}", self.uri);

                self.consume_stream(stream, &mut last_broadcast, &mut first_live_recorded)
                    .await
                    .inspect_err(|_| {
                        self.metrics.record_termination("stream_error");
                    })?;
                self.metrics.upstream_disconnections.inc();
                warn!("Checkpoint stream ended, reconnecting");
            }
        })
    }

    /// Consume one connected stream until it ends or errors. On stream-level errors, logs
    /// and returns `Ok(())` so the caller reconnects. Per-message errors (malformed proto,
    /// gap recovery failure) propagate as `Err` and terminate the task.
    ///
    /// Generic over the stream type so tests can feed synthetic messages without standing
    /// up a real gRPC server. Tonic's `Streaming<T>` already implements `Stream`, so the
    /// production call site is unchanged.
    async fn consume_stream<S>(
        &self,
        mut stream: S,
        last_broadcast: &mut Option<u64>,
        first_live_recorded: &mut bool,
    ) -> anyhow::Result<()>
    where
        S: futures::Stream<Item = Result<SubscribeCheckpointsResponse, tonic::Status>> + Unpin,
    {
        while let Some(result) = stream.next().await {
            let response = match result {
                Ok(r) => r,
                Err(e) => {
                    warn!("Stream error: {e:#}");
                    return Ok(());
                }
            };

            let Some(checkpoint) = response.checkpoint else {
                continue;
            };
            let seq = checkpoint
                .sequence_number
                .context("Checkpoint without sequence_number")?;

            if !*first_live_recorded {
                self.readiness.record_first_live_checkpoint(seq);
                *first_live_recorded = true;
            }

            // Gap detection: synchronously fill any hole between last_broadcast and this
            // message before broadcasting the live cp.
            if let Some(last) = *last_broadcast
                && seq > last + 1
            {
                info!(from = last + 1, to = seq - 1, "Recovering gap");
                self.metrics.upstream_gap_recoveries.inc();
                recover_gap(
                    &self.ledger_grpc_reader,
                    &self.watermarks_rx,
                    &self.sender,
                    &self.metrics,
                    last + 1,
                    seq - 1,
                    self.gap_recovery_chunk_size,
                )
                .await?;
            }

            self.index_and_broadcast(checkpoint, seq)?;
            *last_broadcast = Some(seq);
        }

        Ok(())
    }

    /// Index packages from the checkpoint into the streaming store, signal eviction,
    /// then process and broadcast. Indexing exposes the checkpoint's packages to
    /// subscribers immediately, ahead of the ledger gRPC service's indexing. Recovered
    /// checkpoints from `recover_gap` skip this step because the gate already waits
    /// for every pipeline, including `ledger_grpc`, to catch up.
    fn index_and_broadcast(&self, checkpoint: ProtoCheckpoint, seq: u64) -> anyhow::Result<()> {
        // Index this checkpoint's packages and transactions into the streaming caches so subscribers
        // resolve them (e.g. `Object.previousTransaction`) while the checkpoint is ahead of the
        // persistent index; the eviction task drains each cache once the index catches up.
        self.streaming_packages
            .index_packages(seq, &extract_packages(&checkpoint));
        let processed = process_checkpoint(checkpoint).inspect_err(|_| {
            self.metrics.upstream_malformed_checkpoints.inc();
        })?;
        self.streaming_transactions
            .index_transactions(seq, &processed.transactions);
        // `execution_objects` is the streamed object source.
        self.streaming_objects
            .index_objects(seq, &processed.execution_objects);

        self.metrics.record_processed_checkpoint(
            "live",
            processed.summary.sequence_number,
            processed.summary.timestamp_ms,
        );

        // Ignore send errors: no active subscribers is a normal state.
        let _ = self.sender.send(Arc::new(processed));
        Ok(())
    }
}

/// Backoff between reconnect attempts: 1s growing to 5s max, no overall deadline.
/// Tight cap so we recover quickly from rolling deploys; infinite retry so the streaming
/// server stays alive through extended outages.
fn reconnect_backoff() -> ExponentialBackoff {
    ExponentialBackoff {
        initial_interval: Duration::from_secs(1),
        max_interval: Duration::from_secs(5),
        max_elapsed_time: None,
        ..Default::default()
    }
}

/// Classify connect errors as transient or permanent. gRPC codes that signal config problems
/// (auth, missing endpoint, malformed request) terminate the task; everything else retries.
fn classify_connect_error(e: anyhow::Error) -> backoff::Error<anyhow::Error> {
    use tonic::Code;
    let permanent = e.downcast_ref::<tonic::Status>().is_some_and(|s| {
        matches!(
            s.code(),
            Code::Unauthenticated
                | Code::PermissionDenied
                | Code::InvalidArgument
                | Code::Unimplemented
        )
    });

    if permanent {
        warn!("Permanent connect failure (config / auth issue): {e:#}");
        backoff::Error::permanent(e)
    } else {
        warn!("Connect failed, will retry: {e:#}");
        backoff::Error::transient(e)
    }
}

pub(crate) fn process_checkpoint(
    checkpoint: ProtoCheckpoint,
) -> anyhow::Result<ProcessedCheckpoint> {
    let sequence_number = checkpoint
        .sequence_number
        .context("Checkpoint without sequence_number")?;

    let summary: CheckpointSummary = checkpoint
        .summary
        .as_ref()
        .and_then(|s| s.bcs.as_ref())
        .context("Missing summary.bcs")?
        .deserialize()
        .context("Failed to deserialize checkpoint summary")?;

    let contents_bcs = checkpoint
        .contents
        .as_ref()
        .and_then(|c| c.bcs.as_ref())
        .and_then(|bcs| bcs.value.clone())
        .context("Missing contents.bcs")?;

    let checkpoint_contents: CheckpointContents =
        bcs::from_bytes(&contents_bcs).context("Failed to deserialize checkpoint contents")?;
    let contents = checkpoint_contents.inner();
    ensure!(
        contents.len() == checkpoint.transactions.len(),
        "Checkpoint {sequence_number} contents list {} transactions, but {} were received",
        contents.len(),
        checkpoint.transactions.len(),
    );

    let signature: AuthorityStrongQuorumSignInfo = {
        let sdk_sig = ValidatorAggregatedSignature::try_from(
            checkpoint.signature.as_ref().context("Missing signature")?,
        )
        .context("Failed to parse checkpoint signature")?;
        AuthorityStrongQuorumSignInfo::from(sdk_sig)
    };

    let timestamp_ms = summary.timestamp_ms;
    let cp_sequence_number = sequence_number;
    let checkpoint_objects = deserialize_checkpoint_objects(&checkpoint)?;

    // Seed the checkpoint-wide execution-objects map with every existing object version
    // carried by the proto. Tombstones for deleted/wrapped outputs are added below from each
    // transaction's effects because the proto doesn't carry deleted-object payloads.
    let mut execution_objects: BTreeMap<(ObjectID, SequenceNumber), Option<NativeObject>> =
        checkpoint_objects
            .iter()
            .map(|(k, v)| (*k, Some(v.clone())))
            .collect();

    let mut transactions = Vec::with_capacity(checkpoint.transactions.len());
    for (index, (proto, digests)) in checkpoint
        .transactions
        .iter()
        .zip_eq(contents.digests_iter())
        .enumerate()
    {
        add_tombstones(&mut execution_objects, proto)?;
        let signatures = contents
            .user_signatures(index)
            .with_context(|| {
                format!(
                    "Checkpoint {sequence_number} contents have no user signatures for \
                     transaction {index}"
                )
            })?
            .into_iter()
            .map(|(signature, _)| signature)
            .collect();
        let transaction = process_transaction(proto, signatures, timestamp_ms, cp_sequence_number)?;
        let digest = transaction.contents.digest()?;
        ensure!(
            digest == digests.transaction,
            "Checkpoint {sequence_number} contents list transaction {}, but {digest} was received",
            digests.transaction,
        );
        transactions.push(transaction);
    }

    Ok(ProcessedCheckpoint {
        summary,
        contents_bcs,
        signature,
        transactions,
        execution_objects: Arc::new(execution_objects),
    })
}

fn process_transaction(
    proto: &ProtoExecutedTransaction,
    signatures: Vec<GenericSignature>,
    timestamp_ms: u64,
    cp_sequence_number: u64,
) -> anyhow::Result<ProcessedTransaction> {
    let contents =
        hydrate_executed_transaction(proto, signatures, timestamp_ms, cp_sequence_number)?;
    Ok(ProcessedTransaction {
        contents: Arc::new(contents),
    })
}

/// Deserialize a proto `ExecutedTransaction` from a checkpoint (streamed live, recovered from a gap,
/// or backfilled) into native transaction contents, with the user `signatures` read from the
/// checkpoint's contents, tagging it with the checkpoint `timestamp_ms` and `cp_sequence_number` it
/// belongs to.
///
/// The proto transaction is not kept, because the checkpoint mask requests only its BCS;
/// `TransactionContents::proto_transaction` derives the structured form from the native data.
fn hydrate_executed_transaction(
    proto: &ProtoExecutedTransaction,
    signatures: Vec<GenericSignature>,
    timestamp_ms: u64,
    cp_sequence_number: u64,
) -> anyhow::Result<NativeTransactionContents> {
    let transaction_data: TransactionData = proto
        .transaction
        .as_ref()
        .and_then(|t| t.bcs.as_ref())
        .context("Missing transaction.bcs")?
        .deserialize()
        .context("Failed to deserialize transaction data")?;

    let effects: TransactionEffects = proto
        .effects
        .as_ref()
        .and_then(|e| e.bcs.as_ref())
        .context("Missing effects.bcs")?
        .deserialize()
        .context("Failed to deserialize transaction effects")?;

    let events: Vec<Arc<_>> = proto
        .events
        .as_ref()
        .and_then(|e| e.bcs.as_ref())
        .map(|bcs| {
            bcs.deserialize()
                .context("Failed to deserialize transaction events")
        })
        .transpose()?
        .map(|e: TransactionEvents| e.data.into_iter().map(Arc::new).collect())
        .unwrap_or_default();

    Ok(NativeTransactionContents::ExecutedTransaction(
        sui_indexer_alt_reader::kv_loader::ExecutedTransactionData {
            effects: Box::new(effects),
            events,
            transaction_data: Box::new(transaction_data),
            signatures,
            balance_changes: proto.balance_changes.clone(),
            proto_effects: proto.effects.clone(),
            proto_transaction: None,
            timestamp_ms: Some(timestamp_ms),
            cp_sequence_number: Some(cp_sequence_number),
        },
    ))
}

/// Extract package objects from a streamed checkpoint. Returned packages will be
/// inserted into the streaming index and queued for eventual eviction.
fn extract_packages(checkpoint: &ProtoCheckpoint) -> Vec<Arc<Package>> {
    let Some(object_set) = &checkpoint.objects else {
        return Vec::new();
    };
    let mut packages = Vec::new();
    for obj in &object_set.objects {
        let Some(bcs) = &obj.bcs else { continue };
        let Ok(native_obj) = bcs.deserialize::<NativeObject>() else {
            continue;
        };
        let Some(move_package) = native_obj.data.try_as_package() else {
            continue;
        };
        let Ok(package) = Package::read_from_package(move_package) else {
            continue;
        };
        packages.push(Arc::new(package));
    }
    packages
}

/// Deserialize all objects from the checkpoint-level ObjectSet.
fn deserialize_checkpoint_objects(
    checkpoint: &ProtoCheckpoint,
) -> anyhow::Result<BTreeMap<(ObjectID, SequenceNumber), NativeObject>> {
    let mut map = BTreeMap::new();
    if let Some(object_set) = &checkpoint.objects {
        for obj in &object_set.objects {
            if let Some(bcs) = &obj.bcs {
                let native_obj: NativeObject = bcs
                    .deserialize()
                    .context("Failed to deserialize checkpoint object BCS")?;
                map.insert((native_obj.id(), native_obj.version()), native_obj);
            }
        }
    }
    Ok(map)
}

/// Add tombstones (`None` entries) to a checkpoint-wide execution-objects map for any
/// `DoesNotExist` outputs in this transaction's effects. The proto's `objects` field doesn't
/// carry payloads for deleted/wrapped objects, so tombstones must come from effects; without
/// them, `execution_output_object_latest` would return the pre-deletion version of an object
/// that no longer exists at end-of-checkpoint.
fn add_tombstones(
    map: &mut BTreeMap<(ObjectID, SequenceNumber), Option<NativeObject>>,
    proto_tx: &ProtoExecutedTransaction,
) -> anyhow::Result<()> {
    let Some(effects) = &proto_tx.effects else {
        return Ok(());
    };

    let lamport_version = SequenceNumber::from_u64(
        effects
            .lamport_version
            .context("Effects should have lamport_version")?,
    );

    for changed_obj in &effects.changed_objects {
        if changed_obj.output_state() != OutputObjectState::DoesNotExist {
            continue;
        }
        let object_id: ObjectID = changed_obj
            .object_id
            .as_ref()
            .and_then(|id| id.parse().ok())
            .context("ChangedObject should have valid object_id")?;
        map.insert((object_id, lamport_version), None);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use sui_rpc::field::FieldMaskTree;
    use sui_rpc::merge::Merge;
    use sui_types::crypto::AccountKeyPair;
    use sui_types::crypto::get_key_pair;
    use sui_types::effects::TransactionEffectsAPI;
    use sui_types::event::Event;
    use sui_types::full_checkpoint_content::Checkpoint;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;
    use sui_types::transaction::Transaction;

    use super::*;

    /// The `CheckpointContents` layouts: V1 lists user signatures beside the transactions, V2 pairs
    /// each user signature with an address alias version.
    #[derive(Clone, Copy, Debug)]
    enum ContentsLayout {
        V1,
        V2,
    }

    /// A checkpoint of two transactions, each signed by two keys, with contents in `layout`. The
    /// first transaction creates object 0 and emits an event; the second deletes object 0.
    fn signed_checkpoint(layout: ContentsLayout) -> Checkpoint {
        let mut checkpoint = TestCheckpointBuilder::new(1)
            .start_transaction(0)
            .create_owned_object(0)
            .with_events(vec![Event::random_for_testing()])
            .finish_transaction()
            .start_transaction(0)
            .delete_object(0)
            .finish_transaction()
            .build_checkpoint();

        for tx in &mut checkpoint.transactions {
            let (_, first): (_, AccountKeyPair) = get_key_pair();
            let (_, second): (_, AccountKeyPair) = get_key_pair();
            let signed =
                Transaction::from_data_and_signer(tx.transaction.clone(), vec![&first, &second]);
            tx.signatures = signed.data().tx_signatures().to_vec();
        }

        let signatures = checkpoint
            .transactions
            .iter()
            .map(|tx| tx.signatures.clone());
        checkpoint.contents = match layout {
            ContentsLayout::V1 => CheckpointContents::new_with_digests_and_signatures(
                checkpoint
                    .transactions
                    .iter()
                    .map(|tx| tx.effects.execution_digests()),
                signatures.collect(),
            ),
            ContentsLayout::V2 => {
                let effects: Vec<_> = checkpoint
                    .transactions
                    .iter()
                    .map(|tx| tx.effects.clone())
                    .collect();
                let signatures = signatures
                    .map(|signatures| {
                        signatures
                            .into_iter()
                            .map(|signature| (signature, Some(SequenceNumber::from_u64(7))))
                            .collect()
                    })
                    .collect();
                CheckpointContents::new_v2(&effects, signatures)
            }
        };
        checkpoint
    }

    /// The checkpoint as the server sends it for `mask`.
    fn proto_checkpoint(checkpoint: &Checkpoint, mask: FieldMask) -> ProtoCheckpoint {
        ProtoCheckpoint::merge_from(checkpoint, &FieldMaskTree::from(mask))
    }

    #[test]
    fn mask_requests_user_signatures_and_transactions_once() {
        let mask = checkpoint_field_mask();
        assert!(mask.paths.contains(&"contents.bcs.value".to_owned()));
        assert!(
            mask.paths
                .contains(&"transactions.transaction.bcs.value".to_owned())
        );
        for path in &mask.paths {
            assert!(
                !path.starts_with("transactions.signatures"),
                "{path} duplicates the signatures in contents"
            );
            assert_ne!(
                path, "transactions.transaction",
                "{path} duplicates the transaction BCS"
            );
        }
    }

    #[test]
    fn processed_checkpoint_reads_signatures_from_contents() {
        for layout in [ContentsLayout::V1, ContentsLayout::V2] {
            assert_processed_checkpoint_matches(&signed_checkpoint(layout));
        }
    }

    fn assert_processed_checkpoint_matches(checkpoint: &Checkpoint) {
        let proto = proto_checkpoint(checkpoint, checkpoint_field_mask());
        // The structured transactions a server sends when asked for the whole transaction.
        let full_transactions = proto_checkpoint(
            checkpoint,
            FieldMask::from_paths(["transactions.transaction"]),
        )
        .transactions;

        let processed = process_checkpoint(proto.clone()).unwrap();

        assert_eq!(
            processed.contents_bcs.as_ref(),
            bcs::to_bytes(&checkpoint.contents).unwrap()
        );
        assert_eq!(processed.transactions.len(), checkpoint.transactions.len());
        for (i, (processed_tx, native_tx)) in processed
            .transactions
            .iter()
            .zip_eq(&checkpoint.transactions)
            .enumerate()
        {
            let contents = &processed_tx.contents;
            assert!(proto.transactions[i].signatures.is_empty());
            assert_eq!(native_tx.signatures.len(), 2);
            assert_eq!(contents.signatures().unwrap(), native_tx.signatures);
            assert_eq!(contents.data().unwrap(), native_tx.transaction);
            assert_eq!(contents.effects().unwrap(), native_tx.effects);
            let events: Vec<Event> = contents
                .events()
                .unwrap()
                .iter()
                .map(|event| event.as_ref().clone())
                .collect();
            let native_events = native_tx
                .events
                .as_ref()
                .map(|events| events.data.clone())
                .unwrap_or_default();
            assert_eq!(events, native_events);
            assert_eq!(
                contents.proto_transaction().unwrap(),
                full_transactions[i].transaction.clone().unwrap()
            );
            assert_eq!(
                contents.cached_proto_effects(),
                proto.transactions[i].effects.as_ref()
            );
        }
        assert!(
            !checkpoint.transactions[0]
                .events
                .as_ref()
                .unwrap()
                .data
                .is_empty()
        );

        let object_id = TestCheckpointBuilder::derive_object_id(0);
        let created_at = checkpoint.transactions[0].effects.lamport_version();
        let deleted_at = checkpoint.transactions[1].effects.lamport_version();
        assert!(matches!(
            processed.execution_objects.get(&(object_id, created_at)),
            Some(Some(object)) if object.id() == object_id
        ));
        assert!(matches!(
            processed.execution_objects.get(&(object_id, deleted_at)),
            Some(None)
        ));
    }

    /// V1 contents with fewer user-signature lists than transactions, which `CheckpointContents`
    /// constructors reject, so it is built from its BCS layout.
    #[test]
    fn v1_contents_missing_signatures_fail() {
        let checkpoint = signed_checkpoint(ContentsLayout::V1);
        let mut proto = proto_checkpoint(&checkpoint, checkpoint_field_mask());
        let digests: Vec<_> = checkpoint
            .transactions
            .iter()
            .map(|tx| tx.effects.execution_digests())
            .collect();
        let signatures = vec![checkpoint.transactions[0].signatures.clone()];
        // Variant index 0 selects `CheckpointContents::V1`.
        let mut contents_bcs = vec![0u8];
        contents_bcs.extend(bcs::to_bytes(&(digests, signatures)).unwrap());
        proto.contents.as_mut().unwrap().bcs.as_mut().unwrap().value = Some(contents_bcs.into());

        let err = process_checkpoint(proto).err().unwrap();
        assert!(
            err.to_string()
                .contains("contents have no user signatures for transaction 1"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn malformed_contents_fail() {
        let checkpoint = signed_checkpoint(ContentsLayout::V2);
        let mut proto = proto_checkpoint(&checkpoint, checkpoint_field_mask());
        proto.contents.as_mut().unwrap().bcs.as_mut().unwrap().value =
            Some(vec![0xff, 0xff].into());

        let err = process_checkpoint(proto).err().unwrap();
        assert!(
            err.to_string()
                .contains("Failed to deserialize checkpoint contents"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn transaction_count_mismatch_with_contents_fails() {
        let checkpoint = signed_checkpoint(ContentsLayout::V2);
        let mut proto = proto_checkpoint(&checkpoint, checkpoint_field_mask());
        proto.transactions.pop();

        let err = process_checkpoint(proto).err().unwrap();
        assert!(
            err.to_string()
                .contains("contents list 2 transactions, but 1 were received"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn transaction_order_mismatch_with_contents_fails() {
        let checkpoint = signed_checkpoint(ContentsLayout::V2);
        let mut proto = proto_checkpoint(&checkpoint, checkpoint_field_mask());
        proto.transactions.swap(0, 1);

        let err = process_checkpoint(proto).err().unwrap();
        assert!(
            err.to_string().contains(&format!(
                "contents list transaction {}",
                checkpoint.transactions[0].effects.transaction_digest()
            )),
            "unexpected error: {err:#}"
        );
    }
}
