// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use anyhow::Context as _;
use async_graphql::Context;
use async_graphql::Object;
use async_graphql::connection::Connection;
use bytes::Bytes;
use sui_indexer_alt_reader::kv_loader::KvLoader;
use sui_types::crypto::AuthorityStrongQuorumSignInfo;
use sui_types::digests::CheckpointDigest;
use sui_types::message_envelope::Message;
use sui_types::messages_checkpoint::CheckpointCommitment;
use sui_types::messages_checkpoint::CheckpointSummary;

use crate::api::query::Query;
use crate::api::scalars::base64::Base64;
use crate::api::scalars::cursor::ByteCursor;
use crate::api::scalars::cursor::OpaqueCursor;
use crate::api::scalars::date_time::DateTime;
use crate::api::scalars::id::Id;
use crate::api::scalars::uint53::UInt53;
use crate::api::types::available_range::AvailableRangeKey;
use crate::api::types::checkpoint::filter::CheckpointFilter;
use crate::api::types::checkpoint::filter::checkpoint_bounds;
use crate::api::types::checkpoint::filter::cp_by_epoch;
use crate::api::types::checkpoint::filter::cp_unfiltered;
use crate::api::types::epoch::Epoch;
use crate::api::types::gas::GasCostSummary;
use crate::api::types::ledger_cursor::Envelope;
use crate::api::types::ledger_cursor::EnvelopeRef;
use crate::api::types::transaction::CTransaction;
use crate::api::types::transaction::Transaction;
use crate::api::types::transaction::filter::TransactionFilter;
use crate::api::types::transaction::filter::TransactionFilterValidator as TFValidator;
use crate::api::types::validator_aggregated_signature::ValidatorAggregatedSignature;
use crate::error::RpcError;
use crate::error::upcast;
use crate::pagination::Page;
use crate::pagination::PaginationConfig;
use crate::pagination::StreamConnection;
use crate::scope::Scope;
use crate::scope::StreamedCheckpoint;
use crate::task::streaming::ProcessedCheckpoint;
use crate::task::watermark::Watermarks;

pub(crate) mod filter;

#[derive(thiserror::Error, Debug)]
pub(crate) enum Error {
    #[error("Cannot specify both `sequenceNumber` and `digest` on `Query.checkpoint`")]
    BothBoundsSet,
}

pub(crate) struct Checkpoint {
    pub(crate) sequence_number: u64,
    pub(crate) scope: Scope,
    /// Pre-processed data from streaming. When set, checkpoint fields are resolved from
    /// this data instead of fetching from the database.
    pub(crate) streamed_data: Option<Arc<ProcessedCheckpoint>>,
}

/// The `Checkpoint` fields that are resolved from the checkpoint's summary and validator
/// signature.
#[derive(Clone)]
struct CheckpointSummaryFields {
    scope: Scope,
    summary: Option<(CheckpointSummary, AuthorityStrongQuorumSignInfo)>,
    /// When set, transactions are resolved from this streamed data instead of the database.
    streamed_data: Option<Arc<ProcessedCheckpoint>>,
}

/// A decoded checkpoint cursor: the sequence number of the checkpoint it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointToken(u64);

pub type CCheckpoint = OpaqueCursor<CheckpointToken>;

/// Checkpoints contain finalized transactions and are used for node synchronization and global transaction ordering.
#[Object]
impl Checkpoint {
    /// The checkpoint's globally unique identifier, which can be passed to `Query.node` to refetch it.
    pub(crate) async fn id(&self) -> Id {
        Id::Checkpoint(self.sequence_number)
    }

    /// The checkpoint's position in the total order of finalized checkpoints, agreed upon by consensus.
    async fn sequence_number(&self) -> UInt53 {
        self.sequence_number.into()
    }

    /// Query the RPC as if this checkpoint were the latest checkpoint.
    async fn query(&self, ctx: &Context<'_>) -> Option<Result<Query, RpcError>> {
        async {
            let scope = Some(
                self.scope
                    .with_checkpoint_viewed_at(ctx, self.sequence_number)
                    .context("Checkpoint in the future")?,
            );

            Ok(Some(Query { scope }))
        }
        .await
        .transpose()
    }

    // Checkpoint contents can be much larger than the summary, so this field loads them on its
    // own, and the flattened summary fields never fetch them. It is declared before the flattened
    // field because async-graphql tries resolvers in declaration order, and the flattened
    // resolver fetches the summary before it checks whether it owns the requested field.
    /// The Base64 serialized BCS bytes of this checkpoint's contents.
    async fn content_bcs(&self, ctx: &Context<'_>) -> Option<Result<Base64, RpcError>> {
        async {
            if let Some(processed) = &self.streamed_data {
                return Ok(Some(Base64::from(processed.contents_bcs.as_ref())));
            }

            let kv_loader: &KvLoader = ctx.data()?;
            let Some(contents) = kv_loader
                .load_one_checkpoint_contents_bcs(self.sequence_number)
                .await
                .context("Failed to fetch checkpoint contents")?
            else {
                return Ok(None);
            };

            Ok(Some(Base64::from(contents.as_ref())))
        }
        .await
        .transpose()
    }

    #[graphql(flatten)]
    async fn summary_fields(&self, ctx: &Context<'_>) -> Result<CheckpointSummaryFields, RpcError> {
        if let Some(processed) = &self.streamed_data {
            Ok(CheckpointSummaryFields::from_streamed_checkpoint(
                self.scope.clone(),
                processed,
            ))
        } else {
            CheckpointSummaryFields::fetch(ctx, self.scope.clone(), self.sequence_number).await
        }
    }
}

#[Object]
impl CheckpointSummaryFields {
    /// A commitment by the committee at each checkpoint on the artifacts of the checkpoint.
    /// e.g., object checkpoint states
    async fn artifacts_digest(&self) -> Option<Result<String, RpcError>> {
        let (summary, _) = self.summary.as_ref()?;

        for commitment in &summary.checkpoint_commitments {
            if let CheckpointCommitment::CheckpointArtifactsDigest(digest) = commitment {
                return Some(Ok(digest.base58_encode()));
            }
        }

        None
    }

    /// A 32-byte hash that uniquely identifies the checkpoint, encoded in Base58. This is a hash of the checkpoint's summary.
    async fn digest(&self) -> Option<Result<String, RpcError>> {
        let (summary, _) = self.summary.as_ref()?;
        Some(Ok(summary.digest().base58_encode()))
    }

    /// A 32-byte hash that uniquely identifies the checkpoint's content, encoded in Base58.
    async fn content_digest(&self) -> Option<Result<String, RpcError>> {
        let (summary, _) = self.summary.as_ref()?;
        Some(Ok(summary.content_digest.base58_encode()))
    }

    /// The epoch that this checkpoint is part of.
    async fn epoch(&self) -> Option<Epoch> {
        let (summary, _) = self.summary.as_ref()?;
        Some(Epoch::with_id(self.scope.clone(), summary.epoch))
    }

    /// The total number of transactions in the network by the end of this checkpoint.
    async fn network_total_transactions(&self) -> Option<UInt53> {
        let (summary, _) = self.summary.as_ref()?;
        Some(summary.network_total_transactions.into())
    }

    /// The digest of the previous checkpoint's summary.
    async fn previous_checkpoint_digest(&self) -> Option<Result<String, RpcError>> {
        let (summary, _) = self.summary.as_ref()?;
        Some(Ok(summary.previous_digest.as_ref()?.base58_encode()))
    }

    /// The computation cost, storage cost, storage rebate, and non-refundable storage fee accumulated during this epoch, up to and including this checkpoint. These values increase monotonically across checkpoints in the same epoch, and reset on epoch boundaries.
    async fn rolling_gas_summary(&self) -> Option<GasCostSummary> {
        let (summary, _) = self.summary.as_ref()?;
        Some(GasCostSummary::from(
            summary.epoch_rolling_gas_cost_summary.clone(),
        ))
    }

    /// The Base64 serialized BCS bytes of this checkpoint's summary.
    async fn summary_bcs(&self) -> Option<Result<Base64, RpcError>> {
        async {
            let Some((summary, _)) = &self.summary else {
                return Ok(None);
            };
            Ok(Some(Base64::from(
                bcs::to_bytes(summary).context("Failed to serialize checkpoint summary")?,
            )))
        }
        .await
        .transpose()
    }

    /// The timestamp at which the checkpoint is agreed to have happened according to consensus. Transactions that access time in this checkpoint will observe this timestamp.
    async fn timestamp(&self) -> Option<Result<DateTime, RpcError>> {
        async {
            let Some((summary, _)) = &self.summary else {
                return Ok(None);
            };

            Ok(Some(DateTime::from_ms(summary.timestamp_ms as i64)?))
        }
        .await
        .transpose()
    }

    /// The aggregation of signatures from a quorum of validators for the checkpoint proposal.
    async fn validator_signatures(&self) -> Option<Result<ValidatorAggregatedSignature, RpcError>> {
        let (_, authority_info) = self.summary.as_ref()?;
        Some(Ok(ValidatorAggregatedSignature::with_authority_info(
            self.scope.clone(),
            authority_info.clone(),
        )))
    }

    // The transactions in this checkpoint.
    async fn transactions(
        &self,
        ctx: &Context<'_>,
        first: Option<u64>,
        after: Option<CTransaction>,
        last: Option<u64>,
        before: Option<CTransaction>,
        #[graphql(validator(custom = "TFValidator"))] filter: Option<TransactionFilter>,
    ) -> Option<Result<StreamConnection<Transaction>, RpcError>> {
        async {
            let Some((summary, _)) = &self.summary else {
                return Ok(None);
            };

            let pagination: &PaginationConfig = ctx.data()?;
            let limits = pagination.limits("Checkpoint", "transactions");
            let page = Page::from_params(limits, first, after, last, before)?;

            let Some(filter) = filter.unwrap_or_default().intersect(TransactionFilter {
                at_checkpoint: Some(UInt53::from(summary.sequence_number)),
                ..Default::default()
            }) else {
                return Ok(Some(Connection::new(false, false).into()));
            };

            if let Some(streamed) = &self.streamed_data {
                return Ok(Some(Transaction::paginate_preloaded_transactions(
                    self.scope.clone(),
                    summary.sequence_number,
                    &streamed.transactions,
                    &page,
                    filter,
                )?));
            }

            Ok(Some(
                Transaction::paginate(ctx, self.scope.clone(), page, filter)
                    .await
                    .map_err(upcast)?,
            ))
        }
        .await
        .transpose()
    }
}

impl Checkpoint {
    /// Construct a checkpoint by sequence number, according to the scope's checkpoint context. Live
    /// and backfill delivery each resolve their delivered checkpoint when it is the one asked for. A
    /// query resolves any checkpoint at or below its `checkpoint_viewed_at` (defaulting to it). A
    /// scope with no checkpoint context, e.g. execution, returns `None`.
    pub(crate) fn with_sequence_number(scope: Scope, sequence_number: Option<u64>) -> Option<Self> {
        match scope.streamed_checkpoint() {
            // Live: the streamed checkpoint is held in memory (the index may not have reached it yet).
            Some(StreamedCheckpoint::Live(processed)) => {
                (sequence_number == Some(processed.summary.sequence_number)).then(|| Self {
                    sequence_number: processed.summary.sequence_number,
                    scope,
                    streamed_data: Some(processed),
                })
            }

            // Backfill: the delivered checkpoint is indexed; contents load lazily.
            Some(StreamedCheckpoint::Backfill(checkpoint)) => (sequence_number == Some(checkpoint))
                .then_some(Self {
                    sequence_number: checkpoint,
                    scope,
                    streamed_data: None,
                }),

            // Query: bounded by `checkpoint_viewed_at`; execution has none and returns `None`.
            None => {
                let scope_checkpoint = scope.checkpoint_viewed_at()?;
                let sequence_number = sequence_number.unwrap_or(scope_checkpoint);

                (sequence_number <= scope_checkpoint).then_some(Self {
                    scope,
                    sequence_number,
                    streamed_data: None,
                })
            }
        }
    }

    /// Resolve a checkpoint by its digest. Translates the digest to a sequence number via the
    /// configured KV reader, then delegates to `with_sequence_number` so all downstream resolvers
    /// behave the same as the sequence-number path.
    pub(crate) async fn by_digest(
        ctx: &Context<'_>,
        scope: Scope,
        digest: CheckpointDigest,
    ) -> Result<Option<Self>, RpcError> {
        let kv_loader: &KvLoader = ctx.data()?;
        let Some(sequence_number) = kv_loader
            .load_one_checkpoint_seq_by_digest(digest)
            .await
            .context("Failed to look up checkpoint by digest")?
        else {
            return Ok(None);
        };

        Ok(Self::with_sequence_number(scope, Some(sequence_number)))
    }

    /// Paginate through checkpoints with filters applied.
    ///
    /// Returns empty results when no checkpoint is set in scope (e.g. execution scope).
    pub(crate) async fn paginate(
        ctx: &Context<'_>,
        scope: Scope,
        page: Page<CCheckpoint>,
        filter: CheckpointFilter,
    ) -> Result<Connection<String, Checkpoint>, RpcError> {
        let watermarks: &Arc<Watermarks> = ctx.data()?;
        let available_range_key = AvailableRangeKey {
            type_: "Query".to_string(),
            field: Some("checkpoints".to_string()),
            filters: Some(filter.active_filters()),
        };
        let reader_lo = available_range_key.reader_lo(watermarks)?;

        let Some(cp_hi_inclusive) = scope.checkpoint_viewed_at() else {
            // In execution scope, checkpoint pagination returns empty results
            return Ok(Connection::new(false, false));
        };

        let Some(cp_bounds) = checkpoint_bounds(
            filter.after_checkpoint.map(u64::from),
            filter.at_checkpoint.map(u64::from),
            filter.before_checkpoint.map(u64::from),
            reader_lo,
            cp_hi_inclusive,
        ) else {
            return Ok(Connection::new(false, false));
        };

        let results = if let Some(epoch) = filter.at_epoch {
            cp_by_epoch(ctx, &page, &cp_bounds, epoch.into()).await?
        } else {
            cp_unfiltered(&cp_bounds, &page)
        };

        page.paginate_results(
            results,
            |c| CheckpointToken::cursor(*c),
            |c| Ok(Self::with_sequence_number(scope.clone(), Some(c)).unwrap()),
        )
    }
}

impl CheckpointSummaryFields {
    /// Fetch the checkpoint's summary and signature from the store. The resulting value has an
    /// empty `summary` field if the store does not have the checkpoint.
    pub(crate) async fn fetch(
        ctx: &Context<'_>,
        scope: Scope,
        sequence_number: u64,
    ) -> Result<Self, RpcError> {
        let kv_loader: &KvLoader = ctx.data()?;
        let summary = kv_loader
            .load_one_checkpoint_summary(sequence_number)
            .await
            .context("Failed to fetch checkpoint summary")?;

        Ok(Self {
            scope,
            summary,
            streamed_data: None,
        })
    }

    /// Construct from pre-processed streamed checkpoint data.
    fn from_streamed_checkpoint(scope: Scope, processed: &Arc<ProcessedCheckpoint>) -> Self {
        Self {
            scope,
            summary: Some((processed.summary.clone(), processed.signature.clone())),
            streamed_data: Some(Arc::clone(processed)),
        }
    }
}

impl CheckpointToken {
    /// Mint the edge cursor for the checkpoint at the given sequence number.
    pub fn cursor(checkpoint: u64) -> CCheckpoint {
        OpaqueCursor::new(Self(checkpoint))
    }

    /// The checkpoint the cursor names.
    pub(crate) fn sequence_number(&self) -> u64 {
        self.0
    }
}

impl ByteCursor for CheckpointToken {
    fn decode_cursor(bytes: &[u8]) -> anyhow::Result<Self> {
        let Envelope::Checkpoint(checkpoint) = Envelope::decode(bytes)? else {
            anyhow::bail!("Not a checkpoint cursor");
        };

        Ok(Self(checkpoint))
    }

    fn encode_cursor(&self) -> Bytes {
        EnvelopeRef::Checkpoint(self.0).encode()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_graphql::connection::CursorType;
    use fastcrypto::encoding::Base64 as B64;
    use fastcrypto::encoding::Encoding;

    #[test]
    fn primary_cursor_roundtrips() {
        let cursor = CheckpointToken::cursor(42);
        let decoded = CCheckpoint::decode_cursor(&cursor.encode_cursor()).expect("valid cursor");
        assert_eq!(decoded.sequence_number(), 42);
        assert_eq!(decoded, cursor);
    }

    /// A cursor for another type, or in the protobuf format earlier releases issued, must not
    /// decode as a checkpoint cursor.
    #[test]
    fn rejects_other_cursor_types() {
        // kind=ITEM, checkpoints { checkpoint: 7 }.
        let protobuf = [0x28, 0x01, 0x32, 0x02, 0x08, 0x07];
        assert!(CCheckpoint::decode_cursor(&B64::encode(protobuf)).is_err());

        let owned = crate::api::types::transaction::TransactionToken::checkpoint_start(1);
        assert!(CCheckpoint::decode_cursor(&owned.encode_cursor()).is_err());
    }
}
