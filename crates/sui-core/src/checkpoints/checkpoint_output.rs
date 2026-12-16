// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::authority::StableSyncAuthoritySigner;
use crate::authority::authority_per_epoch_store::AuthorityPerEpochStore;
use crate::consensus_adapter::SubmitToConsensus;
use async_trait::async_trait;
use std::sync::Arc;
use sui_types::base_types::AuthorityName;
use sui_types::error::SuiResult;
use sui_types::message_envelope::Message;
use sui_types::messages_checkpoint::{
    CertifiedCheckpointSummary, CheckpointContents, CheckpointSignatureMessage,
    CheckpointSignatureMessageV3, CheckpointSummary, SignedCheckpointSummary, VerifiedCheckpoint,
};
use sui_types::messages_consensus::ConsensusTransaction;
use tracing::{debug, info, instrument, trace};

use super::{CheckpointMetrics, CheckpointStore};

#[async_trait]
pub trait CheckpointOutput: Sync + Send + 'static {
    async fn checkpoint_created(
        &self,
        summary: &CheckpointSummary,
        contents: &CheckpointContents,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        checkpoint_store: &Arc<CheckpointStore>,
    ) -> SuiResult;
}

#[async_trait]
pub trait CertifiedCheckpointOutput: Sync + Send + 'static {
    async fn certified_checkpoint_created(&self, summary: &CertifiedCheckpointSummary)
    -> SuiResult;
}

pub struct SubmitCheckpointToConsensus<T> {
    sender: T,
    signer: StableSyncAuthoritySigner,
    authority: AuthorityName,
    log_checkpoint_output: LogCheckpointOutput,
}

impl<T> SubmitCheckpointToConsensus<T> {
    pub fn new(
        sender: T,
        signer: StableSyncAuthoritySigner,
        authority: AuthorityName,
        metrics: Arc<CheckpointMetrics>,
    ) -> Self {
        Self {
            sender,
            signer,
            authority,
            log_checkpoint_output: LogCheckpointOutput::new(metrics),
        }
    }
}

pub struct LogCheckpointOutput {
    pub metrics: Arc<CheckpointMetrics>,
}

impl LogCheckpointOutput {
    pub fn new(metrics: Arc<CheckpointMetrics>) -> Self {
        Self { metrics }
    }
}

#[async_trait]
impl<T: SubmitToConsensus> CheckpointOutput for SubmitCheckpointToConsensus<T> {
    #[instrument(level = "debug", skip_all)]
    async fn checkpoint_created(
        &self,
        summary: &CheckpointSummary,
        contents: &CheckpointContents,
        epoch_store: &Arc<AuthorityPerEpochStore>,
        checkpoint_store: &Arc<CheckpointStore>,
    ) -> SuiResult {
        self.log_checkpoint_output
            .checkpoint_created(summary, contents, epoch_store, checkpoint_store)
            .await?;

        let checkpoint_timestamp = summary.timestamp_ms;
        let checkpoint_seq = summary.sequence_number;

        let highest_verified_checkpoint = checkpoint_store
            .get_highest_verified_checkpoint()?
            .map(|x| *x.sequence_number());

        if Some(checkpoint_seq) > highest_verified_checkpoint {
            debug!(
                "Sending checkpoint signature at sequence {checkpoint_seq} to consensus, timestamp {checkpoint_timestamp}",
            );

            let protocol_config = epoch_store.protocol_config();
            assert!(protocol_config.consensus_checkpoint_signature_key_includes_digest());
            let transaction = if protocol_config.checkpoint_signature_v3() {
                ConsensusTransaction::new_checkpoint_signature_message_v3(
                    CheckpointSignatureMessageV3::new(
                        epoch_store.epoch(),
                        summary,
                        &*self.signer,
                        self.authority,
                    ),
                )
            } else {
                let summary = SignedCheckpointSummary::new(
                    epoch_store.epoch(),
                    summary.clone(),
                    &*self.signer,
                    self.authority,
                );
                ConsensusTransaction::new_checkpoint_signature_message_v2(
                    CheckpointSignatureMessage { summary },
                )
            };
            self.sender
                .submit_to_consensus(&[transaction], epoch_store)?;
            self.log_checkpoint_output
                .metrics
                .last_sent_checkpoint_signature
                .set(checkpoint_seq as i64);
        } else {
            debug!(
                "Checkpoint at sequence {checkpoint_seq} is already certified, skipping signature submission to consensus",
            );
            self.log_checkpoint_output
                .metrics
                .last_skipped_checkpoint_signature_submission
                .set(checkpoint_seq as i64);
        }

        Ok(())
    }
}

#[async_trait]
impl CheckpointOutput for LogCheckpointOutput {
    async fn checkpoint_created(
        &self,
        summary: &CheckpointSummary,
        contents: &CheckpointContents,
        _epoch_store: &Arc<AuthorityPerEpochStore>,
        _checkpoint_store: &Arc<CheckpointStore>,
    ) -> SuiResult {
        self.metrics.checkpoint_creation_latency.observe(
            summary
                .timestamp()
                .elapsed()
                .unwrap_or_default()
                .as_secs_f64(),
        );
        self.metrics.checkpoint_creation_latency_ms.observe(
            summary
                .timestamp()
                .elapsed()
                .unwrap_or_default()
                .as_millis() as u64,
        );

        trace!(
            "Including following transactions in checkpoint {}: {:?}",
            summary.sequence_number, contents
        );
        debug!(
            "Creating checkpoint {:?} at epoch {}, sequence {}, previous digest {:?}, transactions count {}, content digest {:?}, end_of_epoch_data {:?}",
            summary.digest(),
            summary.epoch,
            summary.sequence_number,
            summary.previous_digest,
            contents.size(),
            summary.content_digest,
            summary.end_of_epoch_data,
        );

        Ok(())
    }
}

#[async_trait]
impl CertifiedCheckpointOutput for LogCheckpointOutput {
    async fn certified_checkpoint_created(
        &self,
        summary: &CertifiedCheckpointSummary,
    ) -> SuiResult {
        info!(
            "Certified checkpoint with sequence {} and digest {}",
            summary.sequence_number,
            summary.digest()
        );
        Ok(())
    }
}

pub struct SendCheckpointToStateSync {
    handle: sui_network::state_sync::Handle,
}

impl SendCheckpointToStateSync {
    pub fn new(handle: sui_network::state_sync::Handle) -> Self {
        Self { handle }
    }
}

#[async_trait]
impl CertifiedCheckpointOutput for SendCheckpointToStateSync {
    #[instrument(level = "debug", skip_all)]
    async fn certified_checkpoint_created(
        &self,
        summary: &CertifiedCheckpointSummary,
    ) -> SuiResult {
        info!(
            "Certified checkpoint with sequence {} and digest {}",
            summary.sequence_number,
            summary.digest()
        );
        self.handle
            .send_checkpoint(VerifiedCheckpoint::new_unchecked(summary.to_owned()))
            .await;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::test_authority_builder::TestAuthorityBuilder;
    use crate::consensus_adapter::MockSubmitToConsensus;
    use sui_protocol_config::ProtocolConfig;
    use sui_types::base_types::ExecutionDigests;
    use sui_types::gas::GasCostSummary;
    use sui_types::messages_consensus::ConsensusTransactionKind;

    #[tokio::test]
    async fn checkpoint_signature_version_follows_the_protocol_flag() {
        for enabled in [true, false] {
            let mut config = ProtocolConfig::get_for_max_version_UNSAFE();
            config.set_checkpoint_signature_v3_for_testing(enabled);
            let contents =
                CheckpointContents::new_with_digests_only_for_tests([ExecutionDigests::random()]);
            let summary = CheckpointSummary::new(
                &config,
                0,
                1,
                0,
                &contents,
                None,
                GasCostSummary::default(),
                None,
                0,
                Vec::new(),
                Vec::new(),
            );
            let state = TestAuthorityBuilder::new()
                .with_protocol_config(config)
                .build()
                .await;

            let mut sender = MockSubmitToConsensus::new();
            let expected = summary.digest();
            sender
                .expect_submit_to_consensus()
                .once()
                .withf(move |transactions, _| match &transactions[0].kind {
                    ConsensusTransactionKind::CheckpointSignatureV3(message) => {
                        enabled && message.sequence_number == 1 && message.digest == expected
                    }
                    ConsensusTransactionKind::CheckpointSignatureV2(message) => {
                        !enabled && *message.summary.digest() == expected
                    }
                    _ => false,
                })
                .returning(|_, _| Ok(()));
            SubmitCheckpointToConsensus::new(
                sender,
                state.secret.clone(),
                state.name,
                CheckpointMetrics::new_for_tests(),
            )
            .checkpoint_created(
                &summary,
                &contents,
                &state.epoch_store_for_testing(),
                &CheckpointStore::new_for_tests(),
            )
            .await
            .unwrap();
        }
    }
}
