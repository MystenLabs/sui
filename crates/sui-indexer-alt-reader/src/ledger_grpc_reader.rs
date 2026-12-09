// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;
use std::hash::Hash;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use anyhow::ensure;
use async_graphql::dataloader::DataLoader;
use async_graphql::dataloader::Loader;
use bytes::Bytes;
use futures::Stream;
use futures::StreamExt;
use futures::future::try_join_all;
use prometheus::Registry;
use prost::Message as _;
use prost_types::FieldMask;
use sui_rpc::Client;
use sui_rpc::client::HeadersInterceptor;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::google::rpc::ErrorInfo;
use sui_rpc::proto::google::rpc::Status as RpcStatus;
use sui_rpc::proto::proto_to_timestamp_ms;
use sui_rpc::proto::sui::rpc::v2 as grpc;
use sui_types::base_types::ObjectID;
use sui_types::base_types::SequenceNumber;
use sui_types::effects::TransactionEffects;
use sui_types::event::Event;
use sui_types::messages_checkpoint::CheckpointSummary;
use sui_types::signature::GenericSignature;
use sui_types::transaction::TransactionData;
use tonic::transport::Uri;
use tower::ServiceBuilder;
use tracing::warn;

use crate::metrics::GrpcMetricsLayer;
use crate::monotonic_read::CheckpointFloor;
use crate::monotonic_read::MonotonicReadLayer;
use crate::monotonic_read::X_SUI_MIN_CHECKPOINT;

/// Default limit on the size of a decoded Ledger service response. It matches the indexing
/// framework's gRPC limit, because one `GetCheckpoint` or `ListCheckpoints` response carries a whole
/// checkpoint, and checkpoints with post-quantum user signatures can exceed 32 MiB.
const DEFAULT_MAX_DECODING_MESSAGE_SIZE: usize = 128 * 1024 * 1024;

#[derive(clap::Args, Debug, Clone)]
pub struct LedgerGrpcArgs {
    /// Timeout for gRPC statements to the ledger service, in milliseconds.
    #[arg(long)]
    pub ledger_grpc_statement_timeout_ms: Option<u64>,

    /// Maximum gRPC decoding message size for Ledger service responses, in bytes.
    #[arg(long, default_value_t = DEFAULT_MAX_DECODING_MESSAGE_SIZE)]
    pub ledger_grpc_max_decoding_message_size: usize,

    /// Number of HTTP/2 connections the reader spreads its requests over.
    #[arg(long, default_value_t = 1)]
    pub ledger_grpc_num_connections: usize,
}

#[derive(Debug, Clone)]
pub struct CheckpointedTransaction {
    pub effects: Box<TransactionEffects>,
    pub events: Option<Vec<Event>>,
    pub transaction_data: Box<TransactionData>,
    pub signatures: Vec<GenericSignature>,
    pub timestamp_ms: Option<u64>,
    pub cp_sequence_number: Option<u64>,
    pub balance_changes: Vec<grpc::BalanceChange>,
}

/// A reader backed by gRPC LedgerService (sui-kv-rpc).
///
/// This connects to archival service that implements the same LedgerService gRPC interface
/// as fullnode, but is backed by Bigtable for serving historical data.
#[derive(Clone)]
pub struct LedgerGrpcReader {
    client: Client,
    timeout: Option<Duration>,
    max_batch_get_transactions: usize,
    max_batch_get_objects: usize,
}

/// A single item from a list stream, with the resume cursor the server emitted alongside it and the
/// ledger position that cursor names.
#[derive(Debug, Clone)]
pub struct PageItem<T> {
    pub payload: T,
    pub cursor: Bytes,
    pub position: grpc::LedgerPosition,
}

/// The resume point of a frame without an item: its opaque cursor and the ledger position it names.
#[derive(Debug, Clone)]
pub struct PageBoundary {
    pub cursor: Bytes,
    pub position: grpc::LedgerPosition,
}

/// Why a list frame without `Watermark.cursor_position` is rejected.
const MISSING_CURSOR_POSITION: &str = "Frame missing watermark.cursor_position: the ledger service \
     predates sui 1.83, or the request's cursor came from one that does";

/// A page drained from a single gRPC list stream.
#[derive(Debug, Clone)]
pub struct StreamPage<T> {
    /// Items that matched the filters, in stream order.
    pub items: Vec<PageItem<T>>,
    first_watermark: Option<PageBoundary>,
    last_watermark: Option<PageBoundary>,
    /// The latest `Watermark.checkpoint` received on this page (see [`Self::covered_checkpoint`]).
    covered_checkpoint: Option<u64>,
    pub end_reason: Option<grpc::QueryEndReason>,
}

#[derive(Debug)]
enum FrameKind<T> {
    Frame {
        payload: Option<T>,
        cursor: Option<Bytes>,
        position: Option<grpc::LedgerPosition>,
        covered_checkpoint: Option<u64>,
        end_reason: Option<grpc::QueryEndReason>,
    },
    /// A frame with none of the known fields set (unknown/future frame kind).
    Unknown,
}

/// Maximum number of transaction digests `LedgerGrpcReader` will put in a single
/// `BatchGetTransactions` call, matching the ledger gRPC/KV-RPC service's own hard cap.
pub const MAX_BATCH_GET_TRANSACTIONS: usize = 200;

/// Maximum number of object keys `LedgerGrpcReader` will put in a single `BatchGetObjects`
/// call, matching the ledger gRPC/KV-RPC service's own hard cap.
pub const MAX_BATCH_GET_OBJECTS: usize = 1000;

/// Implemented by `LedgerGrpcReader` for each key type whose `Loader::load` needs to stay under
/// the ledger service's batch-size limit — `DataLoader`'s own `max_batch_size` is only a dispatch
/// trigger, not a hard cap on how many keys reach a single `Loader::load` call. `load_chunk`
/// supplies the raw, single-chunk fetch and `chunk_size` supplies the limit; `load_chunked`'s
/// default body splits `keys` into chunks, dispatches `load_chunk` concurrently per chunk, and
/// merges the results.
///
/// `pub`, not `pub(crate)`: it's referenced through `LedgerGrpcReader`'s blanket `Loader<K>` impl
/// below (`type Value = <Self as ChunkedLoader<K>>::Value`), and that impl is part of
/// `LedgerGrpcReader`'s public interface since both the type and `Loader` are public.
#[async_trait::async_trait]
pub trait ChunkedLoader<K>
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
{
    type Value: Send + Sync + Clone + 'static;
    type Error: Send + Sync + Clone + 'static;

    fn chunk_size(&self) -> usize;

    async fn load_chunk(&self, keys: &[K]) -> Result<HashMap<K, Self::Value>, Self::Error>;

    async fn load_chunked(&self, keys: &[K]) -> Result<HashMap<K, Self::Value>, Self::Error>
    where
        Self: Sync,
    {
        let limit = self.chunk_size();

        let mut results = HashMap::new();
        for batch in try_join_all(keys.chunks(limit).map(|chunk| self.load_chunk(chunk))).await? {
            results.extend(batch);
        }
        Ok(results)
    }
}

/// Covers every key type `LedgerGrpcReader` implements [`ChunkedLoader`] for. Coherent because
/// `Self` (`LedgerGrpcReader`) is a concrete local type — only `K` is generic — unlike a bare
/// `impl<K, T: ChunkedLoader<K>> Loader<K> for T`, which the orphan rules reject since neither
/// `Loader` (foreign) nor `T` (an uncovered generic) is local.
#[async_trait::async_trait]
impl<K> Loader<K> for LedgerGrpcReader
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
    Self: ChunkedLoader<K>,
{
    type Value = <Self as ChunkedLoader<K>>::Value;
    type Error = <Self as ChunkedLoader<K>>::Error;

    async fn load(&self, keys: &[K]) -> Result<HashMap<K, Self::Value>, Self::Error> {
        self.load_chunked(keys).await
    }
}

impl LedgerGrpcArgs {
    pub fn new(
        statement_timeout_ms: Option<u64>,
        max_decoding_message_size: Option<usize>,
    ) -> Self {
        let defaults = Self::default();
        Self {
            ledger_grpc_statement_timeout_ms: statement_timeout_ms,
            ledger_grpc_max_decoding_message_size: max_decoding_message_size
                .unwrap_or(defaults.ledger_grpc_max_decoding_message_size),
            ledger_grpc_num_connections: defaults.ledger_grpc_num_connections,
        }
    }

    pub fn statement_timeout(&self) -> Option<std::time::Duration> {
        self.ledger_grpc_statement_timeout_ms
            .map(Duration::from_millis)
    }
}

impl CheckpointedTransaction {
    /// Read mask selecting everything needed to construct a `CheckpointedTransaction` from the gRPC
    /// `ExecutedTransaction` proto.
    pub fn read_mask() -> FieldMask {
        FieldMask::from_paths([
            "transaction.bcs",
            "effects.bcs",
            "events.bcs",
            "signatures.bcs",
            "checkpoint",
            "timestamp",
            "balance_changes",
        ])
    }
}

impl LedgerGrpcReader {
    /// With a `min_checkpoint` floor, every request asks the ledger service for a view at least as
    /// new as the floor (see [`crate::monotonic_read`]).
    pub async fn new(
        uri: Uri,
        args: LedgerGrpcArgs,
        prefix: Option<&str>,
        registry: &Registry,
        max_batch_get_transactions: usize,
        max_batch_get_objects: usize,
        min_checkpoint: Option<CheckpointFloor>,
    ) -> anyhow::Result<Self> {
        let timeout = args.statement_timeout();
        let mut client = Client::new(uri)?
            .with_num_connections(args.ledger_grpc_num_connections)
            .with_max_decoding_message_size(args.ledger_grpc_max_decoding_message_size)
            .request_layer(
                ServiceBuilder::new()
                    .layer(GrpcMetricsLayer::new(
                        prefix.unwrap_or("ledger_grpc"),
                        registry,
                    ))
                    .option_layer(min_checkpoint.map(MonotonicReadLayer::new)),
            );

        if let Some(timeout) = timeout {
            client = client.with_response_headers_timeout(timeout);
        }

        Ok(Self {
            client,
            timeout,
            max_batch_get_transactions,
            max_batch_get_objects,
        })
    }

    /// Send `headers` with every request made by this reader clone. The headers replace any that
    /// were set on this clone before.
    pub fn with_headers(mut self, headers: HeadersInterceptor) -> Self {
        self.client = self.client.with_headers(headers);
        self
    }

    pub(crate) fn as_data_loader(&self) -> DataLoader<Self> {
        DataLoader::new(self.clone(), tokio::spawn)
    }

    pub(crate) fn max_batch_get_transactions(&self) -> usize {
        self.max_batch_get_transactions
    }

    pub(crate) fn max_batch_get_objects(&self) -> usize {
        self.max_batch_get_objects
    }

    /// The summary of the highest checkpoint every ledger method can serve: the checkpoint
    /// `GetServiceInfo` reports. kv-rpc serves each method at the watermarks of the pipelines it
    /// reads, so latest `GetCheckpoint` can be ahead of the List methods, and a floor taken from it
    /// would make them refuse every request until their pipelines catch up.
    pub async fn checkpoint_watermark(&self) -> anyhow::Result<CheckpointSummary> {
        let checkpoint_height = self
            .client
            .clone()
            .ledger_client()
            .get_service_info(self.request(grpc::GetServiceInfoRequest::default()))
            .await?
            .into_inner()
            .checkpoint_height
            .context("No checkpoint height returned")?;

        // The two calls can reach different replicas. Asking for `checkpoint_height` as a floor
        // makes a replica that has not reached it hold the request and answer the retryable
        // `Unavailable`, rather than `NotFound`.
        let mut request = self.request(
            grpc::GetCheckpointRequest::by_sequence_number(checkpoint_height)
                .with_read_mask(FieldMask::from_paths(["summary.bcs"])),
        );
        request
            .metadata_mut()
            .insert(X_SUI_MIN_CHECKPOINT, checkpoint_height.into());

        let response = self
            .client
            .clone()
            .ledger_client()
            .get_checkpoint(request)
            .await?
            .into_inner();

        let checkpoint = response.checkpoint.context("No checkpoint returned")?;

        checkpoint
            .summary
            .as_ref()
            .and_then(|s| s.bcs.as_ref())
            .context("Missing summary.bcs")?
            .deserialize()
            .context("Failed to deserialize checkpoint summary")
    }

    /// Resolve a checkpoint digest to its sequence number via the ledger service. Returns `None`
    /// if no checkpoint with that digest is known.
    pub async fn checkpoint_seq_by_digest(
        &self,
        digest: sui_types::digests::CheckpointDigest,
    ) -> anyhow::Result<Option<u64>> {
        use grpc::GetCheckpointRequest;
        use prost_types::FieldMask;
        use sui_rpc::field::FieldMaskUtil;

        let sdk_digest = sui_sdk_types::Digest::new(digest.inner().to_owned());
        let request = GetCheckpointRequest::by_digest(&sdk_digest)
            .with_read_mask(FieldMask::from_paths(["sequence_number"]));

        match self.get_checkpoint(request).await {
            Ok(response) => {
                let checkpoint = response.checkpoint.context("No checkpoint returned")?;
                Ok(checkpoint.sequence_number)
            }
            Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
            Err(e) => Err(anyhow::anyhow!(e)),
        }
    }

    // Public wrapper methods for gRPC calls with metrics instrumentation

    pub async fn get_checkpoint(
        &self,
        request: grpc::GetCheckpointRequest,
    ) -> Result<grpc::GetCheckpointResponse, tonic::Status> {
        self.client
            .clone()
            .ledger_client()
            .get_checkpoint(self.request(request))
            .await
            .map(|r| r.into_inner())
    }

    pub async fn batch_get_transactions(
        &self,
        request: grpc::BatchGetTransactionsRequest,
    ) -> Result<grpc::BatchGetTransactionsResponse, tonic::Status> {
        self.client
            .clone()
            .ledger_client()
            .batch_get_transactions(self.request(request))
            .await
            .map(|r| r.into_inner())
    }

    pub async fn batch_get_objects(
        &self,
        request: grpc::BatchGetObjectsRequest,
    ) -> Result<grpc::BatchGetObjectsResponse, tonic::Status> {
        self.client
            .clone()
            .ledger_client()
            .batch_get_objects(self.request(request))
            .await
            .map(|r| r.into_inner())
    }

    pub async fn get_transaction(
        &self,
        request: grpc::GetTransactionRequest,
    ) -> Result<grpc::GetTransactionResponse, tonic::Status> {
        self.client
            .clone()
            .ledger_client()
            .get_transaction(self.request(request))
            .await
            .map(|r| r.into_inner())
    }

    pub async fn list_transactions(
        &self,
        request: grpc::ListTransactionsRequest,
    ) -> anyhow::Result<StreamPage<grpc::ExecutedTransaction>> {
        let stream = self
            .client
            .clone()
            .ledger_client()
            .list_transactions(self.request(request))
            .await
            .context("ListTransactions stream open failed")?
            .into_inner();

        drain_list_stream("ListTransactions", stream).await
    }

    pub async fn list_events(
        &self,
        request: grpc::ListEventsRequest,
    ) -> anyhow::Result<StreamPage<grpc::Event>> {
        let stream = self
            .client
            .clone()
            .ledger_client()
            .list_events(self.request(request))
            .await
            .context("ListEvents stream open failed")?
            .into_inner();

        drain_list_stream("ListEvents", stream).await
    }

    pub async fn list_checkpoints(
        &self,
        request: grpc::ListCheckpointsRequest,
    ) -> anyhow::Result<StreamPage<grpc::Checkpoint>> {
        let stream = self
            .client
            .clone()
            .ledger_client()
            .list_checkpoints(self.request(request))
            .await
            .context("ListCheckpoints stream open failed")?
            .into_inner();

        drain_list_stream("ListCheckpoints", stream).await
    }

    /// The system packages that existed as of the end of checkpoint `at_checkpoint`, as
    /// `(package ID, version)` pairs ordered by package ID, each at its latest version as of that
    /// checkpoint. Returns `None` if the ledger service no longer serves `at_checkpoint` because
    /// it lies below its earliest available checkpoint (`BELOW_EARLIEST_AVAILABLE`). Any other
    /// failure, including `at_checkpoint` lying above the service's latest checkpoint, is an error.
    pub async fn list_system_packages(
        &self,
        at_checkpoint: u64,
    ) -> anyhow::Result<Option<Vec<(ObjectID, SequenceNumber)>>> {
        let request = grpc::ListSystemPackagesRequest::new(at_checkpoint);
        let response = match self
            .client
            .clone()
            .package_client()
            .list_system_packages(self.request(request))
            .await
        {
            Ok(response) => response.into_inner(),
            Err(status) if has_error_reason(&status, grpc::ErrorReason::BelowEarliestAvailable) => {
                return Ok(None);
            }
            Err(status) => {
                return Err(anyhow::anyhow!(status).context("ListSystemPackages failed"));
            }
        };

        let packages = response
            .system_packages
            .into_iter()
            .map(|package| {
                let id = package
                    .package_id
                    .as_deref()
                    .context("System package missing package_id")?
                    .parse::<ObjectID>()
                    .context("Failed to parse system package ID")?;
                let version = package
                    .version
                    .with_context(|| format!("System package {id} missing version"))?;
                Ok((id, SequenceNumber::from_u64(version)))
            })
            .collect::<anyhow::Result<_>>()?;

        Ok(Some(packages))
    }

    /// Create a gRPC request, optionally with the grpc-timeout header if configured.
    fn request<T>(&self, input: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(input);
        if let Some(timeout) = self.timeout {
            request.set_timeout(timeout);
        }
        request
    }
}

impl TryFrom<&grpc::ExecutedTransaction> for CheckpointedTransaction {
    type Error = anyhow::Error;

    fn try_from(executed: &grpc::ExecutedTransaction) -> anyhow::Result<Self> {
        let full_tx: sui_types::full_checkpoint_content::ExecutedTransaction = executed
            .try_into()
            .context("Failed to convert ExecutedTransaction from proto")?;

        let timestamp_ms = executed
            .timestamp
            .map(proto_to_timestamp_ms)
            .transpose()
            .with_context(|| format!("Failed to parse timestamp {:?}", executed.timestamp))?;

        Ok(Self {
            effects: Box::new(full_tx.effects),
            events: full_tx.events.map(|events| events.data),
            transaction_data: Box::new(full_tx.transaction),
            signatures: full_tx.signatures,
            timestamp_ms,
            cp_sequence_number: executed.checkpoint,
            balance_changes: executed.balance_changes.clone(),
        })
    }
}

impl Default for LedgerGrpcArgs {
    fn default() -> Self {
        Self {
            ledger_grpc_statement_timeout_ms: None,
            ledger_grpc_max_decoding_message_size: DEFAULT_MAX_DECODING_MESSAGE_SIZE,
            ledger_grpc_num_connections: 1,
        }
    }
}

impl<T> StreamPage<T> {
    /// Whether further data may exist in the direction of pagination.
    ///
    /// `false` iff one of:
    /// - `reason ∈ {LedgerTip, CheckpointBound}` — authoritative range terminals.
    /// - `reason = CursorBound` AND no cursor was emitted - the server did not do any scanning and
    ///   short-circuited. Typically implies that the cursors for the request fell outside the
    ///   available range.
    pub fn has_more(&self) -> bool {
        use grpc::QueryEndReason as R;
        match self.end_reason {
            None => true,
            Some(R::Unknown | R::ItemLimit | R::ScanLimit) => true,
            Some(R::LedgerTip | R::CheckpointBound) => false,
            Some(R::CursorBound) => self.last_cursor().is_some(),
            // `QueryEndReason` is non exhaustive — conservatively `true` if a
            // future variant slips past `apply()`'s `unwrap_or(Unknown)`.
            Some(_) => true,
        }
    }

    /// The page's resume cursor: a standalone-watermark cursor emitted after the last item if one
    /// exists, otherwise the last item's own cursor.
    pub fn last_cursor(&self) -> Option<&Bytes> {
        self.last_watermark
            .as_ref()
            .map(|boundary| &boundary.cursor)
            .or_else(|| self.items.last().map(|item| &item.cursor))
    }

    /// The standalone watermark that came before every item, if one did.
    pub fn first_watermark(&self) -> Option<&PageBoundary> {
        self.first_watermark.as_ref()
    }

    /// The standalone watermark that came after the last item, if one did.
    pub fn last_watermark(&self) -> Option<&PageBoundary> {
        self.last_watermark.as_ref()
    }

    /// The server's latest checkpoint coverage claim on this page (`Watermark.checkpoint`), or
    /// `None` if no frame carried one. In the scan's direction, every match within the request's
    /// interval at checkpoints up to and including this one (ascending) or down to and including it
    /// (descending) has been emitted. Claims never regress within a stream but may repeat, so a
    /// frame without a claim leaves the latest one in place.
    pub fn covered_checkpoint(&self) -> Option<u64> {
        self.covered_checkpoint
    }

    /// Construct a page directly for cross-crate tests, bypassing the drain loop. The watermark
    /// fields are private (their invariant is maintained by [`Self::apply`]); this is the only
    /// sanctioned way to set them from outside the crate.
    #[cfg(feature = "testing")]
    pub fn for_test(
        items: Vec<PageItem<T>>,
        first_watermark: Option<PageBoundary>,
        last_watermark: Option<PageBoundary>,
        end_reason: Option<grpc::QueryEndReason>,
    ) -> Self {
        Self {
            items,
            first_watermark,
            last_watermark,
            covered_checkpoint: None,
            end_reason,
        }
    }

    /// Fold one frame into the page.
    ///
    /// Every frame with a cursor must carry `Watermark.cursor_position`.
    ///
    /// Returns `true` when the frame is `QueryEnd`.
    fn apply(&mut self, frame: FrameKind<T>) -> anyhow::Result<bool> {
        let FrameKind::Frame {
            payload,
            cursor,
            position,
            covered_checkpoint,
            end_reason,
        } = frame
        else {
            warn!("ignoring unrecognized frame");
            return Ok(false);
        };
        match payload {
            Some(payload) => {
                let cursor = cursor.expect("TryFrom validated item cursor");
                let position = position.context(MISSING_CURSOR_POSITION)?;
                self.last_watermark = None;
                self.items.push(PageItem {
                    payload,
                    cursor,
                    position,
                });
            }
            None => {
                if let Some(cursor) = cursor {
                    let position = position.context(MISSING_CURSOR_POSITION)?;
                    let boundary = PageBoundary { cursor, position };
                    if self.items.is_empty() && self.first_watermark.is_none() {
                        self.first_watermark = Some(boundary.clone());
                    }
                    self.last_watermark = Some(boundary);
                }
            }
        }
        if covered_checkpoint.is_some() {
            self.covered_checkpoint = covered_checkpoint;
        }
        if let Some(reason) = end_reason {
            // `QueryEnd::reason()` folds an absent or unknown reason into
            // `Unknown`, so `None` here remains unambiguous shorthand for
            // "no End frame received" (i.e. the deadline cut the stream short).
            self.end_reason = Some(reason);
            return Ok(true);
        }
        Ok(false)
    }
}

impl<T> Default for StreamPage<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            first_watermark: None,
            last_watermark: None,
            covered_checkpoint: None,
            end_reason: None,
        }
    }
}

impl TryFrom<grpc::ListTransactionsResponse> for FrameKind<grpc::ExecutedTransaction> {
    type Error = anyhow::Error;

    fn try_from(response: grpc::ListTransactionsResponse) -> anyhow::Result<Self> {
        classify_frame(response.transaction, response.watermark, response.end)
    }
}

impl TryFrom<grpc::ListEventsResponse> for FrameKind<grpc::Event> {
    type Error = anyhow::Error;

    fn try_from(response: grpc::ListEventsResponse) -> anyhow::Result<Self> {
        classify_frame(response.event, response.watermark, response.end)
    }
}

impl TryFrom<grpc::ListCheckpointsResponse> for FrameKind<grpc::Checkpoint> {
    type Error = anyhow::Error;

    fn try_from(response: grpc::ListCheckpointsResponse) -> anyhow::Result<Self> {
        classify_frame(response.checkpoint, response.watermark, response.end)
    }
}

/// Classify a raw list-stream response into a [`FrameKind`], given its payload field. Per-API
/// implementations only select which response field is the payload.
fn classify_frame<T>(
    payload: Option<T>,
    watermark: Option<grpc::Watermark>,
    end: Option<grpc::QueryEnd>,
) -> anyhow::Result<FrameKind<T>> {
    let (cursor, position, covered_checkpoint) = watermark.map_or((None, None, None), |w| {
        (w.cursor, w.cursor_position, w.checkpoint)
    });
    let end_reason = end.map(|e| e.reason());

    if payload.is_none() && cursor.is_none() && end_reason.is_none() {
        return Ok(FrameKind::Unknown);
    }
    if payload.is_some() && cursor.is_none() {
        bail!("Item frame missing watermark.cursor");
    }

    Ok(FrameKind::Frame {
        payload,
        cursor,
        position,
        covered_checkpoint,
        end_reason,
    })
}

/// Whether `status` carries a `google.rpc.ErrorInfo` detail with `reason` in domain
/// `ErrorReason::DOMAIN`. `false` when the status details do not decode as a `google.rpc.Status`.
fn has_error_reason(status: &tonic::Status, reason: grpc::ErrorReason) -> bool {
    let Ok(rpc_status) = RpcStatus::decode(status.details()) else {
        return false;
    };

    rpc_status
        .details
        .iter()
        .filter_map(|detail| detail.to_msg::<ErrorInfo>().ok())
        .any(|info| info.reason == reason.as_str_name() && info.domain == grpc::ErrorReason::DOMAIN)
}

async fn drain_list_stream<R, T, S>(
    rpc_name: &'static str,
    stream: S,
) -> anyhow::Result<StreamPage<T>>
where
    R: TryInto<FrameKind<T>, Error = anyhow::Error>,
    S: Stream<Item = Result<R, tonic::Status>>,
{
    futures::pin_mut!(stream);
    let mut page = StreamPage::default();
    while let Some(result) = stream.next().await {
        match result {
            Ok(response) => {
                let frame = response
                    .try_into()
                    .with_context(|| format!("{rpc_name}: malformed frame"))?;
                // Process and break on receiving `QueryEnd`.
                if page
                    .apply(frame)
                    .with_context(|| format!("{rpc_name}: unusable frame"))?
                {
                    break;
                }
            }
            // `DeadlineExceeded`: server-side `grpc-timeout` header fired. `Cancelled`: client-side
            // channel timeout fired (or upstream cancel). In either case, preserve partial work if
            // any progress was made.
            Err(status)
                if matches!(
                    status.code(),
                    tonic::Code::DeadlineExceeded | tonic::Code::Cancelled
                ) =>
            {
                break;
            }
            // Consider other errors as the request failed, safest to discard partial work.
            Err(status) => {
                bail!(
                    "{rpc_name}: stream error {:?}: {}",
                    status.code(),
                    status.message()
                );
            }
        }
    }

    // Exited via `break` or via `None`. If `has_more()` promises further data, the resume cursor
    // comes from the latest watermark received — on the fused last item, a ScanLimit end frame, or
    // a prior beacon; a bare end frame is only sent when no progress claim exists.
    ensure!(
        !page.has_more() || page.last_cursor().is_some(),
        "{rpc_name}: server reported more results but did not provide resume cursor — cannot continue",
    );

    Ok(page)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use prometheus::Registry;
    use sui_rpc::proto::sui::rpc::v2::BatchGetObjectsRequest;
    use sui_rpc::proto::sui::rpc::v2::BatchGetObjectsResponse;
    use sui_rpc::proto::sui::rpc::v2::BatchGetTransactionsRequest;
    use sui_rpc::proto::sui::rpc::v2::BatchGetTransactionsResponse;
    use sui_rpc::proto::sui::rpc::v2::Bcs;
    use sui_rpc::proto::sui::rpc::v2::Checkpoint;
    use sui_rpc::proto::sui::rpc::v2::CheckpointContents;
    use sui_rpc::proto::sui::rpc::v2::GetCheckpointRequest;
    use sui_rpc::proto::sui::rpc::v2::GetCheckpointResponse;
    use sui_rpc::proto::sui::rpc::v2::GetObjectRequest;
    use sui_rpc::proto::sui::rpc::v2::GetObjectResult;
    use sui_rpc::proto::sui::rpc::v2::GetServiceInfoRequest;
    use sui_rpc::proto::sui::rpc::v2::GetServiceInfoResponse;
    use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerService;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerServiceServer;
    use sui_types::crypto::AggregateAuthoritySignature;
    use sui_types::messages_checkpoint::CheckpointContents as NativeCheckpointContents;
    use sui_types::messages_checkpoint::CheckpointSummary;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::Request;
    use tonic::Response;
    use tonic::Status;

    use super::CheckpointFloor;
    use super::LedgerGrpcArgs;
    use super::LedgerGrpcReader;
    use super::MAX_BATCH_GET_OBJECTS;
    use super::MAX_BATCH_GET_TRANSACTIONS;
    use super::X_SUI_MIN_CHECKPOINT;

    /// Starts a [`MockLedgerServer`] and constructs a [`LedgerGrpcReader`]
    /// pointed at it. Shared by every loader's chunking test.
    pub(crate) async fn mock_reader() -> (LedgerGrpcReader, MockLedgerServer, JoinHandle<()>) {
        mock_reader_with_floor(None).await
    }

    /// [`mock_reader`], with the reader stamping `floor` on its requests when there is one.
    pub(crate) async fn mock_reader_with_floor(
        floor: Option<CheckpointFloor>,
    ) -> (LedgerGrpcReader, MockLedgerServer, JoinHandle<()>) {
        let mock = MockLedgerServer::new();
        let (addr, server) = mock.start().await.expect("start mock ledger service");
        let reader = LedgerGrpcReader::new(
            format!("http://{addr}").parse().unwrap(),
            LedgerGrpcArgs::default(),
            None,
            &Registry::new(),
            MAX_BATCH_GET_TRANSACTIONS,
            MAX_BATCH_GET_OBJECTS,
            floor,
        )
        .await
        .expect("construct LedgerGrpcReader");
        (reader, mock, server)
    }

    /// Asserts that `batches` (the digest lists recorded by
    /// [`MockLedgerServer`] across however many gRPC calls a loader made) is
    /// chunked to `limit`, and that their union reconstructs `expected`
    /// exactly, with none lost or duplicated.
    pub(crate) fn assert_chunked(batches: Vec<Vec<String>>, limit: usize, expected: &[String]) {
        assert_eq!(batches.len(), expected.len().div_ceil(limit));
        assert!(batches.iter().all(|batch| batch.len() <= limit));

        let mut requested: Vec<String> = batches.into_iter().flatten().collect();
        requested.sort();
        let mut expected = expected.to_vec();
        expected.sort();
        assert_eq!(requested, expected);
    }

    /// What a `GetCheckpoint` call asked for: the sequence number, `None` for any other selector,
    /// and its `x-sui-min-checkpoint` floor, if it carried one.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct CheckpointRequest {
        pub(crate) sequence_number: Option<u64>,
        pub(crate) floor: Option<u64>,
    }

    /// A minimal in-process `LedgerService` that records the shape of every
    /// `BatchGetTransactions`/`BatchGetObjects`/`GetCheckpoint` call it receives.
    /// `BatchGetTransactions` responds with an empty result set, `BatchGetObjects` with the
    /// results set by [`Self::set_object_results`], `GetServiceInfo` with the height of the
    /// summary set by [`Self::set_checkpoint`], and `GetCheckpoint` with the fields its read
    /// mask requests out of that summary, the contents set by [`Self::set_checkpoint_contents`],
    /// and a placeholder validator signature. Every other RPC falls back to the generated trait's
    /// default `unimplemented` behavior.
    #[derive(Clone, Default)]
    pub(crate) struct MockLedgerServer {
        transaction_batches: Arc<Mutex<Vec<Vec<String>>>>,
        object_batches: Arc<Mutex<Vec<Vec<GetObjectRequest>>>>,
        object_results: Arc<Mutex<Vec<GetObjectResult>>>,
        checkpoint: Arc<Mutex<Option<CheckpointSummary>>>,
        checkpoint_contents: Arc<Mutex<Option<NativeCheckpointContents>>>,
        checkpoint_read_masks: Arc<Mutex<Vec<Vec<String>>>>,
        checkpoint_requests: Arc<Mutex<Vec<CheckpointRequest>>>,
    }

    impl MockLedgerServer {
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Canned per-object results for the next `BatchGetObjects` calls. When empty (the
        /// default), calls respond with an empty result set.
        pub(crate) fn set_object_results(&self, results: Vec<GetObjectResult>) {
            *self.object_results.lock().unwrap() = results;
        }

        /// The checkpoint summary `GetCheckpoint` responds with, and whose sequence number
        /// `GetServiceInfo` reports. Until set, both fail with `NOT_FOUND`.
        pub(crate) fn set_checkpoint(&self, summary: CheckpointSummary) {
            *self.checkpoint.lock().unwrap() = Some(summary);
        }

        /// The checkpoint contents `GetCheckpoint` responds with when its read mask requests
        /// `contents.bcs`. Until set, responses omit contents.
        pub(crate) fn set_checkpoint_contents(&self, contents: NativeCheckpointContents) {
            *self.checkpoint_contents.lock().unwrap() = Some(contents);
        }

        pub(crate) async fn start(&self) -> anyhow::Result<(SocketAddr, JoinHandle<()>)> {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let mock = self.clone();
            let handle = tokio::spawn(async move {
                let incoming = TcpListenerStream::new(listener);
                tonic::transport::Server::builder()
                    .add_service(LedgerServiceServer::new(mock))
                    .serve_with_incoming(incoming)
                    .await
                    .ok();
            });
            tokio::time::sleep(Duration::from_millis(10)).await;
            Ok((addr, handle))
        }

        pub(crate) fn transaction_batches(&self) -> Vec<Vec<String>> {
            self.transaction_batches.lock().unwrap().clone()
        }

        pub(crate) fn object_batches(&self) -> Vec<Vec<GetObjectRequest>> {
            self.object_batches.lock().unwrap().clone()
        }

        /// The read mask paths of every `GetCheckpoint` call received so far.
        pub(crate) fn checkpoint_read_masks(&self) -> Vec<Vec<String>> {
            self.checkpoint_read_masks.lock().unwrap().clone()
        }

        /// Every `GetCheckpoint` call received so far.
        pub(crate) fn checkpoint_requests(&self) -> Vec<CheckpointRequest> {
            self.checkpoint_requests.lock().unwrap().clone()
        }
    }

    #[tonic::async_trait]
    impl LedgerService for MockLedgerServer {
        async fn batch_get_transactions(
            &self,
            request: Request<BatchGetTransactionsRequest>,
        ) -> Result<Response<BatchGetTransactionsResponse>, Status> {
            self.transaction_batches
                .lock()
                .unwrap()
                .push(request.into_inner().digests);
            Ok(Response::new(BatchGetTransactionsResponse::default()))
        }

        async fn batch_get_objects(
            &self,
            request: Request<BatchGetObjectsRequest>,
        ) -> Result<Response<BatchGetObjectsResponse>, Status> {
            self.object_batches
                .lock()
                .unwrap()
                .push(request.into_inner().requests);
            let mut response = BatchGetObjectsResponse::default();
            response.objects = self.object_results.lock().unwrap().clone();
            Ok(Response::new(response))
        }

        async fn get_service_info(
            &self,
            _request: Request<GetServiceInfoRequest>,
        ) -> Result<Response<GetServiceInfoResponse>, Status> {
            let summary = self
                .checkpoint
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| Status::not_found("no checkpoint set"))?;
            let mut response = GetServiceInfoResponse::default();
            response.checkpoint_height = Some(summary.sequence_number);
            Ok(Response::new(response))
        }

        async fn get_checkpoint(
            &self,
            request: Request<GetCheckpointRequest>,
        ) -> Result<Response<GetCheckpointResponse>, Status> {
            let floor = request
                .metadata()
                .get(X_SUI_MIN_CHECKPOINT)
                .and_then(|floor| floor.to_str().ok()?.parse().ok());
            let request = request.into_inner();
            let sequence_number = match request.checkpoint_id {
                Some(CheckpointId::SequenceNumber(sequence_number)) => Some(sequence_number),
                _ => None,
            };
            self.checkpoint_requests
                .lock()
                .unwrap()
                .push(CheckpointRequest {
                    sequence_number,
                    floor,
                });
            let paths = request.read_mask.map(|mask| mask.paths).unwrap_or_default();
            self.checkpoint_read_masks
                .lock()
                .unwrap()
                .push(paths.clone());

            let summary = self
                .checkpoint
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| Status::not_found("no checkpoint set"))?;

            let mut checkpoint = Checkpoint::default();
            for path in &paths {
                match path.as_str() {
                    "summary.bcs" => {
                        let mut proto_summary =
                            sui_rpc::proto::sui::rpc::v2::CheckpointSummary::default();
                        proto_summary.bcs = Some(Bcs::serialize(&summary).unwrap());
                        checkpoint.summary = Some(proto_summary);
                    }
                    "signature" => {
                        // The default bytes are the G1 infinity point, which parses as an
                        // aggregate signature (all-zero bytes do not).
                        let signature: [u8; 48] = AggregateAuthoritySignature::default()
                            .as_ref()
                            .try_into()
                            .unwrap();
                        let signature = sui_sdk_types::ValidatorAggregatedSignature {
                            epoch: summary.epoch,
                            signature: sui_sdk_types::Bls12381Signature::new(signature),
                            bitmap: sui_sdk_types::Bitmap::default(),
                        };
                        checkpoint.signature = Some(signature.into());
                    }
                    "contents.bcs" => {
                        let contents = self.checkpoint_contents.lock().unwrap().clone();
                        checkpoint.contents = contents.map(|contents| {
                            let mut proto_contents = CheckpointContents::default();
                            proto_contents.bcs = Some(Bcs::serialize(&contents).unwrap());
                            proto_contents
                        });
                    }
                    _ => {}
                }
            }

            let mut response = GetCheckpointResponse::default();
            response.checkpoint = Some(checkpoint);
            Ok(Response::new(response))
        }
    }
}

#[cfg(test)]
mod args_tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        ledger_grpc: LedgerGrpcArgs,
    }

    #[test]
    fn default_max_decoding_message_size_is_128_mib() {
        const EXPECTED: usize = 128 * 1024 * 1024;

        let cli = Cli::parse_from(["test"]);
        assert_eq!(
            cli.ledger_grpc.ledger_grpc_max_decoding_message_size,
            EXPECTED
        );
        assert_eq!(
            LedgerGrpcArgs::default().ledger_grpc_max_decoding_message_size,
            EXPECTED
        );
        assert_eq!(
            LedgerGrpcArgs::new(None, None).ledger_grpc_max_decoding_message_size,
            EXPECTED
        );
    }
}

#[cfg(test)]
mod list_stream_tests {
    use super::*;

    /// The position every cursor-bearing fixture frame carries, unless a test strips it.
    fn position(checkpoint: u64) -> grpc::LedgerPosition {
        grpc::LedgerPosition::default().with_checkpoint(checkpoint)
    }

    /// A watermark at `cursor`, placed at checkpoint 1.
    fn watermark(cursor: &[u8]) -> grpc::Watermark {
        let mut watermark = grpc::Watermark::default();
        watermark.cursor = Some(Bytes::copy_from_slice(cursor));
        watermark.cursor_position = Some(position(1));
        watermark
    }

    /// Well-formed frame with both `transaction` payload and a cursor-bearing watermark.
    fn item_response(cursor: &[u8]) -> grpc::ListTransactionsResponse {
        let mut response = grpc::ListTransactionsResponse::default();
        response.transaction = Some(grpc::ExecutedTransaction::default());
        response.watermark = Some(watermark(cursor));
        response
    }

    fn watermark_response(cursor: &[u8]) -> grpc::ListTransactionsResponse {
        let mut response = grpc::ListTransactionsResponse::default();
        response.watermark = Some(watermark(cursor));
        response
    }

    fn end_response(reason: grpc::QueryEndReason) -> grpc::ListTransactionsResponse {
        let mut end = grpc::QueryEnd::default();
        end.reason = Some(reason as i32);
        let mut response = grpc::ListTransactionsResponse::default();
        response.end = Some(end);
        response
    }

    fn end_response_with_cursor(
        cursor: &[u8],
        reason: grpc::QueryEndReason,
    ) -> grpc::ListTransactionsResponse {
        let mut response = end_response(reason);
        response.watermark = Some(watermark(cursor));
        response
    }

    /// `response` with its watermark claiming coverage through `checkpoint`.
    fn with_covered_checkpoint(
        mut response: grpc::ListTransactionsResponse,
        checkpoint: u64,
    ) -> grpc::ListTransactionsResponse {
        response
            .watermark
            .get_or_insert_with(grpc::Watermark::default)
            .checkpoint = Some(checkpoint);
        response
    }

    /// `response` with its watermark's `cursor_position` removed.
    fn unplaced(mut response: grpc::ListTransactionsResponse) -> grpc::ListTransactionsResponse {
        if let Some(watermark) = response.watermark.as_mut() {
            watermark.cursor_position = None;
        }
        response
    }

    fn frame(r: grpc::ListTransactionsResponse) -> FrameKind<grpc::ExecutedTransaction> {
        r.try_into().expect("test fixture should be well-formed")
    }

    /// Fold `response` into `page`.
    fn apply(
        page: &mut StreamPage<grpc::ExecutedTransaction>,
        response: grpc::ListTransactionsResponse,
    ) -> bool {
        page.apply(frame(response)).expect("frame applies")
    }

    async fn drain_iter(
        responses: Vec<Result<grpc::ListTransactionsResponse, tonic::Status>>,
    ) -> anyhow::Result<StreamPage<grpc::ExecutedTransaction>> {
        drain_list_stream::<_, grpc::ExecutedTransaction, _>(
            "ListTransactions",
            futures::stream::iter(responses),
        )
        .await
    }

    #[test]
    fn drains_items_tracking_latest_cursor_and_end_reason() {
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, item_response(b"c1"));
        apply(&mut page, watermark_response(b"w2"));
        let mut last = item_response(b"c3");
        last.end = end_response(grpc::QueryEndReason::ItemLimit).end;
        apply(&mut page, last);
        assert_eq!(page.items.len(), 2);
        // Per-item cursors are preserved on `PageItem` — that's the whole point of the
        // payload/cursor split. The standalone watermark at `w2` does not produce a `PageItem`.
        assert_eq!(page.items[0].cursor.as_ref(), b"c1".as_ref());
        assert_eq!(page.items[1].cursor.as_ref(), b"c3".as_ref());
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"c3".as_ref()));
        assert_eq!(page.end_reason, Some(grpc::QueryEndReason::ItemLimit));
    }

    #[test]
    fn standalone_watermark_advances_cursor_without_items() {
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, watermark_response(b"w1"));
        apply(
            &mut page,
            end_response_with_cursor(b"w2", grpc::QueryEndReason::LedgerTip),
        );

        assert!(page.items.is_empty());
        assert_eq!(
            page.first_watermark().map(|b| b.cursor.as_ref()),
            Some(b"w1".as_ref())
        );
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"w2".as_ref()));
        assert_eq!(page.end_reason, Some(grpc::QueryEndReason::LedgerTip));
    }

    #[test]
    fn apply_signals_stop_only_on_end_frame() {
        // The bool returned by `apply` is the drain loop's stop signal: `true` means "stop
        // draining," `false` means "keep going." Only frames carrying `end` should signal stop.
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        assert!(!apply(&mut page, item_response(b"c1")));
        assert!(!apply(&mut page, watermark_response(b"w1")));
        // Outer message with none of the known fields set → `FrameKind::Unknown` → continue.
        assert!(!apply(&mut page, grpc::ListTransactionsResponse::default()));
        assert!(apply(
            &mut page,
            end_response(grpc::QueryEndReason::LedgerTip)
        ));

        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        let mut item_end = item_response(b"c2");
        item_end.end = end_response(grpc::QueryEndReason::ItemLimit).end;
        assert!(apply(&mut page, item_end));
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].cursor.as_ref(), b"c2".as_ref());
        assert_eq!(page.end_reason, Some(grpc::QueryEndReason::ItemLimit));
    }

    #[test]
    fn first_watermark_set_to_first_pre_item_watermark() {
        // `first_watermark` is set when a watermark frame is observed before items.
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, watermark_response(b"w1"));
        apply(&mut page, item_response(b"c2"));
        apply(&mut page, watermark_response(b"w3"));
        apply(&mut page, item_response(b"c4"));

        assert_eq!(
            page.first_watermark().map(|b| b.cursor.as_ref()),
            Some(b"w1".as_ref())
        );
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"c4".as_ref()));
    }

    #[test]
    fn first_watermark_not_set_after_items() {
        // `first_watermark` is never set once at least one item exists on the page.
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, item_response(b"c2"));
        apply(&mut page, watermark_response(b"w3"));
        apply(&mut page, item_response(b"c4"));
        apply(&mut page, watermark_response(b"w1"));

        assert!(page.first_watermark.is_none());
    }

    /// Items and page boundaries carry the `cursor_position` of their frames.
    #[test]
    fn frames_carry_their_cursor_position() {
        let placed = |mut response: grpc::ListTransactionsResponse, checkpoint| {
            response
                .watermark
                .as_mut()
                .unwrap()
                .set_cursor_position(position(checkpoint));
            response
        };

        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, placed(watermark_response(b"w1"), 5));
        apply(&mut page, placed(item_response(b"c2"), 6));
        apply(&mut page, placed(watermark_response(b"w3"), 7));
        assert_eq!(page.first_watermark().unwrap().position, position(5));
        assert_eq!(page.items[0].position, position(6));
        assert_eq!(page.last_watermark().unwrap().position, position(7));
    }

    /// A frame with a cursor but no `cursor_position`, item or not, is an error. It comes from a
    /// ledger service that predates `cursor_position`, or echoes past the tip a cursor such a
    /// service minted.
    #[test]
    fn frames_without_a_cursor_position_are_rejected() {
        let frames = [
            unplaced(item_response(b"c1")),
            unplaced(watermark_response(b"w1")),
            unplaced(end_response_with_cursor(
                b"w1",
                grpc::QueryEndReason::ScanLimit,
            )),
            unplaced(end_response_with_cursor(
                b"w1",
                grpc::QueryEndReason::LedgerTip,
            )),
        ];
        for response in frames {
            let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
            let error = page.apply(frame(response)).expect_err("rejected");
            assert!(
                error.to_string().contains("predates sui 1.83"),
                "unexpected error: {error:#}"
            );
        }

        // A bare end frame carries no cursor, so it needs no position.
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        assert!(apply(
            &mut page,
            end_response(grpc::QueryEndReason::LedgerTip)
        ));
    }

    #[test]
    fn trailing_watermark_advances_past_last_item() {
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, item_response(b"c1"));
        apply(&mut page, watermark_response(b"w2"));

        // The trailing watermark's cursor wins over the item's — it represents
        // server progress past the last delivered item.
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"w2".as_ref()));
    }

    #[test]
    fn covered_checkpoint_keeps_the_latest_claim() {
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, item_response(b"c1"));
        assert_eq!(page.covered_checkpoint(), None);

        apply(
            &mut page,
            with_covered_checkpoint(watermark_response(b"w2"), 4),
        );
        assert_eq!(page.covered_checkpoint(), Some(4));
        apply(&mut page, with_covered_checkpoint(item_response(b"c3"), 6));
        assert_eq!(page.covered_checkpoint(), Some(6));

        // Frames without a claim leave the latest one in place.
        apply(&mut page, item_response(b"c4"));
        apply(
            &mut page,
            end_response_with_cursor(b"w5", grpc::QueryEndReason::ScanLimit),
        );
        assert_eq!(page.covered_checkpoint(), Some(6));
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"w5".as_ref()));
    }

    #[test]
    fn has_more_true_when_truncated_or_timed_out() {
        // ITEM_LIMIT and SCAN_LIMIT both signal "we stopped short, resume here".
        for reason in [
            grpc::QueryEndReason::ItemLimit,
            grpc::QueryEndReason::ScanLimit,
        ] {
            let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
            apply(&mut page, end_response(reason));
            assert!(page.has_more(), "expected has_more for {reason:?}");
        }

        // `end_reason == None` covers both the deadline cut-short case (no end frame
        // received) and any unrecognized / future-added variant — defaulting to "may have more"
        // avoids silent truncation.
        let page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        assert!(page.has_more());
    }

    #[test]
    fn has_more_false_on_authoritative_terminals() {
        // `LedgerTip` and `CheckpointBound` are unconditional terminals — no data past tip /
        // outside the client's cp scope. `CursorBound` with no tracked cursor is the
        // short-circuit case (range collapsed at request resolution).
        for reason in [
            grpc::QueryEndReason::CheckpointBound,
            grpc::QueryEndReason::LedgerTip,
            grpc::QueryEndReason::CursorBound,
        ] {
            let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
            apply(&mut page, end_response(reason));
            assert!(!page.has_more(), "expected !has_more for {reason:?}");
        }
    }

    #[test]
    fn has_more_true_on_cursor_bound_with_tracked_cursor() {
        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        let mut response = item_response(b"c1");
        response.end = end_response(grpc::QueryEndReason::CursorBound).end;
        apply(&mut page, response);

        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"c1".as_ref()));
        assert!(
            page.has_more(),
            "CursorBound with tracked cursor should not be terminal"
        );
    }

    #[test]
    fn apply_end_with_unknown_reason_folds_to_unknown() {
        let mut end = grpc::QueryEnd::default();
        end.reason = Some(i32::MAX);
        let mut response = grpc::ListTransactionsResponse::default();
        response.end = Some(end);

        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, response);
        assert_eq!(page.end_reason, Some(grpc::QueryEndReason::Unknown));
    }

    #[test]
    fn apply_unknown_frame_does_not_mutate_page() {
        // Outer message with none of the known fields set classifies to `FrameKind::Unknown`.
        // `apply` should warn but leave items / cursors / end_reason untouched.
        let response = grpc::ListTransactionsResponse::default();

        let mut page: StreamPage<grpc::ExecutedTransaction> = StreamPage::default();
        apply(&mut page, response);
        assert!(page.items.is_empty());
        assert!(page.first_watermark().is_none());
        assert_eq!(page.last_cursor(), None);
        assert_eq!(page.end_reason, None);
    }

    #[test]
    fn try_from_item_without_cursor_errors() {
        // A frame with a `transaction` payload but no watermark cursor violates the
        // resumability contract — the conversion must fail loudly rather than
        // accepting an item that cannot be resumed from.
        let mut response = grpc::ListTransactionsResponse::default();
        response.transaction = Some(grpc::ExecutedTransaction::default());

        let result: anyhow::Result<FrameKind<grpc::ExecutedTransaction>> = response.try_into();
        let err = result.expect_err("missing item cursor should error");
        assert!(
            err.to_string()
                .contains("Item frame missing watermark.cursor"),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn drain_preserves_partial_progress_on_timeout() {
        let page = drain_iter(vec![
            Ok(item_response(b"c1")),
            Ok(item_response(b"c2")),
            Err(tonic::Status::cancelled("client channel timeout")),
        ])
        .await
        .expect("partial progress should be preserved");

        assert_eq!(page.items.len(), 2);
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"c2".as_ref()));
        assert_eq!(page.end_reason, None);
        assert!(page.has_more());
    }

    #[tokio::test]
    async fn drain_errors_on_zero_progress_timeout() {
        drain_iter(vec![Err(tonic::Status::deadline_exceeded("server budget"))])
            .await
            .expect_err("zero-progress timeout should error");
    }

    #[tokio::test]
    async fn drain_errors_on_zero_progress_half_close() {
        drain_iter(vec![])
            .await
            .expect_err("zero-progress half-close should error");
    }

    #[tokio::test]
    async fn drain_propagates_non_timeout_status() {
        // A real upstream failure (not a timeout) — propagate as an error rather than
        // pretending the partial page is usable. Even with one item already collected, the
        // catch-all `Some(Err(status))` arm errors out.
        drain_iter(vec![
            Ok(item_response(b"c1")),
            Err(tonic::Status::internal("upstream blew up")),
        ])
        .await
        .expect_err("non-timeout status should propagate as error");
    }

    #[tokio::test]
    async fn drain_errors_on_malformed_item_frame() {
        // A malformed payload frame (no watermark cursor) reaches `drain_list_stream` via
        // `try_into`, which propagates the error out — partial work is discarded because the
        // cursor state is no longer trustworthy.
        let mut malformed = grpc::ListTransactionsResponse::default();
        malformed.transaction = Some(grpc::ExecutedTransaction::default());

        drain_iter(vec![Ok(item_response(b"c0")), Ok(malformed)])
            .await
            .expect_err("malformed Item frame should error the drain");
    }

    /// A stream from a ledger service that predates `cursor_position` fails the drain.
    #[tokio::test]
    async fn drain_errors_on_frame_without_cursor_position() {
        let error = drain_iter(vec![
            Ok(item_response(b"c0")),
            Ok(unplaced(item_response(b"c1"))),
        ])
        .await
        .expect_err("frame without a position should error the drain");
        assert!(
            format!("{error:#}").contains("predates sui 1.83"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn drain_returns_page_on_half_close_after_progress() {
        // Server emitted one item, then half-closed without an End frame. The page is still
        // valid and resumable from the item's watermark.
        let page = drain_iter(vec![Ok(item_response(b"c1"))])
            .await
            .expect("partial-progress half-close should succeed");

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.last_cursor().map(|c| c.as_ref()), Some(b"c1".as_ref()));
        assert_eq!(page.end_reason, None);
    }
}

#[cfg(test)]
mod list_system_packages_tests {
    use sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageService;
    use sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageServiceServer;
    use sui_types::MOVE_STDLIB_PACKAGE_ID;
    use sui_types::SUI_FRAMEWORK_PACKAGE_ID;
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;

    use super::*;

    type Reply =
        Box<dyn Fn() -> Result<grpc::ListSystemPackagesResponse, tonic::Status> + Send + Sync>;

    /// A `MovePackageService` that answers every `ListSystemPackages` call with `Reply`.
    struct MockPackageServer(Reply);

    #[tonic::async_trait]
    impl MovePackageService for MockPackageServer {
        async fn list_system_packages(
            &self,
            _request: tonic::Request<grpc::ListSystemPackagesRequest>,
        ) -> Result<tonic::Response<grpc::ListSystemPackagesResponse>, tonic::Status> {
            (self.0)().map(tonic::Response::new)
        }
    }

    /// Starts a [`MockPackageServer`] answering with `reply`, and a reader pointed at it.
    async fn reader_replying(
        reply: impl Fn() -> Result<grpc::ListSystemPackagesResponse, tonic::Status>
        + Send
        + Sync
        + 'static,
    ) -> LedgerGrpcReader {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service = MovePackageServiceServer::new(MockPackageServer(Box::new(reply)));
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .ok();
        });

        LedgerGrpcReader::new(
            format!("http://{addr}").parse().unwrap(),
            LedgerGrpcArgs::default(),
            None,
            &Registry::new(),
            MAX_BATCH_GET_TRANSACTIONS,
            MAX_BATCH_GET_OBJECTS,
            None,
        )
        .await
        .unwrap()
    }

    fn package_version(package_id: Option<&str>, version: Option<u64>) -> grpc::PackageVersion {
        let mut package = grpc::PackageVersion::default();
        package.package_id = package_id.map(str::to_owned);
        package.version = version;
        package
    }

    /// An `OUT_OF_RANGE` status whose details carry an `ErrorInfo` with `reason`, encoded the way
    /// the ledger service encodes it.
    fn out_of_range(reason: grpc::ErrorReason) -> tonic::Status {
        let info = ErrorInfo {
            reason: reason.as_str_name().to_owned(),
            domain: grpc::ErrorReason::DOMAIN.to_owned(),
            metadata: Default::default(),
        };
        let details = RpcStatus {
            code: tonic::Code::OutOfRange as i32,
            message: "out of range".to_owned(),
            details: vec![prost_types::Any::from_msg(&info).unwrap()],
        };
        tonic::Status::with_details(
            tonic::Code::OutOfRange,
            "out of range",
            Bytes::from(details.encode_to_vec()),
        )
    }

    #[tokio::test]
    async fn returns_packages_in_server_order() {
        let reader = reader_replying(|| {
            Ok(grpc::ListSystemPackagesResponse::new(vec![
                package_version(Some("0x1"), Some(1)),
                package_version(Some("0x2"), Some(3)),
            ]))
        })
        .await;

        let packages = reader.list_system_packages(5).await.unwrap();
        assert_eq!(
            packages,
            Some(vec![
                (MOVE_STDLIB_PACKAGE_ID, SequenceNumber::from_u64(1)),
                (SUI_FRAMEWORK_PACKAGE_ID, SequenceNumber::from_u64(3)),
            ])
        );
    }

    #[tokio::test]
    async fn below_earliest_available_is_none() {
        let reader =
            reader_replying(|| Err(out_of_range(grpc::ErrorReason::BelowEarliestAvailable))).await;

        assert_eq!(reader.list_system_packages(5).await.unwrap(), None);
    }

    #[tokio::test]
    async fn above_latest_available_is_error() {
        let reader =
            reader_replying(|| Err(out_of_range(grpc::ErrorReason::AboveLatestAvailable))).await;

        assert!(reader.list_system_packages(5).await.is_err());
    }
}
