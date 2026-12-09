// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use anyhow::Context;
use async_graphql::dataloader::Loader;
use bytes::Bytes;
use futures::future::try_join_all;
use prost_types::FieldMask;
use sui_rpc::field::FieldMaskUtil;
use sui_rpc::proto::sui::rpc::v2 as proto;
use sui_types::crypto::AuthorityQuorumSignInfo;
use sui_types::messages_checkpoint::CheckpointSummary;

use crate::error::Error;
use crate::ledger_grpc_reader::LedgerGrpcReader;

/// Key for fetching a checkpoint's summary and validator signature by its sequence number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckpointSummaryKey(pub u64);

/// Key for fetching a checkpoint's BCS-serialized contents by its sequence number. Contents are
/// loaded separately from the summary because they grow with the checkpoint's transactions and
/// their signatures, and can be orders of magnitude larger than the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CheckpointContentsKey(pub u64);

#[async_trait::async_trait]
impl Loader<CheckpointSummaryKey> for LedgerGrpcReader {
    type Value = (CheckpointSummary, AuthorityQuorumSignInfo<true>);
    type Error = Error;

    async fn load(
        &self,
        keys: &[CheckpointSummaryKey],
    ) -> Result<HashMap<CheckpointSummaryKey, Self::Value>, Error> {
        let futures = keys.iter().map(|key| async {
            let Some(checkpoint) = self
                .get_checkpoint_fields(key.0, &["summary.bcs", "signature"])
                .await?
            else {
                return Ok(None);
            };

            let summary: CheckpointSummary = checkpoint
                .summary
                .as_ref()
                .and_then(|s| s.bcs.as_ref())
                .context("Missing summary.bcs")?
                .deserialize()
                .context("Failed to deserialize checkpoint summary")?;

            let sdk_signature = sui_sdk_types::ValidatorAggregatedSignature::try_from(
                checkpoint.signature.as_ref().context("Missing signature")?,
            )
            .context("Failed to parse signature")?;

            Ok::<_, Error>(Some((
                *key,
                (summary, AuthorityQuorumSignInfo::from(sdk_signature)),
            )))
        });

        let results: Vec<_> = try_join_all(futures).await?;
        Ok(results.into_iter().flatten().collect())
    }
}

#[async_trait::async_trait]
impl Loader<CheckpointContentsKey> for LedgerGrpcReader {
    /// The `CheckpointContents` BCS bytes exactly as the ledger service returned them. They are
    /// not deserialized, because callers only pass them through.
    type Value = Bytes;
    type Error = Error;

    async fn load(
        &self,
        keys: &[CheckpointContentsKey],
    ) -> Result<HashMap<CheckpointContentsKey, Self::Value>, Error> {
        let futures = keys.iter().map(|key| async {
            let Some(checkpoint) = self.get_checkpoint_fields(key.0, &["contents.bcs"]).await?
            else {
                return Ok(None);
            };

            let contents = checkpoint
                .contents
                .and_then(|c| c.bcs)
                .and_then(|bcs| bcs.value)
                .context("Missing contents.bcs")?;

            Ok::<_, Error>(Some((*key, contents)))
        });

        let results: Vec<_> = try_join_all(futures).await?;
        Ok(results.into_iter().flatten().collect())
    }
}

impl LedgerGrpcReader {
    /// Fetch the fields named by `paths` of the checkpoint at `sequence_number`, or `None` if the
    /// ledger service does not have that checkpoint.
    async fn get_checkpoint_fields(
        &self,
        sequence_number: u64,
        paths: &[&str],
    ) -> Result<Option<proto::Checkpoint>, Error> {
        let request = proto::GetCheckpointRequest::by_sequence_number(sequence_number)
            .with_read_mask(FieldMask::from_paths(paths));

        match self.get_checkpoint(request).await {
            Ok(response) => Ok(Some(response.checkpoint.context("No checkpoint returned")?)),
            Err(status) if status.code() == tonic::Code::NotFound => Ok(None),
            Err(e) => Err(Error::from(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use sui_types::digests::CheckpointContentsDigest;
    use sui_types::gas::GasCostSummary;
    use sui_types::messages_checkpoint::CheckpointContents;

    use super::*;
    use crate::kv_loader::KvLoader;
    use crate::ledger_grpc_reader::test_support::CheckpointRequest;
    use crate::ledger_grpc_reader::test_support::mock_reader;
    use crate::ledger_grpc_reader::test_support::mock_reader_with_floor;
    use crate::monotonic_read::CheckpointFloor;

    fn summary(sequence_number: u64) -> CheckpointSummary {
        CheckpointSummary {
            epoch: 0,
            sequence_number,
            network_total_transactions: 0,
            content_digest: CheckpointContentsDigest::new([0; 32]),
            previous_digest: None,
            epoch_rolling_gas_cost_summary: GasCostSummary::default(),
            timestamp_ms: 0,
            checkpoint_commitments: vec![],
            end_of_epoch_data: None,
            version_specific_data: vec![],
        }
    }

    #[tokio::test]
    async fn summary_load_does_not_request_contents() {
        let (reader, mock, server) = mock_reader().await;
        let summary = summary(7);
        mock.set_checkpoint(summary.clone());

        let loader = KvLoader::new(reader);
        let (loaded, _) = loader
            .load_one_checkpoint_summary(7)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(loaded, summary);
        assert_eq!(
            mock.checkpoint_read_masks(),
            vec![vec!["summary.bcs".to_owned(), "signature".to_owned()]],
        );
        server.abort();
    }

    #[tokio::test]
    async fn contents_load_requests_only_contents() {
        let (reader, mock, server) = mock_reader().await;
        let contents = CheckpointContents::new_with_digests_only_for_tests(vec![]);
        mock.set_checkpoint(summary(7));
        mock.set_checkpoint_contents(contents.clone());

        let loader = KvLoader::new(reader);
        let loaded = loader
            .load_one_checkpoint_contents_bcs(7)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(loaded.as_ref(), bcs::to_bytes(&contents).unwrap());
        assert_eq!(
            mock.checkpoint_read_masks(),
            vec![vec!["contents.bcs".to_owned()]],
        );
        server.abort();
    }

    #[tokio::test]
    async fn missing_checkpoint_loads_as_none() {
        let (reader, _mock, server) = mock_reader().await;

        let loader = KvLoader::new(reader);
        assert!(
            loader
                .load_one_checkpoint_summary(7)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            loader
                .load_one_checkpoint_contents_bcs(7)
                .await
                .unwrap()
                .is_none()
        );
        server.abort();
    }

    /// A response without contents fails only the contents load; the summary still loads.
    #[tokio::test]
    async fn missing_contents_fail_only_the_contents_load() {
        let (reader, mock, server) = mock_reader().await;
        mock.set_checkpoint(summary(7));

        let loader = KvLoader::new(reader);
        assert!(
            loader
                .load_one_checkpoint_summary(7)
                .await
                .unwrap()
                .is_some()
        );
        assert!(loader.load_one_checkpoint_contents_bcs(7).await.is_err());
        server.abort();
    }

    /// The checkpoint watermark is the checkpoint `GetServiceInfo` reports, fetched with that
    /// checkpoint as its floor even when the reader's own floor is lower, so a replica that has
    /// not reached it answers retryably rather than `NotFound`.
    #[tokio::test]
    async fn checkpoint_watermark_asks_for_the_service_info_height_as_its_floor() {
        let floor = CheckpointFloor::default();
        floor.raise(3);
        let (reader, mock, server) = mock_reader_with_floor(Some(floor)).await;
        mock.set_checkpoint(summary(7));

        let watermark = reader.checkpoint_watermark().await.unwrap();
        assert_eq!(watermark.sequence_number, 7);
        assert_eq!(
            mock.checkpoint_requests(),
            [CheckpointRequest {
                sequence_number: Some(7),
                floor: Some(7),
            }]
        );
        server.abort();
    }
}
