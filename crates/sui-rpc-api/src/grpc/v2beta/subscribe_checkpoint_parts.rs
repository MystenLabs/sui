// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! `sui.rpc.v2beta.SubscriptionService.SubscribeCheckpointParts`: `SubscribeCheckpoints`, with
//! each checkpoint sent as a stream of parts whose watermarks and resume tokens continue in
//! `ListCheckpointParts` and `GetCheckpointParts`.

use std::time::Instant;

use sui_rpc::proto::sui::rpc::v2beta::SubscribeCheckpointPartsRequest;
use sui_rpc::proto::sui::rpc::v2beta::SubscribeCheckpointPartsResponse;
use sui_rpc::proto::sui::rpc::v2beta::subscription_service_server::SubscriptionService;
use tonic::codegen::BoxStream;

use crate::RpcService;
use crate::grpc::v2::subscription_service::compile_transaction_filter;
use crate::grpc::v2::subscription_service::register_subscription;
use crate::ledger_history::cursor::PartCursor;
use crate::ledger_history::cursor::Position;
use crate::ledger_history::cursor::ResumePoint;
use crate::ledger_history::cursor::ResumeToken;
use crate::ledger_history::query_options::Ordering;
use crate::ledger_history::query_options::QueryOptions;
use crate::ledger_history::watermark::boundary_watermark;
use crate::ledger_history::watermark::merge_covered_checkpoint_bound;
use crate::metrics::SubscriptionFrameKind;
use crate::subscription::SubscriptionKind;
use crate::subscription::SubscriptionSpec;
use crate::subscription::SubscriptionUpdate;

use super::checkpoint_parts::CheckpointData;
use super::checkpoint_parts::PartProgress;
use super::checkpoint_parts::TransactionSource;
use super::checkpoint_parts::part_resume_token;
use super::checkpoint_parts::part_watermark;
use super::checkpoint_parts::render_part;
use super::checkpoint_parts::validate_parts_read_mask;

#[tonic::async_trait]
impl SubscriptionService for RpcService {
    async fn subscribe_checkpoint_parts(
        &self,
        request: tonic::Request<SubscribeCheckpointPartsRequest>,
    ) -> Result<tonic::Response<BoxStream<SubscribeCheckpointPartsResponse>>, tonic::Status> {
        let request = request.into_inner();
        let mask = validate_parts_read_mask(request.read_mask)?;
        let query = compile_transaction_filter(self, request.filter.as_ref())?;
        let (mut receiver, stream_metrics) = register_subscription(
            self,
            SubscriptionSpec {
                kind: SubscriptionKind::Checkpoints,
                query,
            },
        )
        .await?;

        let service = self.clone();
        let options = QueryOptions::subscription();
        let response = Box::pin(async_stream::stream! {
            let mut covered_checkpoint_bound: Option<u64> = None;
            while let Some(update) = receiver.recv().await {
                match update {
                    SubscriptionUpdate::Matched(matched) => {
                        // Parts render one at a time from the checkpoint in memory, so the stream
                        // holds one rendered part at a time.
                        let checkpoint = &matched.checkpoint;
                        let sequence_number = checkpoint.summary().sequence_number;
                        let data = CheckpointData {
                            summary: checkpoint.summary(),
                            signature: checkpoint.signature(),
                            contents: checkpoint.contents(),
                        };
                        let mut transactions = TransactionSource::Loaded {
                            transactions: checkpoint.transactions(),
                            object_set: checkpoint.object_set(),
                        };
                        let mut progress = PartProgress::new(&service, PartCursor::START);
                        loop {
                            let rendered = match render_part(
                                &service,
                                &mask,
                                &data,
                                &mut transactions,
                                &mut progress,
                                // The checkpoint is in memory, so its parts read nothing from
                                // the store.
                                usize::MAX,
                            ) {
                                Ok(rendered) => rendered,
                                Err(error) => {
                                    yield Err(tonic::Status::from(error));
                                    return;
                                }
                            };
                            let is_last = rendered.is_last();
                            let (watermark, covered) = part_watermark(
                                &options,
                                sequence_number,
                                is_last,
                                covered_checkpoint_bound,
                            );
                            covered_checkpoint_bound = covered;
                            let mut response = SubscribeCheckpointPartsResponse::default();
                            response.resume_token = Some(
                                part_resume_token(Ordering::Ascending, sequence_number, rendered.next)
                                    .encode(),
                            );
                            response.watermark = Some(watermark);
                            response.part = Some(rendered.part);
                            stream_metrics.observe_frame(&response, SubscriptionFrameKind::Payload);
                            let yielded_at = Instant::now();
                            yield Ok(response);
                            stream_metrics.observe_yield_wait(yielded_at.elapsed());
                            if is_last {
                                break;
                            }
                        }
                    }
                    SubscriptionUpdate::WatermarkTick { checkpoint, .. } => {
                        covered_checkpoint_bound = merge_covered_checkpoint_bound(
                            covered_checkpoint_bound,
                            checkpoint,
                            &options,
                        );
                        // The stream resumes at the start of the checkpoint after the tick's.
                        let next = checkpoint.saturating_add(1);
                        let mut response = SubscribeCheckpointPartsResponse::default();
                        response.watermark = Some(boundary_watermark(
                            Position::Checkpoints { checkpoint: next },
                            covered_checkpoint_bound,
                        ));
                        response.resume_token = Some(
                            ResumeToken {
                                ordering: Ordering::Ascending,
                                point: ResumePoint::Start { checkpoint: next },
                            }
                            .encode(),
                        );
                        stream_metrics.observe_frame(&response, SubscriptionFrameKind::Watermark);
                        let yielded_at = Instant::now();
                        yield Ok(response);
                        stream_metrics.observe_yield_wait(yielded_at.elapsed());
                    }
                }
            }
        });

        Ok(tonic::Response::new(response))
    }
}
