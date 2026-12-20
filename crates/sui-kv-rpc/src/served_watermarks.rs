// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The watermarks of the pipelines a replica serves, and the height each request is served at.
//!
//! Each kvstore pipeline writes its own table, at its own pace, and its watermark promises that
//! every row it writes up to that checkpoint is written. A request is served at the lowest
//! watermark among the pipelines its method reads (see [`crate::method_pipelines`]), so a method
//! does not wait for tables it never reads. `GetServiceInfo` reads every served pipeline, so it
//! reports the lowest watermark of them all.

use mysten_common::ZipDebugEqIteratorExt;
use strum::VariantArray;
use sui_indexer_alt_framework_store_traits::CommitterWatermark;
use sui_kvstore::BigTableClient;
use sui_kvstore::BitmapSchema;
use sui_kvstore::CHECKPOINTS_BY_DIGEST_PIPELINE;
use sui_kvstore::CHECKPOINTS_PIPELINE;
use sui_kvstore::EPOCH_END_PIPELINE;
use sui_kvstore::EPOCH_START_PIPELINE;
use sui_kvstore::OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE;
use sui_kvstore::OBJECTS_PIPELINE;
use sui_kvstore::OBJECTS_V2_PIPELINE;
use sui_kvstore::PACKAGES_BY_CHECKPOINT_PIPELINE;
use sui_kvstore::PACKAGES_BY_ID_PIPELINE;
use sui_kvstore::PACKAGES_PIPELINE;
use sui_kvstore::PROTOCOL_CONFIGS_V2_PIPELINE;
use sui_kvstore::SYSTEM_PACKAGES_PIPELINE;
use sui_kvstore::TRANSACTIONS_PIPELINE;
use sui_kvstore::TX_SEQ_DIGEST_PIPELINE;

use crate::AlphaFeatures;

/// A kvstore pipeline kv-rpc reads, named after the table it writes. `TransactionBitmap` and
/// `EventBitmap` stand for the pipelines of the configured [`BitmapSchema`], and `Objects` for the
/// pipeline of the objects table the replica reads: `kvstore_objects_v2` with
/// [`AlphaFeatures::objects_v2`], else `kvstore_objects`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::VariantArray)]
pub(crate) enum Pipeline {
    Checkpoints,
    CheckpointsByDigest,
    Transactions,
    Objects,
    ObjectVersionsByCheckpoint,
    EpochStart,
    EpochEnd,
    Packages,
    PackagesById,
    PackagesByCheckpoint,
    SystemPackages,
    TxSeqDigest,
    TransactionBitmap,
    EventBitmap,
    ProtocolConfigsV2,
}

impl Pipeline {
    /// Every pipeline kv-rpc can read.
    pub(crate) const ALL: &[Pipeline] = <Self as VariantArray>::VARIANTS;

    /// The pipeline's name on a replica that reads the bitmap tables of `bitmap_schema` and
    /// serves `alpha_features`, or `None` if that replica does not serve it. A replica serves an
    /// alpha pipeline only with the feature that reads it enabled.
    fn served_name(
        self,
        bitmap_schema: BitmapSchema,
        alpha_features: AlphaFeatures,
    ) -> Option<&'static str> {
        let [transaction_bitmap, event_bitmap] = sui_kvstore::bitmap_index_pipelines(bitmap_schema);
        let AlphaFeatures {
            protocol_configs_v2,
            objects_v2,
        } = alpha_features;
        let (name, served) = match self {
            Self::Checkpoints => (CHECKPOINTS_PIPELINE, true),
            Self::CheckpointsByDigest => (CHECKPOINTS_BY_DIGEST_PIPELINE, true),
            Self::Transactions => (TRANSACTIONS_PIPELINE, true),
            Self::Objects => {
                let name = if objects_v2 {
                    OBJECTS_V2_PIPELINE
                } else {
                    OBJECTS_PIPELINE
                };
                (name, true)
            }
            Self::ObjectVersionsByCheckpoint => {
                (OBJECT_VERSIONS_BY_CHECKPOINT_PIPELINE, objects_v2)
            }
            Self::EpochStart => (EPOCH_START_PIPELINE, true),
            Self::EpochEnd => (EPOCH_END_PIPELINE, true),
            Self::Packages => (PACKAGES_PIPELINE, true),
            Self::PackagesById => (PACKAGES_BY_ID_PIPELINE, true),
            Self::PackagesByCheckpoint => (PACKAGES_BY_CHECKPOINT_PIPELINE, true),
            Self::SystemPackages => (SYSTEM_PACKAGES_PIPELINE, true),
            Self::TxSeqDigest => (TX_SEQ_DIGEST_PIPELINE, true),
            Self::TransactionBitmap => (transaction_bitmap, true),
            Self::EventBitmap => (event_bitmap, true),
            Self::ProtocolConfigsV2 => (PROTOCOL_CONFIGS_V2_PIPELINE, protocol_configs_v2),
        };
        served.then_some(name)
    }
}

/// The pipelines a replica serves, with their names.
#[derive(Clone, Debug)]
pub(crate) struct ServedPipelines(Vec<(Pipeline, &'static str)>);

impl ServedPipelines {
    pub(crate) fn new(bitmap_schema: BitmapSchema, alpha_features: AlphaFeatures) -> Self {
        Self(
            Pipeline::ALL
                .iter()
                .filter_map(|pipeline| {
                    let name = pipeline.served_name(bitmap_schema, alpha_features)?;
                    Some((*pipeline, name))
                })
                .collect(),
        )
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.0.iter().map(|(_, name)| *name)
    }

    /// The watermark `watermark_of` gives each served pipeline, by name, or the names of the
    /// served pipelines it gives none.
    pub(crate) fn watermarks(
        &self,
        watermark_of: impl Fn(&str) -> Option<CommitterWatermark>,
    ) -> Result<Vec<PipelineWatermark>, Vec<&'static str>> {
        let mut watermarks = Vec::with_capacity(self.0.len());
        let mut missing = vec![];
        for &(pipeline, name) in &self.0 {
            match watermark_of(name) {
                Some(watermark) => watermarks.push(PipelineWatermark {
                    pipeline,
                    name,
                    watermark,
                }),
                None => missing.push(name),
            }
        }
        if missing.is_empty() {
            Ok(watermarks)
        } else {
            Err(missing)
        }
    }

    /// Every served pipeline's watermark, read from Bigtable's watermark rows. An error while any
    /// of them has no row, or a row that hides its checkpoint (none yet, or below `reader_lo`).
    pub(crate) async fn read_from_bigtable(
        &self,
        client: &mut BigTableClient,
    ) -> anyhow::Result<Vec<PipelineWatermark>> {
        let names: Vec<&str> = self.names().collect();
        let rows = client.get_pipeline_watermarks(&names).await?;
        self.watermarks(|name| rows.get(name)?.readable())
            .map_err(|unreadable| {
                anyhow::anyhow!("served pipelines without a readable watermark row: {unreadable:?}")
            })
    }
}

/// A pipeline's progress: every row it writes up to `checkpoint` is written. `epoch` and
/// `timestamp_ms` are those of `checkpoint`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Watermark {
    pub(crate) checkpoint: u64,
    pub(crate) epoch: u64,
    pub(crate) timestamp_ms: u64,
}

impl From<&CommitterWatermark> for Watermark {
    fn from(watermark: &CommitterWatermark) -> Self {
        Self {
            checkpoint: watermark.checkpoint_hi_inclusive,
            epoch: watermark.epoch_hi_inclusive,
            timestamp_ms: watermark.timestamp_ms_hi_inclusive,
        }
    }
}

/// One served pipeline's complete writer sample, including the exclusive transaction bound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PipelineWatermark {
    pub(crate) pipeline: Pipeline,
    pub(crate) name: &'static str,
    pub(crate) watermark: CommitterWatermark,
}

/// Every served pipeline's watermark as of one refresh, published as one value so a request reads
/// all of them as of the same refresh.
#[derive(Clone, Debug)]
pub(crate) struct ServedWatermarks {
    watermarks: Vec<PipelineWatermark>,
    lowest: Watermark,
}

impl ServedWatermarks {
    /// `watermarks` holds every served pipeline, so it is never empty: a replica always serves
    /// the pipelines that need no alpha feature.
    pub(crate) fn new(watermarks: Vec<PipelineWatermark>) -> Self {
        let lowest = watermarks
            .iter()
            .map(|served| Watermark::from(&served.watermark))
            .min_by_key(|watermark| watermark.checkpoint)
            .expect("a replica serves at least one pipeline");
        Self { watermarks, lowest }
    }

    pub(crate) fn watermarks(&self) -> &[PipelineWatermark] {
        &self.watermarks
    }

    pub(crate) fn sample(&self, name: &str) -> Option<CommitterWatermark> {
        self.watermarks
            .iter()
            .find(|served| served.name == name)
            .map(|served| served.watermark)
    }

    /// Without progress-dependent reads, admission follows the source even when a Bigtable
    /// refresh regresses. A change to `tx_hi` alone cannot affect any served height.
    pub(crate) fn admission_changed(&self, refresh: &[PipelineWatermark]) -> bool {
        self.watermarks
            .iter()
            .zip_debug_eq(refresh)
            .any(|(old, new)| Watermark::from(&old.watermark) != Watermark::from(&new.watermark))
    }

    /// Each refresh enumerates the same `ServedPipelines` in order. Keep the entire previous
    /// sample if a writer regresses: taking field-wise maxima could certify a checkpoint and
    /// transaction bound that no writer reported together. Other writers may still advance.
    pub(crate) fn merge_progress(&self, refresh: &mut [PipelineWatermark]) -> bool {
        let mut changed = false;
        for (previous, next) in self.watermarks.iter().zip_debug_eq(refresh) {
            debug_assert_eq!(previous.name, next.name);
            let old = previous.watermark;
            let new = next.watermark;
            if new.checkpoint_hi_inclusive < old.checkpoint_hi_inclusive
                || new.epoch_hi_inclusive < old.epoch_hi_inclusive
                || new.tx_hi < old.tx_hi
                || new.timestamp_ms_hi_inclusive < old.timestamp_ms_hi_inclusive
            {
                next.watermark = old;
            } else {
                changed |= old != new;
            }
        }
        changed
    }

    /// The lowest watermark of every served pipeline: the height `GetServiceInfo` reports.
    pub(crate) fn lowest(&self) -> Watermark {
        self.lowest
    }

    /// The watermark a request that reads `pipelines` is served at: the lowest among those of
    /// `pipelines` this replica serves. Pipelines it does not serve do not count: their methods
    /// refuse the requests that would read them.
    pub(crate) fn watermark(&self, pipelines: &[Pipeline]) -> Watermark {
        self.watermarks
            .iter()
            .filter(|served| pipelines.contains(&served.pipeline))
            .map(|served| Watermark::from(&served.watermark))
            .min_by_key(|watermark| watermark.checkpoint)
            .unwrap_or(self.lowest)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    /// The watermarks of `served`, each at the checkpoint `checkpoint_of` names for it, in epoch
    /// `checkpoint / 10`.
    pub(crate) fn served_watermarks(
        served: &ServedPipelines,
        checkpoint_of: impl Fn(Pipeline) -> u64,
    ) -> ServedWatermarks {
        let watermarks = served
            .0
            .iter()
            .map(|&(pipeline, name)| {
                let checkpoint = checkpoint_of(pipeline);
                PipelineWatermark {
                    pipeline,
                    name,
                    watermark: CommitterWatermark {
                        checkpoint_hi_inclusive: checkpoint,
                        epoch_hi_inclusive: checkpoint / 10,
                        timestamp_ms_hi_inclusive: checkpoint * 1_000,
                        tx_hi: checkpoint,
                    },
                }
            })
            .collect();
        ServedWatermarks::new(watermarks)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::served_watermarks;
    use super::*;

    #[test]
    fn alpha_pipelines_are_served_only_with_their_feature() {
        let served = |alpha_features| {
            ServedPipelines::new(BitmapSchema::V2, alpha_features)
                .0
                .into_iter()
                .map(|(pipeline, _)| pipeline)
                .collect::<Vec<_>>()
        };
        let alpha = [
            Pipeline::ObjectVersionsByCheckpoint,
            Pipeline::ProtocolConfigsV2,
        ];

        let default = served(AlphaFeatures::default());
        assert_eq!(default.len(), Pipeline::ALL.len() - alpha.len());
        assert!(alpha.iter().all(|pipeline| !default.contains(pipeline)));
        assert_eq!(served(AlphaFeatures::all()), Pipeline::ALL);
    }

    /// A snapshot needs a watermark for every served pipeline, and ignores pipelines the replica
    /// does not serve: the objects table it does not read, and the alpha pipelines it does not
    /// serve.
    #[test]
    fn watermarks_need_every_served_pipeline() {
        let at = |checkpoint| CommitterWatermark {
            checkpoint_hi_inclusive: checkpoint,
            ..Default::default()
        };
        let served = ServedPipelines::new(BitmapSchema::V1, AlphaFeatures::default());
        assert_eq!(
            served.watermarks(|name| (name != EPOCH_END_PIPELINE).then_some(at(5))),
            Err(vec![EPOCH_END_PIPELINE])
        );

        for (alpha_features, unread, unserved) in [
            (AlphaFeatures::default(), OBJECTS_V2_PIPELINE, 2),
            (AlphaFeatures::all(), OBJECTS_PIPELINE, 0),
        ] {
            let served = ServedPipelines::new(BitmapSchema::V1, alpha_features);
            let watermarks = served
                .watermarks(|name| {
                    assert_ne!(name, unread, "unserved pipeline {name} was asked for");
                    Some(at(5))
                })
                .expect("every served pipeline has a watermark");
            assert_eq!(
                watermarks.len(),
                Pipeline::ALL.len() - unserved,
                "{alpha_features:?}"
            );
        }
    }

    #[test]
    fn refreshing_keeps_whole_samples_per_writer() {
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        let sample = |checkpoint, epoch, tx_hi| CommitterWatermark {
            checkpoint_hi_inclusive: checkpoint,
            timestamp_ms_hi_inclusive: checkpoint * 1_000,
            epoch_hi_inclusive: epoch,
            tx_hi,
        };
        let old = sample(20, 2, 504);
        let next = sample(30, 3, 741);
        let published = ServedWatermarks::new(served.watermarks(|_| Some(old)).unwrap());
        let mut refresh = served
            .watermarks(|name| {
                Some(match name {
                    EPOCH_START_PIPELINE => sample(19, 2, 705),
                    EPOCH_END_PIPELINE => sample(27, 2, 503),
                    TRANSACTIONS_PIPELINE => sample(24, 1, 570),
                    _ => next,
                })
            })
            .unwrap();
        assert!(published.merge_progress(&mut refresh));
        let updated = ServedWatermarks::new(refresh);
        for name in [
            EPOCH_START_PIPELINE,
            EPOCH_END_PIPELINE,
            TRANSACTIONS_PIPELINE,
        ] {
            assert_eq!(updated.sample(name), Some(old));
        }
        let [transactions, events] = sui_kvstore::bitmap_index_pipelines(BitmapSchema::V2);
        assert_eq!(updated.sample(transactions), Some(next));
        assert_eq!(updated.sample(events), Some(next));
        assert_eq!(updated.sample(OBJECTS_V2_PIPELINE), None);
        assert_eq!(updated.lowest().checkpoint, 20);
        assert_eq!(updated.watermark(&[Pipeline::EventBitmap]).checkpoint, 30);
        let mut stale = served.watermarks(|_| Some(old)).unwrap();
        assert!(!updated.merge_progress(&mut stale));
        assert_eq!(stale, updated.watermarks());
    }

    /// A request is served at the lowest watermark of the pipelines it reads, counting only the
    /// served ones, and `GetServiceInfo` reports the lowest of them all.
    #[test]
    fn height_is_the_lowest_watermark_of_the_served_pipelines_read() {
        let served = ServedPipelines::new(BitmapSchema::V2, AlphaFeatures::default());
        let watermarks = served_watermarks(&served, |pipeline| match pipeline {
            Pipeline::EventBitmap => 40,
            Pipeline::Transactions => 52,
            _ => 60,
        });

        assert_eq!(
            watermarks.watermark(&[Pipeline::Objects, Pipeline::Transactions]),
            Watermark {
                checkpoint: 52,
                epoch: 5,
                timestamp_ms: 52_000,
            }
        );
        // The version index is not served without `objects_v2`.
        assert_eq!(
            watermarks
                .watermark(&[Pipeline::Objects, Pipeline::ObjectVersionsByCheckpoint])
                .checkpoint,
            60
        );
        assert_eq!(watermarks.lowest().checkpoint, 40);
        assert_eq!(watermarks.watermark(Pipeline::ALL), watermarks.lowest());
    }
}
