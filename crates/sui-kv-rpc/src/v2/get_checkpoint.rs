// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use sui_kvstore::CheckpointData;
use sui_rpc::field::{FieldMask, FieldMaskTree, FieldMaskUtil};
use sui_rpc::proto::sui::rpc::v2::get_checkpoint_request::CheckpointId;
use sui_rpc::proto::sui::rpc::v2::{Checkpoint, GetCheckpointRequest, GetCheckpointResponse};
use sui_rpc_api::{
    CheckpointNotFoundError, ErrorReason, RpcError, proto::google::rpc::bad_request::FieldViolation,
};
use sui_types::digests::CheckpointDigest;

use crate::PackageResolver;
use crate::bigtable_client::BigTableClient;
use crate::clever_error::CleverErrorResolver;
use crate::config::{PipelineStage, ResolvedStageConfig, StagesConfig};
use crate::render;
use crate::resolve;
use crate::served_height::ServedHeight;

pub const READ_MASK_DEFAULT: &str = sui_rpc_api::read_mask_defaults::CHECKPOINT;

/// Serve the checkpoint the request names, or the latest one, up to `served_height`. A checkpoint
/// above it is `NotFound`, as if not yet written: its `checkpoints` row can already exist while the
/// `transactions` and `objects` rows a full read mask joins are still being written.
pub async fn get_checkpoint(
    client: BigTableClient,
    stages: &StagesConfig,
    served_height: ServedHeight,
    request: GetCheckpointRequest,
    resolver: &PackageResolver,
) -> Result<GetCheckpointResponse, RpcError> {
    let read_mask = {
        let read_mask = request
            .read_mask
            .unwrap_or_else(|| FieldMask::from_str(READ_MASK_DEFAULT));
        read_mask.validate::<Checkpoint>().map_err(|path| {
            FieldViolation::new("read_mask")
                .with_description(format!("invalid read_mask path: {path}"))
                .with_reason(ErrorReason::FieldInvalid)
        })?;
        FieldMaskTree::from(read_mask)
    };
    let needs_full = resolve::needs_transactions_or_objects(&read_mask);
    let columns = resolve::checkpoint_columns(&read_mask, needs_full);
    let checkpoint = match request.checkpoint_id {
        Some(CheckpointId::Digest(digest)) => {
            let digest = digest.parse::<CheckpointDigest>().map_err(|e| {
                FieldViolation::new("digest")
                    .with_description(format!("invalid digest: {e}"))
                    .with_reason(ErrorReason::FieldInvalid)
            })?;
            let checkpoint = client
                .get_checkpoint_by_digest_filtered(digest, Some(&columns))
                .await?
                .ok_or(CheckpointNotFoundError::digest(digest.into()))?;
            if checkpoint
                .summary
                .as_ref()
                .is_some_and(|summary| summary.sequence_number > served_height.checkpoint)
            {
                return Err(CheckpointNotFoundError::digest(digest.into()).into());
            }
            checkpoint
        }
        checkpoint_id => {
            let sequence_number = match checkpoint_id {
                Some(CheckpointId::SequenceNumber(sequence_number)) => sequence_number,
                _ => served_height.checkpoint,
            };
            if sequence_number > served_height.checkpoint {
                return Err(CheckpointNotFoundError::sequence_number(sequence_number).into());
            }
            client
                .get_checkpoints_filtered(&[sequence_number], Some(&columns))
                .await?
                .pop()
                .ok_or(CheckpointNotFoundError::sequence_number(sequence_number))?
        }
    };

    let message = if needs_full {
        let transactions_stage = stages.stage(PipelineStage::Transactions);
        let objects_stage = stages.stage(PipelineStage::Objects);
        resolve_full_checkpoint(
            client,
            checkpoint,
            &read_mask,
            transactions_stage,
            objects_stage,
            resolver,
        )
        .await?
    } else if read_mask.contains(Checkpoint::CONTENTS_FIELD) {
        let checkpoint = resolve::resolve_contents_of_checkpoint(
            client,
            stages.stage(PipelineStage::Transactions),
            checkpoint_sequence_number(&checkpoint)?,
            checkpoint,
        )
        .await?;
        render::checkpoint_to_response(checkpoint, &read_mask)?
    } else {
        render::checkpoint_to_response(checkpoint, &read_mask)?
    };
    Ok(GetCheckpointResponse::new(message))
}

/// Heavy path: resolve the checkpoint's transactions and (when requested)
/// objects from BigTable, then render the full proto `Checkpoint`.
async fn resolve_full_checkpoint(
    client: BigTableClient,
    checkpoint: CheckpointData,
    read_mask: &FieldMaskTree,
    transactions_stage: ResolvedStageConfig,
    objects_stage: ResolvedStageConfig,
    resolver: &PackageResolver,
) -> Result<Checkpoint, RpcError> {
    let cp_seq = checkpoint_sequence_number(&checkpoint)?;
    let clever_errors = CleverErrorResolver::new(client.clone(), resolver.clone());

    let (_, cp_data, txs, objects) = resolve::resolve_checkpoint(
        client,
        read_mask,
        transactions_stage,
        objects_stage,
        cp_seq,
        checkpoint,
    )
    .await?;

    render::render_full_checkpoint(cp_data, txs, objects, read_mask, &clever_errors).await
}

fn checkpoint_sequence_number(checkpoint: &CheckpointData) -> Result<u64, RpcError> {
    checkpoint
        .summary
        .as_ref()
        .map(|s| s.sequence_number)
        .ok_or_else(|| RpcError::new(tonic::Code::Internal, "checkpoint summary column missing"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bytes::Bytes;
    use sui_kvstore::tables::{checkpoints_by_digest, transactions};
    use sui_kvstore::testing::{
        ContentsColumns, MockBigtableServer, ReadRowsResponseOrder,
        checkpoints_with_user_signatures, insert_checkpoint_rows, insert_checkpoint_rows_with,
    };
    use sui_types::crypto::{AccountKeyPair, Signature, get_key_pair};
    use sui_types::full_checkpoint_content::Checkpoint as FullCheckpoint;
    use sui_types::messages_checkpoint::CheckpointContents;
    use sui_types::signature::GenericSignature;
    use sui_types::test_checkpoint_data_builder::TestCheckpointBuilder;

    use super::*;
    use crate::bigtable_client::{Metrics, stage};
    use crate::v2::test_utils::empty_package_resolver;

    /// A mock BigTable holding checkpoints 0 and 1, one transaction each, both findable by
    /// digest. Returns the mock, its server task, a client connected to it, and checkpoint 1's
    /// digest.
    async fn two_checkpoint_replica() -> (
        MockBigtableServer,
        tokio::task::JoinHandle<()>,
        sui_kvstore::BigTableClient,
        CheckpointDigest,
    ) {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let client = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".to_string())
            .await
            .expect("connect to mock BigTable");
        let mut builder = TestCheckpointBuilder::new(0)
            .start_transaction(0)
            .create_owned_object(10)
            .finish_transaction();
        let checkpoint_0 = builder.build_checkpoint();
        let checkpoint_1 = builder
            .start_transaction(0)
            .create_owned_object(11)
            .finish_transaction()
            .build_checkpoint();
        for checkpoint in [&checkpoint_0, &checkpoint_1] {
            insert_checkpoint_rows(&mock, checkpoint).await;
            mock.insert_row(
                checkpoints_by_digest::NAME,
                checkpoints_by_digest::encode_key(checkpoint.summary.digest()),
                checkpoints_by_digest::encode(checkpoint.summary.sequence_number),
            )
            .await;
        }
        (mock, server, client, *checkpoint_1.summary.digest())
    }

    #[tokio::test]
    async fn checkpoint_above_served_height_is_not_found() {
        let (_mock, server, client, digest_1) = two_checkpoint_replica().await;
        let client = BigTableClient::new(client, 2, Metrics::for_testing().0, "test");
        let digest_1 = digest_1.to_string();

        let stages = StagesConfig::default();
        let resolver = empty_package_resolver();
        let get = |served_checkpoint: u64, checkpoint_id: Option<CheckpointId>| {
            let mut request = GetCheckpointRequest::default();
            request.checkpoint_id = checkpoint_id;
            request.read_mask = Some(FieldMask::from_paths([
                "sequence_number",
                "transactions.digest",
            ]));
            get_checkpoint(
                client.clone(),
                &stages,
                ServedHeight {
                    checkpoint: served_checkpoint,
                    epoch: 0,
                },
                request,
                &resolver,
            )
        };
        let sequence_number = |response: Result<GetCheckpointResponse, RpcError>| {
            let checkpoint = response
                .expect("served checkpoint is found")
                .checkpoint
                .expect("response carries a checkpoint");
            assert_eq!(checkpoint.transactions.len(), 1);
            checkpoint.sequence_number.expect("sequence_number is set")
        };
        let code = |response: Result<GetCheckpointResponse, RpcError>| {
            tonic::Status::from(response.expect_err("checkpoint above the served height")).code()
        };

        // Checkpoint 1 is written, but above a served height of 0.
        assert_eq!(
            code(get(0, Some(CheckpointId::SequenceNumber(1))).await),
            tonic::Code::NotFound
        );
        assert_eq!(
            code(get(0, Some(CheckpointId::Digest(digest_1.clone()))).await),
            tonic::Code::NotFound
        );
        assert_eq!(sequence_number(get(0, None).await), 0);

        assert_eq!(
            sequence_number(get(1, Some(CheckpointId::SequenceNumber(1))).await),
            1
        );
        assert_eq!(
            sequence_number(get(1, Some(CheckpointId::Digest(digest_1))).await),
            1
        );
        assert_eq!(sequence_number(get(1, None).await), 1);

        server.abort();
    }

    /// GetCheckpoint reads its checkpoint through the request's limited client under one
    /// `checkpoints` permit, so a request with a single permit finishes: a digest reads the
    /// `checkpoints_by_digest` index, then, if indexed, the `checkpoints` row, both under the
    /// same permit. A digest without an index row, or whose index row names a checkpoint without
    /// a row, is `NotFound` by that digest.
    #[tokio::test]
    async fn checkpoint_reads_go_through_the_request_limiter() {
        let (mock, server, kv_client, digest_1) = two_checkpoint_replica().await;
        // Indexed at checkpoint 3, which is within the served height but has no row.
        let dangling_digest = CheckpointDigest::new([7; 32]);
        mock.insert_row(
            checkpoints_by_digest::NAME,
            checkpoints_by_digest::encode_key(&dangling_digest),
            checkpoints_by_digest::encode(3),
        )
        .await;
        let unindexed_digest = CheckpointDigest::new([8; 32]);
        let stages = StagesConfig::default();

        // Each request, the gated `checkpoints` reads it starts, and the sequence number it
        // serves or the digest it is `NotFound` by.
        for (checkpoint_id, expected_reads, expected) in [
            (CheckpointId::SequenceNumber(1), 1, Ok(1)),
            (CheckpointId::Digest(digest_1.to_string()), 1, Ok(1)),
            (
                CheckpointId::Digest(unindexed_digest.to_string()),
                1,
                Err(unindexed_digest),
            ),
            (
                CheckpointId::Digest(dangling_digest.to_string()),
                1,
                Err(dangling_digest),
            ),
        ] {
            let (metrics, _registry) = Metrics::for_testing();
            let client = BigTableClient::new(kv_client.clone(), 1, metrics.clone(), "test");
            let mut request = GetCheckpointRequest::default();
            request.checkpoint_id = Some(checkpoint_id.clone());
            request.read_mask = Some(FieldMask::from_paths(["sequence_number"]));
            let response = tokio::time::timeout(
                Duration::from_secs(30),
                get_checkpoint(
                    client,
                    &stages,
                    ServedHeight {
                        checkpoint: 5,
                        epoch: 0,
                    },
                    request,
                    &empty_package_resolver(),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{checkpoint_id:?}: request did not finish"));

            match expected {
                Ok(sequence_number) => assert_eq!(
                    response
                        .expect("indexed checkpoint is found")
                        .checkpoint
                        .expect("response carries a checkpoint")
                        .sequence_number,
                    Some(sequence_number),
                    "{checkpoint_id:?}"
                ),
                Err(digest) => {
                    let status = tonic::Status::from(response.expect_err("checkpoint is missing"));
                    let expected = tonic::Status::from(RpcError::from(
                        CheckpointNotFoundError::digest(digest.into()),
                    ));
                    assert_eq!(status.code(), tonic::Code::NotFound, "{checkpoint_id:?}");
                    assert_eq!(status.message(), expected.message(), "{checkpoint_id:?}");
                }
            }
            assert_eq!(
                metrics
                    .reads_started
                    .with_label_values(&["test", stage::CHECKPOINTS])
                    .get(),
                expected_reads,
                "{checkpoint_id:?}"
            );
        }

        server.abort();
    }

    /// A mock BigTable holding [`checkpoints_with_user_signatures`], whose `checkpoints` rows
    /// have the contents columns `contents_columns`, and which returns rows in the reverse of
    /// the order a read asks for them. Returns the mock, its server task, a request client
    /// connected to it, and the checkpoints.
    async fn signed_checkpoint_replica(
        contents_columns: ContentsColumns,
    ) -> (
        MockBigtableServer,
        tokio::task::JoinHandle<()>,
        BigTableClient,
        [FullCheckpoint; 2],
    ) {
        let mock = MockBigtableServer::new();
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let kv_client = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .expect("connect to mock BigTable");
        let checkpoints = checkpoints_with_user_signatures();
        for checkpoint in &checkpoints {
            insert_checkpoint_rows_with(&mock, checkpoint, contents_columns).await;
        }
        mock.set_read_rows_response_order(ReadRowsResponseOrder::ReverseRequestOrder)
            .await;
        let client = BigTableClient::new(kv_client, 2, Metrics::for_testing().0, "test");
        (mock, server, client, checkpoints)
    }

    fn served_contents(response: GetCheckpointResponse) -> CheckpointContents {
        response
            .checkpoint
            .and_then(|checkpoint| checkpoint.contents)
            .and_then(|contents| contents.bcs)
            .expect("response carries the contents' BCS")
            .deserialize()
            .expect("contents BCS decodes")
    }

    /// GetCheckpoint serves the contents of checkpoint 0, which has two transactions, rebuilt
    /// from the row's contents column and the signatures in its transactions' rows, which are
    /// read back in reverse order: for a row with only `c`, only `cs`, or both, and with or
    /// without the checkpoint's transactions in the read mask.
    #[tokio::test]
    async fn contents_are_rebuilt_from_transaction_signatures() {
        for row in [
            ContentsColumns::OnlyC,
            ContentsColumns::OnlyCs,
            ContentsColumns::Both,
        ] {
            for paths in [&["contents"][..], &["contents", "transactions.digest"]] {
                let (_mock, server, client, checkpoints) = signed_checkpoint_replica(row).await;
                let mut request = GetCheckpointRequest::default();
                request.checkpoint_id = Some(CheckpointId::SequenceNumber(0));
                request.read_mask = Some(FieldMask::from_paths(paths));
                let response = get_checkpoint(
                    client,
                    &StagesConfig::default(),
                    ServedHeight {
                        checkpoint: 1,
                        epoch: 0,
                    },
                    request,
                    &empty_package_resolver(),
                )
                .await
                .unwrap_or_else(|error| panic!("{row:?}, {paths:?}: {error:?}"));
                assert_eq!(
                    *served_contents(response).digest(),
                    checkpoints[0].summary.content_digest,
                    "{row:?}, {paths:?}"
                );
                server.abort();
            }
        }
    }

    #[tokio::test]
    async fn cached_bad_signatures_repeat_the_reconstruction_error() {
        let mock = MockBigtableServer::new();
        let (addr, _server) = mock.start().await.unwrap();
        let client = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .unwrap()
            .with_read_cache(1 << 20)
            .with_cache_progress(|_| {
                Some(sui_indexer_alt_framework_store_traits::CommitterWatermark {
                    checkpoint_hi_inclusive: 1,
                    ..Default::default()
                })
            });
        let [checkpoint, _] = checkpoints_with_user_signatures();
        insert_checkpoint_rows(&mock, &checkpoint).await;
        let transaction = &checkpoint.transactions[1];
        mock.insert_row(
            transactions::NAME,
            transactions::encode_key(&transaction.transaction.digest()),
            [(
                transactions::col::SIGNATURES,
                Bytes::from(bcs::to_bytes(&checkpoint.transactions[0].signatures).unwrap()),
            )],
        )
        .await;

        let read = async |client: sui_kvstore::BigTableClient| {
            let mut request = GetCheckpointRequest::default();
            request.checkpoint_id = Some(CheckpointId::SequenceNumber(0));
            request.read_mask = Some(FieldMask::from_paths(["contents"]));
            get_checkpoint(
                BigTableClient::new(client.clone(), 2, Metrics::for_testing().0, "test"),
                &StagesConfig::default(),
                ServedHeight {
                    checkpoint: 1,
                    epoch: 0,
                },
                request,
                &empty_package_resolver(),
            )
            .await
        };
        let error = read(client.clone().with_read_cache(0))
            .await
            .expect_err("the signatures belong to another transaction");
        assert_eq!(error.code(), tonic::Code::Internal);
        assert!(error.to_string().contains("rebuilding contents"));
        let first = read(client.clone()).await.unwrap_err();
        assert_eq!(first.code(), error.code());
        assert_eq!(first.to_string(), error.to_string());

        insert_checkpoint_rows(&mock, &checkpoint).await;
        mock.clear_read_rows_calls().await;
        let cached = read(client.clone()).await.unwrap_err();
        assert_eq!(cached.code(), error.code());
        assert_eq!(cached.to_string(), error.to_string());
        assert!(mock.read_rows_calls().await.is_empty());
        let contents = served_contents(read(client.with_read_cache(1 << 20)).await.unwrap());
        assert_eq!(*contents.digest(), checkpoint.summary.content_digest);
    }

    /// Contents come from the transactions' signatures even when the row has `c`, which holds
    /// signatures of its own: a transaction whose row holds another signature than `c` makes
    /// the rebuilt contents disagree with the summary, which is `Internal`.
    #[tokio::test]
    async fn contents_ignore_the_signatures_in_c() {
        let (mock, server, client, checkpoints) =
            signed_checkpoint_replica(ContentsColumns::OnlyC).await;
        let (_, keypair) = get_key_pair::<AccountKeyPair>();
        let other_signatures = vec![GenericSignature::Signature(Signature::new_hashed(
            b"other", &keypair,
        ))];
        mock.insert_row(
            transactions::NAME,
            transactions::encode_key(&checkpoints[0].transactions[1].transaction.digest()),
            [(
                transactions::col::SIGNATURES,
                Bytes::from(bcs::to_bytes(&other_signatures).unwrap()),
            )],
        )
        .await;

        let mut request = GetCheckpointRequest::default();
        request.checkpoint_id = Some(CheckpointId::SequenceNumber(0));
        request.read_mask = Some(FieldMask::from_paths(["contents"]));
        let response = get_checkpoint(
            client,
            &StagesConfig::default(),
            ServedHeight {
                checkpoint: 1,
                epoch: 0,
            },
            request,
            &empty_package_resolver(),
        )
        .await;
        let status = tonic::Status::from(response.expect_err("contents do not rebuild"));
        assert_eq!(status.code(), tonic::Code::Internal);
        server.abort();
    }
}
