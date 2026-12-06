// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

mod converters;
mod epoch_cache;
pub mod mmr;
mod stream;

use crate::proof::base::{Proof, ProofContents, ProofTarget, ProofVerifier};
use crate::proof::committee::extract_new_committee_info;
use crate::proof::error::ProofError;
use crate::proof::ocs::{OCSProof, OCSTarget};
use epoch_cache::EpochCache;
use futures::stream::Stream;
use move_core_types::identifier::Identifier;
use std::sync::Arc;
use std::time::Duration;
use sui_rpc::field::{FieldMask, FieldMaskUtil};
use sui_rpc::proto::sui::rpc::v2::ledger_service_client::LedgerServiceClient;
use sui_rpc::proto::sui::rpc::v2::{Event as ProtoEvent, GetCheckpointRequest, GetEpochRequest};
use sui_rpc::proto::sui::rpc::v2alpha::proof_service_client::ProofServiceClient;
use sui_rpc::proto::sui::rpc::v2alpha::{
    GetCheckpointObjectProofResponse, get_checkpoint_object_proof_response,
};
use sui_types::accumulator_root::{EventStreamHead, derive_event_stream_head_object_id};
use sui_types::base_types::SuiAddress;
use sui_types::committee::Committee;
use sui_types::event::Event;
use thiserror::Error;
use tonic::transport::Channel;

/// Limit on the size of a decoded Ledger service response. An end-of-epoch checkpoint's contents
/// carry every user signature in the checkpoint, which can exceed tonic's 4 MiB default.
const MAX_LEDGER_DECODING_MESSAGE_SIZE: usize = 128 * 1024 * 1024;

/// A cryptographically verified event.
///
/// Each `AuthenticatedEvent` can be verified using the EventStreamHead's MMR
/// (Merkle Mountain Range) commitment, ensuring its authenticity and inclusion
/// at the specified checkpoint.
#[derive(Debug, Clone)]
pub struct AuthenticatedEvent {
    /// The underlying Sui event data.
    pub event: Event,
    /// The checkpoint sequence number where this event was included.
    pub checkpoint: u64,
    /// The transaction's zero-based position within its checkpoint.
    pub transaction_offset: u64,
    /// The event index within the transaction.
    pub event_index: u32,
}

impl TryFrom<ProtoEvent> for AuthenticatedEvent {
    type Error = ClientError;

    fn try_from(proto_event: ProtoEvent) -> Result<Self, Self::Error> {
        let contents = proto_event
            .contents
            .ok_or_else(|| ClientError::InternalError("Missing event contents".to_string()))?;

        let event_bytes = contents
            .value
            .ok_or_else(|| ClientError::InternalError("Missing event value".to_string()))?;

        let package_id = proto_event
            .package_id
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing package_id".to_string()))?;
        let package_id = sui_types::base_types::ObjectID::from_hex_literal(package_id)
            .map_err(|e| ClientError::InternalError(format!("Invalid package_id: {}", e)))?;

        let module = proto_event
            .module
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing module".to_string()))?;
        let module = Identifier::new(module.as_str())
            .map_err(|e| ClientError::InternalError(format!("Invalid module: {}", e)))?;

        let sender = proto_event
            .sender
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing sender".to_string()))?;
        let sender = sender
            .parse()
            .map_err(|e| ClientError::InternalError(format!("Invalid sender: {}", e)))?;

        let event_type = proto_event
            .event_type
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing event_type".to_string()))?;
        let type_tag: move_core_types::language_storage::StructTag = event_type
            .parse()
            .map_err(|e| ClientError::InternalError(format!("Invalid event_type: {}", e)))?;

        let event_data = Event {
            package_id,
            transaction_module: module,
            sender,
            type_: type_tag,
            contents: event_bytes.to_vec(),
        };

        // The ledger position now lives on the `Event` message rather than the
        // response frame.
        let checkpoint = proto_event
            .checkpoint
            .ok_or_else(|| ClientError::InternalError("Missing checkpoint".to_string()))?;
        let transaction_offset = proto_event
            .transaction_index
            .ok_or_else(|| ClientError::InternalError("Missing transaction_index".to_string()))?;
        let event_index = proto_event
            .event_index
            .ok_or_else(|| ClientError::InternalError("Missing event_index".to_string()))?;

        Ok(AuthenticatedEvent {
            event: event_data,
            checkpoint,
            transaction_offset,
            event_index,
        })
    }
}

/// Configuration for the authenticated events client.
///
/// Controls streaming behavior (page size, polling) and RPC communication (timeouts).
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub page_size: u32,
    pub poll_interval: Duration,
    pub rpc_timeout: Duration,
}

impl ClientConfig {
    pub fn new(
        page_size: u32,
        poll_interval: Duration,
        rpc_timeout: Duration,
    ) -> Result<Self, String> {
        if page_size == 0 {
            return Err("page_size must be greater than 0".to_string());
        }
        if page_size > 1000 {
            return Err("page_size must not exceed 1000 (server limit)".to_string());
        }
        if poll_interval.is_zero() {
            return Err("poll_interval must be greater than 0".to_string());
        }
        if rpc_timeout.is_zero() {
            return Err("rpc_timeout must be greater than 0".to_string());
        }

        Ok(Self {
            page_size,
            poll_interval,
            rpc_timeout,
        })
    }
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            page_size: 1000,
            poll_interval: Duration::from_secs(1),
            rpc_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("Verification failed: {0}")]
    VerificationError(String),

    #[error("Internal error: {0}")]
    InternalError(String),

    #[error("RPC error: {0}")]
    RpcError(#[from] tonic::Status),

    #[error("Transport error: {0}")]
    TransportError(#[from] tonic::transport::Error),
}

impl From<bcs::Error> for ClientError {
    fn from(e: bcs::Error) -> Self {
        ClientError::InternalError(format!("BCS deserialization failed: {}", e))
    }
}

impl From<ProofError> for ClientError {
    fn from(e: ProofError) -> Self {
        ClientError::VerificationError(e.to_string())
    }
}

impl ClientError {
    /// Whether the event stream stops on this error instead of retrying. The ledger-stream
    /// facade that lists events and settlements retries every code
    /// `is_retriable_grpc_code` accepts before yielding an error, so an `RpcError` from
    /// those listings is always terminal.
    pub(crate) fn is_terminal(&self) -> bool {
        match self {
            ClientError::RpcError(status) => !Self::is_retriable_grpc_code(status.code()),
            ClientError::TransportError(_) => false,
            _ => true,
        }
    }

    fn is_retriable_grpc_code(code: tonic::Code) -> bool {
        matches!(
            code,
            tonic::Code::Unavailable
                | tonic::Code::DeadlineExceeded
                | tonic::Code::ResourceExhausted
                | tonic::Code::Aborted
        )
    }
}

pub struct AuthenticatedEventsClient {
    /// Client for the ledger-stream facade, which lists events and settlement
    /// transactions.
    rpc_client: sui_rpc::Client,
    proof_service: ProofServiceClient<Channel>,
    ledger_service: LedgerServiceClient<Channel>,
    epoch_cache: Arc<tokio::sync::Mutex<EpochCache>>,
    config: ClientConfig,
}

impl AuthenticatedEventsClient {
    pub async fn new(rpc_url: &str, genesis_committee: Committee) -> Result<Self, ClientError> {
        Self::new_with_config(rpc_url, genesis_committee, ClientConfig::default()).await
    }

    pub async fn new_with_config(
        rpc_url: &str,
        genesis_committee: Committee,
        config: ClientConfig,
    ) -> Result<Self, ClientError> {
        let rpc_client = sui_rpc::Client::new(rpc_url)
            .map_err(|e| ClientError::InternalError(format!("Invalid RPC URL: {}", e)))?
            .with_response_headers_timeout(config.rpc_timeout);
        let endpoint = Channel::from_shared(rpc_url.to_string())
            .map_err(|e| ClientError::InternalError(format!("Invalid RPC URL: {}", e)))?
            .connect_timeout(Duration::from_secs(5))
            .timeout(config.rpc_timeout);

        const MAX_RETRIES: u32 = 10;
        let mut last_err = None;
        for _ in 0..MAX_RETRIES {
            match endpoint.connect().await {
                Ok(ch) => {
                    let proof_service = ProofServiceClient::new(ch.clone());
                    let ledger_service = LedgerServiceClient::new(ch)
                        .max_decoding_message_size(MAX_LEDGER_DECODING_MESSAGE_SIZE);
                    let epoch_cache = EpochCache::new(genesis_committee);

                    return Ok(Self {
                        rpc_client,
                        proof_service,
                        ledger_service,
                        epoch_cache: Arc::new(tokio::sync::Mutex::new(epoch_cache)),
                        config,
                    });
                }
                Err(e) => {
                    last_err = Some(e);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
        Err(last_err.unwrap().into())
    }

    fn extract_stream_head_from_object(
        object: &sui_types::object::Object,
    ) -> Result<EventStreamHead, ClientError> {
        match &object.data {
            sui_types::object::Data::Move(move_obj) => {
                let field: sui_types::dynamic_field::Field<
                    sui_types::accumulator_root::AccumulatorKey,
                    EventStreamHead,
                > = move_obj.to_rust().ok_or_else(|| {
                    ClientError::InternalError("Failed to deserialize EventStreamHead".to_string())
                })?;
                Ok(field.value)
            }
            sui_types::object::Data::Package(_) => Err(ClientError::InternalError(
                "Expected Move object, got Package".to_string(),
            )),
        }
    }

    /// Creates a stream of verified events starting from the latest position.
    ///
    /// # Arguments
    ///
    /// * `stream_id` - The address identifying the event stream (typically the package ID)
    ///
    /// # Returns
    ///
    /// A stream of `AuthenticatedEvent`s. Each event has been cryptographically verified against the
    /// EventStreamHead's MMR (Merkle Mountain Range) commitment.
    ///
    /// # Error Handling
    ///
    /// Events are released only once the server reports every event of their checkpoint
    /// delivered and the EventStreamHead at the last released checkpoint verifies.
    ///
    /// The stream automatically handles transient errors by retrying:
    /// - Listing events and settlement transactions retries transient RPC errors (e.g.,
    ///   `Unavailable`, `DeadlineExceeded`, reset streams, a replica that lags the ledger)
    ///   with exponential backoff and resumes where it stopped
    /// - Proof, epoch, and checkpoint reads that fail with a network error (`TransportError`)
    ///   or a temporary RPC error (e.g., `Unavailable`, `DeadlineExceeded`) are retried after
    ///   the poll interval, with unverified events kept buffered
    ///
    /// The stream terminates on terminal errors:
    /// - `VerificationError`: Cryptographic verification failed (malicious or corrupted data)
    /// - `InternalError`: Invalid state or deserialization failures
    /// - `RpcError` from listing events or settlement transactions: an error that is not
    ///   transient (e.g., `InvalidArgument`, `DataLoss`)
    /// - Non-retriable RPC errors from proof, epoch, and checkpoint reads (e.g.,
    ///   `InvalidArgument`, `NotFound`)
    ///
    /// When the stream yields an `Err`, it's a terminal error and no more events will be produced.
    /// The client should stop consuming the stream when an error is received.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use sui_light_client::authenticated_events::AuthenticatedEventsClient;
    /// # use sui_types::base_types::SuiAddress;
    /// # async fn example(client: Arc<AuthenticatedEventsClient>, stream_id: SuiAddress) {
    /// use futures::StreamExt;
    ///
    /// let mut stream = client.clone().stream_events(stream_id).await.unwrap();
    ///
    /// while let Some(result) = stream.next().await {
    ///     match result {
    ///         Ok(event) => {
    ///             println!("Verified event at checkpoint {}", event.checkpoint);
    ///         }
    ///         Err(e) => {
    ///             eprintln!("Terminal error: {:?}", e);
    ///             break;
    ///         }
    ///     }
    /// }
    /// # }
    /// ```
    pub async fn stream_events(
        self: Arc<Self>,
        stream_id: SuiAddress,
    ) -> Result<impl Stream<Item = Result<AuthenticatedEvent, ClientError>>, ClientError> {
        let config = self.config.clone();
        let stream_object_id = derive_event_stream_head_object_id(stream_id)
            .map_err(|e| ClientError::InternalError(e.to_string()))?;

        let result = self
            .fetch_current_stream_head_and_verify(stream_object_id)
            .await?;

        let (verified_head, start_checkpoint) = match result {
            Some((head, checkpoint)) => (Some(head), checkpoint + 1),
            None => (None, 0),
        };

        Ok(stream::create_event_stream_with_head(
            self,
            stream_id,
            stream_object_id,
            start_checkpoint,
            verified_head,
            config,
        ))
    }

    /// Creates a stream of verified events resuming from after a specific checkpoint where
    /// event_stream_head was last modified.
    ///
    /// # Arguments
    ///
    /// * `stream_id` - The address identifying the event stream (typically the package ID)
    /// * `last_verified_checkpoint` - The checkpoint to resume from (exclusive). Must be a checkpoint
    ///   where the EventStreamHead was last modified (had events).
    ///
    /// # Returns
    ///
    /// A stream of `AuthenticatedEvent`s. Each event has been cryptographically verified against the
    /// EventStreamHead's MMR (Merkle Mountain Range) commitment.
    ///
    /// # Setup Errors
    ///
    /// Returns an error during stream creation if:
    /// - The EventStreamHead was not updated at `last_verified_checkpoint` (no events at that checkpoint)
    /// - The checkpoint has been pruned
    /// - Network or RPC communication errors during initial setup
    ///
    /// # Error Handling
    ///
    /// Events are released only once the server reports every event of their checkpoint
    /// delivered and the EventStreamHead at the last released checkpoint verifies.
    ///
    /// Once started, the stream automatically handles transient errors by retrying:
    /// - Listing events and settlement transactions retries transient RPC errors (e.g.,
    ///   `Unavailable`, `DeadlineExceeded`, reset streams, a replica that lags the ledger)
    ///   with exponential backoff and resumes where it stopped
    /// - Proof, epoch, and checkpoint reads that fail with a network error (`TransportError`)
    ///   or a temporary RPC error (e.g., `Unavailable`, `DeadlineExceeded`) are retried after
    ///   the poll interval, with unverified events kept buffered
    ///
    /// The stream terminates on terminal errors:
    /// - `VerificationError`: Cryptographic verification failed (malicious or corrupted data)
    /// - `InternalError`: Invalid state or deserialization failures
    /// - `RpcError` from listing events or settlement transactions: an error that is not
    ///   transient (e.g., `InvalidArgument`, `DataLoss`)
    /// - Non-retriable RPC errors from proof, epoch, and checkpoint reads (e.g.,
    ///   `InvalidArgument`, `NotFound`)
    ///
    /// When the stream yields an `Err`, it's a terminal error and no more events will be produced.
    /// The client should stop consuming the stream when an error is received.
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use std::sync::Arc;
    /// # use sui_light_client::authenticated_events::AuthenticatedEventsClient;
    /// # use sui_types::base_types::SuiAddress;
    /// # async fn example(client: Arc<AuthenticatedEventsClient>, stream_id: SuiAddress) {
    /// use futures::StreamExt;
    ///
    /// let last_checkpoint = 42;
    /// let mut stream = client.clone()
    ///     .stream_events_from_checkpoint(stream_id, last_checkpoint)
    ///     .await
    ///     .unwrap();
    ///
    /// while let Some(result) = stream.next().await {
    ///     match result {
    ///         Ok(event) => {
    ///             println!("Verified event at checkpoint {}", event.checkpoint);
    ///         }
    ///         Err(e) => {
    ///             eprintln!("Terminal error: {:?}", e);
    ///             break;
    ///         }
    ///     }
    /// }
    /// # }
    /// ```
    pub async fn stream_events_from_checkpoint(
        self: Arc<Self>,
        stream_id: SuiAddress,
        last_verified_checkpoint: u64,
    ) -> Result<impl Stream<Item = Result<AuthenticatedEvent, ClientError>>, ClientError> {
        let stream_object_id = derive_event_stream_head_object_id(stream_id)
            .map_err(|e| ClientError::InternalError(e.to_string()))?;

        let (verified_head, start_checkpoint) = if last_verified_checkpoint == 0 {
            (None, 0)
        } else {
            let verified_head = self
                .fetch_and_verify_stream_head(stream_object_id, last_verified_checkpoint)
                .await?;

            (Some(verified_head), last_verified_checkpoint + 1)
        };

        let config = self.config.clone();
        Ok(stream::create_event_stream_with_head(
            self,
            stream_id,
            stream_object_id,
            start_checkpoint,
            verified_head,
            config,
        ))
    }

    async fn get_committee_for_checkpoint(
        &self,
        checkpoint: u64,
    ) -> Result<Committee, ClientError> {
        self.trust_ratchet_to_checkpoint(checkpoint).await?;

        let epoch_cache = self.epoch_cache.lock().await;
        let committee = epoch_cache
            .get_committee_for_checkpoint(checkpoint)
            .expect("Committee must exist after ensure_committee_for_checkpoint succeeded")
            .clone();

        Ok(committee)
    }

    // TODO: Move trust ratcheting to a shared module since it will be useful for all light clients,
    // not just authenticated events.
    async fn trust_ratchet_to_checkpoint(&self, checkpoint: u64) -> Result<(), ClientError> {
        loop {
            let (is_in_completed_epoch, current_epoch, current_committee, current_epoch_start) = {
                let epoch_cache = self.epoch_cache.lock().await;
                let is_in_completed_epoch =
                    checkpoint < epoch_cache.current_epoch_start_checkpoint();
                let current_epoch = epoch_cache.current_epoch();
                let current_epoch_start = epoch_cache.current_epoch_start_checkpoint();
                let current_committee = epoch_cache.current_committee().clone();
                (
                    is_in_completed_epoch,
                    current_epoch,
                    current_committee,
                    current_epoch_start,
                )
            };

            if is_in_completed_epoch {
                return Ok(());
            }

            let result = self
                .fetch_and_verify_next_epoch(current_epoch, &current_committee, checkpoint)
                .await?;

            let Some((end_of_epoch_checkpoint, next_committee)) = result else {
                return Ok(());
            };

            let mut epoch_cache = self.epoch_cache.lock().await;
            if epoch_cache.current_epoch() == current_epoch {
                epoch_cache.apply_ratchet_update(
                    current_epoch_start,
                    end_of_epoch_checkpoint,
                    current_committee,
                    next_committee,
                );
            }
        }
    }

    pub(crate) fn rpc_client(&self) -> &sui_rpc::Client {
        &self.rpc_client
    }

    pub(crate) async fn fetch_and_verify_stream_head(
        &self,
        stream_object_id: sui_types::base_types::ObjectID,
        checkpoint: u64,
    ) -> Result<EventStreamHead, ClientError> {
        let committee = self.get_committee_for_checkpoint(checkpoint).await?;

        let mut proof_client = self.proof_service.clone();

        let request = sui_rpc::proto::sui::rpc::v2alpha::GetCheckpointObjectProofRequest::default()
            .with_object_id(stream_object_id.to_string())
            .with_checkpoint(checkpoint);

        let response = proof_client
            .get_checkpoint_object_proof(request)
            .await
            .map_err(ClientError::RpcError)?
            .into_inner();

        let proof = response
            .proof
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing proof in response".to_string()))?;

        let inclusion_proof = match proof {
            get_checkpoint_object_proof_response::Proof::Inclusion(p) => p,
            get_checkpoint_object_proof_response::Proof::NonInclusion(_) => {
                // The stream head was not modified at this checkpoint, which
                // means no events were emitted on this stream there. Surface
                // this as an internal error so the caller can decide whether
                // to retry at a different checkpoint.
                return Err(ClientError::InternalError(format!(
                    "EventStreamHead was not updated at checkpoint {} (no events were emitted)",
                    checkpoint
                )));
            }
            _ => {
                return Err(ClientError::InternalError(
                    "Unknown proof variant".to_string(),
                ));
            }
        };

        let object_data_bytes = inclusion_proof.object_data.as_ref().ok_or_else(|| {
            ClientError::InternalError(
                "Missing object data on inclusion proof (object was deleted or wrapped)"
                    .to_string(),
            )
        })?;

        let object: sui_types::object::Object = bcs::from_bytes(object_data_bytes)?;
        let stream_head = Self::extract_stream_head_from_object(&object)?;

        self.verify_ocs_inclusion_proof(&committee, &response)?;

        Ok(stream_head)
    }

    async fn fetch_current_stream_head_and_verify(
        &self,
        stream_object_id: sui_types::base_types::ObjectID,
    ) -> Result<Option<(EventStreamHead, u64)>, ClientError> {
        let mut ledger_client = self.ledger_service.clone();

        let mut request = sui_rpc::proto::sui::rpc::v2::GetObjectRequest::default();
        request.object_id = Some(stream_object_id.to_string());
        request.read_mask = Some(FieldMask::from_paths(["bcs"]));

        let response = match ledger_client.get_object(request).await {
            Ok(r) => r.into_inner(),
            Err(status) if status.code() == tonic::Code::NotFound => {
                return Ok(None);
            }
            Err(status) => return Err(ClientError::RpcError(status)),
        };

        let proto_object = response
            .object
            .ok_or_else(|| ClientError::InternalError("Missing object in response".to_string()))?;

        let bcs_data = proto_object
            .bcs
            .ok_or_else(|| ClientError::InternalError("Missing bcs data".to_string()))?;

        let object_data_bytes = bcs_data
            .value
            .ok_or_else(|| ClientError::InternalError("Missing bcs value".to_string()))?;
        let object: sui_types::object::Object = bcs::from_bytes(&object_data_bytes)?;
        let stream_head = Self::extract_stream_head_from_object(&object)?;
        let checkpoint = stream_head.checkpoint_seq;

        let verified_head = self
            .fetch_and_verify_stream_head(stream_object_id, checkpoint)
            .await?;

        Ok(Some((verified_head, checkpoint)))
    }

    async fn fetch_and_verify_next_epoch(
        &self,
        current_epoch: u64,
        current_committee: &Committee,
        to_checkpoint: u64,
    ) -> Result<Option<(u64, Committee)>, ClientError> {
        let mut ledger_client = self.ledger_service.clone();
        let response = ledger_client
            .get_epoch(GetEpochRequest::new(current_epoch))
            .await;

        let end_of_epoch_checkpoint_seq = match response {
            Ok(resp) => {
                let epoch_info =
                    resp.into_inner()
                        .epoch
                        .ok_or(ClientError::InternalError(format!(
                            "Failed to get last checkpoint of epoch {}: Missing epoch info",
                            current_epoch
                        )))?;
                match epoch_info.last_checkpoint {
                    Some(end) => end,
                    None => return Ok(None),
                }
            }
            Err(status) if status.code() == tonic::Code::NotFound => return Ok(None),
            Err(status) => {
                return Err(ClientError::InternalError(format!(
                    "Failed to get last checkpoint of epoch {}: {}",
                    current_epoch, status
                )));
            }
        };

        if to_checkpoint <= end_of_epoch_checkpoint_seq {
            return Ok(None);
        }

        let checkpoint_response = ledger_client
            .get_checkpoint(
                GetCheckpointRequest::by_sequence_number(end_of_epoch_checkpoint_seq)
                    .with_read_mask(FieldMask::from_paths([
                        "summary.bcs",
                        "signature",
                        "contents.bcs",
                    ])),
            )
            .await
            .map_err(|status| {
                ClientError::InternalError(format!(
                    "Failed to fetch checkpoint {}: {}",
                    end_of_epoch_checkpoint_seq, status
                ))
            })?
            .into_inner();

        let proto_checkpoint = checkpoint_response
            .checkpoint
            .ok_or(ClientError::InternalError(
                "Missing checkpoint in response".to_string(),
            ))?;

        let checkpoint: sui_types::full_checkpoint_content::Checkpoint =
            (&proto_checkpoint).try_into().map_err(|e| {
                ClientError::InternalError(format!("Failed to convert checkpoint: {:?}", e))
            })?;

        checkpoint
            .summary
            .verify_with_contents(current_committee, None)
            .map_err(|e| {
                ClientError::VerificationError(format!(
                    "Failed to verify checkpoint {}: {}",
                    end_of_epoch_checkpoint_seq, e
                ))
            })?;

        let next_committee = extract_new_committee_info(&checkpoint.summary).map_err(|e| {
            ClientError::VerificationError(format!(
                "Failed to extract committee from checkpoint {}: {}",
                end_of_epoch_checkpoint_seq, e
            ))
        })?;

        Ok(Some((end_of_epoch_checkpoint_seq, next_committee)))
    }

    fn verify_ocs_inclusion_proof(
        &self,
        committee: &Committee,
        response: &GetCheckpointObjectProofResponse,
    ) -> Result<(), ClientError> {
        let checkpoint_summary_bytes = response
            .checkpoint_summary
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing checkpoint summary".to_string()))?;

        let checkpoint_summary: sui_types::messages_checkpoint::CertifiedCheckpointSummary =
            bcs::from_bytes(checkpoint_summary_bytes)?;

        let proof = response
            .proof
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing proof".to_string()))?;
        let inclusion_proof = match proof {
            get_checkpoint_object_proof_response::Proof::Inclusion(p) => p,
            get_checkpoint_object_proof_response::Proof::NonInclusion(_) => {
                return Err(ClientError::InternalError(
                    "verify_ocs_inclusion_proof called with non-inclusion proof".to_string(),
                ));
            }
            _ => {
                return Err(ClientError::InternalError(
                    "Unknown proof variant".to_string(),
                ));
            }
        };

        let object_ref_proto = inclusion_proof
            .object_ref
            .as_ref()
            .ok_or_else(|| ClientError::InternalError("Missing object_ref".to_string()))?;

        let object_ref = converters::proto_object_ref_to_sui_object_ref(object_ref_proto)?;
        let ocs_inclusion_proof =
            converters::proto_ocs_inclusion_proof_to_light_client_proof(inclusion_proof)?;

        let target = OCSTarget::new_inclusion_target(object_ref);

        let proof = Proof {
            targets: ProofTarget::ObjectCheckpointState(target),
            checkpoint_summary,
            proof_contents: ProofContents::ObjectCheckpointStateProof(OCSProof::Inclusion(
                ocs_inclusion_proof,
            )),
        };

        proof.verify(committee)?;

        Ok(())
    }
}
